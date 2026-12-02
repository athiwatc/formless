use crate::storage::{ImportedChat, ImportedChatMessage};
use anyhow::{bail, ensure, Context, Result};
use formless_protocol::MAX_FRAME_BYTES;
use serde::de::{self, value::MapAccessDeserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Chatgpt,
    Claude,
    Jsonl,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Chatgpt => "chatgpt",
            Self::Claude => "claude",
            Self::Jsonl => "jsonl",
        }
    }
}

impl std::str::FromStr for Source {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> Result<Self> {
        [Self::Chatgpt, Self::Claude, Self::Jsonl]
            .into_iter()
            .find(|source| source.name() == name)
            .context("expected chatgpt, claude, or jsonl")
    }
}

#[derive(Default)]
pub struct Preview {
    pub chats: Vec<ImportedChat>,
    pub skipped_chats: usize,
    pub empty_messages: usize,
    pub abandoned_branches: usize,
    pub abandoned_messages: usize,
}

impl Preview {
    pub fn message_count(&self) -> usize {
        self.chats.iter().map(|chat| chat.messages.len()).sum()
    }
}

// A Session opens as one IPC frame. Leave room for the reply envelope and
// transient daemon state, plus each row's IDs, sequence, and import timestamp.
const TRANSCRIPT_BUDGET: usize = MAX_FRAME_BYTES - 1024 * 1024;
const MESSAGE_ROW_OVERHEAD: usize = 256;

struct FrameBudget(usize);

impl FrameBudget {
    fn spend(&mut self, bytes: usize) -> io::Result<()> {
        self.0 = self.0.checked_sub(bytes).ok_or_else(|| {
            io::Error::other("conversation is too large to open; split it before importing")
        })?;
        Ok(())
    }
}

impl Write for FrameBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.spend(bytes.len())?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub fn read(path: &Path, source: Source) -> Result<Preview> {
    let mut preview = Preview::default();
    for file in input_files(path, source)? {
        let reader =
            BufReader::new(File::open(&file).with_context(|| format!("open {}", file.display()))?);
        if source == Source::Jsonl {
            let mut index = 1;
            for (line, result) in reader.lines().enumerate() {
                let line_number = line + 1;
                let context = || {
                    format!(
                        "{}: conversation {index} (line {line_number})",
                        file.display()
                    )
                };
                let text = result.with_context(context)?;
                if text.trim().is_empty() {
                    continue;
                }
                (|| preview.push(source, serde_json::from_str(&text)?))().with_context(context)?;
                index += 1;
            }
        } else {
            let mut index = 1;
            let mut decoder = serde_json::Deserializer::from_reader(reader);
            serde::de::Deserializer::deserialize_any(
                &mut decoder,
                Conversations {
                    source,
                    preview: &mut preview,
                    index: &mut index,
                },
            )
            .and_then(|()| decoder.end())
            .with_context(|| format!("{}: conversation {index}", file.display()))?;
        }
    }

    Ok(preview)
}

fn input_files(path: &Path, source: Source) -> Result<Vec<PathBuf>> {
    let metadata = fs::metadata(path).with_context(|| format!("read {}", path.display()))?;
    if metadata.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    ensure!(
        metadata.is_dir(),
        "{} is not a file or directory",
        path.display()
    );
    let extension = if source == Source::Jsonl {
        "jsonl"
    } else {
        "json"
    };
    let mut files = Vec::new();
    let mut conventional = Vec::new();
    for entry in fs::read_dir(path).with_context(|| format!("list {}", path.display()))? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let file = entry.path();
        if !file
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
        {
            continue;
        }
        if source != Source::Jsonl
            && file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| {
                    let stem = stem.to_ascii_lowercase();
                    stem == "conversations"
                        || stem.starts_with("conversations-")
                        || stem.starts_with("conversations_")
                })
        {
            conventional.push(file.clone());
        }
        files.push(file);
    }
    if !conventional.is_empty() {
        files = conventional;
    }
    files.sort();
    ensure!(
        !files.is_empty(),
        "no .{extension} export files in {}",
        path.display()
    );
    Ok(files)
}

struct Conversations<'a> {
    source: Source,
    preview: &'a mut Preview,
    index: &'a mut usize,
}

impl<'de> Visitor<'de> for Conversations<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a conversation object or an array of conversations")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(value) = seq.next_element()? {
            self.preview
                .push(self.source, value)
                .map_err(conversion_error)?;
            *self.index += 1;
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<(), A::Error> {
        let value = Value::deserialize(MapAccessDeserializer::new(map))?;
        self.preview
            .push(self.source, value)
            .map_err(conversion_error)
    }
}

fn conversion_error<E: de::Error>(error: anyhow::Error) -> E {
    E::custom(format_args!("{error:#}"))
}

impl Preview {
    fn push(&mut self, source: Source, conversation: Value) -> Result<()> {
        ensure!(conversation.is_object(), "expected a conversation object");
        let name = title(source, &conversation)
            .filter(|title| !title.trim().is_empty())
            .unwrap_or(match source {
                Source::Chatgpt => "Imported ChatGPT conversation",
                Source::Claude => "Imported Claude conversation",
                Source::Jsonl => "Imported JSONL conversation",
            });
        let mut chat = ImportedChat {
            name: escape_text(name, false),
            messages: Vec::new(),
        };
        let messages = match source {
            Source::Chatgpt => self.chatgpt_path(&conversation)?,
            Source::Claude => conversation["chat_messages"]
                .as_array()
                .context("expected a chat_messages array")?
                .iter()
                .collect(),
            Source::Jsonl => conversation["messages"]
                .as_array()
                .context("expected a messages array")?
                .iter()
                .collect(),
        };
        let mut budget = FrameBudget(TRANSCRIPT_BUDGET);
        serde_json::to_writer(&mut budget, &chat.name)?;
        for (index, message) in messages.into_iter().enumerate() {
            if let Some(row) = convert_message(source, &conversation, message)
                .with_context(|| format!("message {} is invalid", index + 1))?
            {
                budget.spend(MESSAGE_ROW_OVERHEAD)?;
                serde_json::to_writer(&mut budget, &row)?;
                chat.messages.push(row);
            } else {
                self.empty_messages += 1;
            }
        }
        if chat.messages.is_empty() {
            self.skipped_chats += 1;
        } else {
            self.chats.push(chat);
        }
        Ok(())
    }

    fn chatgpt_path<'c>(&mut self, conversation: &'c Value) -> Result<Vec<&'c Value>> {
        let mapping = conversation["mapping"]
            .as_object()
            .context("expected a mapping object")?;
        if mapping.is_empty() && conversation["current_node"].is_null() {
            return Ok(Vec::new());
        }
        let mut id = conversation["current_node"]
            .as_str()
            .context("expected current_node in the mapping")?;
        let mut visited = HashSet::new();
        let mut messages = Vec::new();
        loop {
            ensure!(visited.insert(id), "cycle on the current_node path");
            let node = mapping
                .get(id)
                .context("current_node path references a missing node")?;
            if let Some(message) = node_message(node)? {
                messages.push(message);
            }
            match node_parent(node)? {
                Some(parent) => id = parent,
                None => break,
            }
        }
        let mut parents = HashSet::new();
        for node in mapping.values() {
            if let Some(parent) = node_parent(node)? {
                ensure!(
                    mapping.contains_key(parent),
                    "mapping references a missing parent"
                );
                parents.insert(parent);
            }
        }
        for (id, node) in mapping {
            if !visited.contains(id.as_str()) {
                self.abandoned_branches += usize::from(!parents.contains(id.as_str()));
                self.abandoned_messages += usize::from(node_message(node)?.is_some());
            }
        }
        messages.reverse();
        Ok(messages)
    }
}

fn node_parent(node: &Value) -> Result<Option<&str>> {
    ensure!(node.is_object(), "expected a mapping node object");
    match node.get("parent") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => Ok(Some(id)),
        None => bail!("mapping node is missing its parent field"),
        _ => bail!("mapping node parent must be an ID or null"),
    }
}

fn node_message(node: &Value) -> Result<Option<&Value>> {
    match &node["message"] {
        Value::Null => Ok(None),
        value if value.is_object() => Ok(Some(value)),
        _ => bail!("mapping node message must be an object or null"),
    }
}

fn title(source: Source, conversation: &Value) -> Option<&str> {
    match source {
        Source::Claude => conversation["name"].as_str(),
        Source::Chatgpt => conversation["title"].as_str(),
        Source::Jsonl => conversation["title"]
            .as_str()
            .or_else(|| conversation["name"].as_str()),
    }
}

fn timestamp(value: &Value, fields: &[&str]) -> Value {
    fields
        .iter()
        .map(|field| &value[*field])
        .find(|value| value.is_number() || value.is_string())
        .cloned()
        .unwrap_or(Value::Null)
}

fn convert_message(
    source: Source,
    conversation: &Value,
    message: &Value,
) -> Result<Option<ImportedChatMessage>> {
    ensure!(message.is_object(), "expected a message object");
    let original_role = match source {
        Source::Chatgpt => message["author"]["role"].as_str(),
        Source::Claude => message["sender"].as_str(),
        Source::Jsonl => message["role"].as_str(),
    }
    .context("expected a message role")?;
    let is_tool_exchange =
        source == Source::Chatgpt && message["recipient"].as_str().is_some_and(|r| r != "all");
    let (role, prefix) = match original_role {
        "user" | "human" => ("user", ""),
        "assistant" if !is_tool_exchange => ("assistant", ""),
        "assistant" => ("system-note", "[Imported tool call] "),
        "system" | "developer" => ("system-note", "[Imported system message] "),
        "tool" | "function" => ("system-note", "[Imported tool message] "),
        _ => ("system-note", "[Imported message with an unknown role] "),
    };

    let mut parts = Vec::new();
    let content = &message["content"];
    let kind = if source == Source::Chatgpt {
        content["content_type"].as_str().unwrap_or_default()
    } else {
        ""
    };
    let canvas = source == Source::Chatgpt
        && [&message["recipient"], &message["author"]["name"]]
            .into_iter()
            .any(|value| {
                value
                    .as_str()
                    .is_some_and(|name| name == "canmore" || name.starts_with("canmore."))
            });
    if canvas {
        parts.push("[Unsupported canvas artifact]");
    } else if source == Source::Chatgpt && content.is_object() {
        match kind {
            "" | "text" | "multimodal_text" => {
                if let Some(body) = content.get("parts").or_else(|| content.get("text")) {
                    append_parts(body, &mut parts);
                } else {
                    parts.push("[Unsupported content]");
                }
            }
            _ => parts.push(placeholder(kind)),
        }
    } else if source == Source::Claude
        && (content.is_null() || content.as_array().is_some_and(Vec::is_empty))
    {
        append_parts(&message["text"], &mut parts);
    } else {
        append_parts(content, &mut parts);
    }
    for fields in [message.as_object(), message["metadata"].as_object()]
        .into_iter()
        .flatten()
    {
        add_attachment_notes(fields, &mut parts);
    }
    if message["tool_calls"]
        .as_array()
        .is_some_and(|calls| !calls.is_empty())
    {
        parts.push("[Unsupported tool call]");
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let meta = json!({"import":{
        "source": source.name(),
        "title": title(source, conversation),
        "role": original_role,
        "conversation_created_at": timestamp(conversation, &["create_time", "created_at", "timestamp"]),
        "conversation_updated_at": timestamp(conversation, &["update_time", "updated_at"]),
        "message_created_at": timestamp(message, &["create_time", "created_at", "timestamp"]),
        "message_updated_at": timestamp(message, &["update_time", "updated_at"]),
    }});
    Ok(Some((
        role.into(),
        escape_text(&format!("{prefix}{}", parts.join("\n")), true),
        Some(encode_metadata(&meta)),
    )))
}

fn terminal_control(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn escape_text(text: &str, multiline: bool) -> String {
    let mut visible = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if multiline && c == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        if terminal_control(c) && !(multiline && matches!(c, '\n' | '\t')) {
            visible.extend(c.escape_unicode());
        } else {
            visible.push(c);
        }
    }
    visible
}

fn encode_metadata(meta: &Value) -> String {
    let json = meta.to_string();
    let mut encoded = String::with_capacity(json.len());
    for c in json.chars() {
        if terminal_control(c) {
            for unit in c.encode_utf16(&mut [0; 2]) {
                write!(encoded, "\\u{unit:04x}").expect("writing to a String");
            }
        } else {
            encoded.push(c);
        }
    }
    encoded
}

fn add_attachment_notes(fields: &Map<String, Value>, parts: &mut Vec<&str>) {
    for (field, note) in [
        ("attachments", "[Unsupported attachment]"),
        ("files", "[Unsupported file]"),
        ("artifacts", "[Unsupported canvas artifact]"),
    ] {
        match fields.get(field) {
            Some(Value::Array(items)) => parts.extend(items.iter().map(|_| note)),
            Some(value) if !value.is_null() => parts.push(note),
            _ => {}
        }
    }
}

fn append_parts<'a>(content: &'a Value, parts: &mut Vec<&'a str>) {
    if let Some(items) = content.as_array() {
        for part in items {
            append_part(part, parts);
        }
    } else if !content.is_null() {
        append_part(content, parts);
    }
}

fn append_part<'a>(part: &'a Value, parts: &mut Vec<&'a str>) {
    let kind = part["type"]
        .as_str()
        .or_else(|| part["content_type"].as_str())
        .unwrap_or_default();
    if matches!(kind, "" | "text" | "input_text" | "output_text") {
        if let Some(text) = part.as_str().or_else(|| part["text"].as_str()) {
            if !text.trim().is_empty() {
                parts.push(text);
            }
            return;
        }
    }
    if kind == "tool_use" && part["name"].as_str() == Some("artifacts") {
        parts.push("[Unsupported canvas artifact]");
    } else {
        parts.push(placeholder(kind));
    }
}

fn placeholder(kind: &str) -> &'static str {
    match kind {
        "image" | "image_asset_pointer" | "image_url" | "image_file" | "input_image" => {
            "[Unsupported image]"
        }
        "file" | "file_asset_pointer" | "input_file" | "document" => "[Unsupported file]",
        "artifact" | "canvas" | "canvas_artifact" | "textdoc" => "[Unsupported canvas artifact]",
        "tool_use" | "tool_call" | "tool_result" | "execution_output" | "code" => {
            "[Unsupported tool content]"
        }
        _ => "[Unsupported content]",
    }
}
