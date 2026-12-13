//! Prepare server-authored prompt parts for review in a client composer.
use anyhow::{anyhow, bail, Result};
use serde_json::{Map, Value};
use std::fmt::Write;

/// Reserve a leading double backslash only for a server and share prefix.
/// Patterns such as `\\*` and `\\d+` still use the ordinary backslash escape.
fn starts_unc_path(mut chars: impl Iterator<Item = char>) -> bool {
    chars.next().is_some_and(char::is_alphanumeric)
        && chars.find(|&c| !c.is_alphanumeric() && !matches!(c, '.' | '-' | '_')) == Some('\\')
        && chars
            .next()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '$'))
}

/// Only an unquoted key and equals sign start a named argument. Preserve
/// empty quoted tokens, including an empty positional or named value.
pub(crate) fn arguments(raw: &str, prompt: &Value) -> Result<Map<String, Value>> {
    let (mut named, mut positional) = (Map::new(), Vec::new());
    let mut chars = raw.chars().peekable();
    while chars.peek().is_some() {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            break;
        }
        let (mut text, mut key, mut quote, mut plain_key) = (String::new(), None, None, true);
        while let Some(ch) = chars.next() {
            if quote == Some(ch) {
                quote = None;
            } else if ch == '\\' && quote != Some('\'') {
                // Escape syntax only. Keep Windows separators, including
                // the two leading backslashes of a UNC path.
                let escaped = chars.next_if(|&next| {
                    matches!(next, '\\' | '"')
                        || (quote.is_none() && (next.is_whitespace() || matches!(next, '\'' | '=')))
                });
                if escaped == Some('\\') && text.is_empty() && starts_unc_path(chars.clone()) {
                    text.push('\\');
                }
                text.push(escaped.unwrap_or('\\'));
                plain_key = false;
            } else if quote.is_some() {
                text.push(ch);
            } else if matches!(ch, '"' | '\'') {
                quote = Some(ch);
                plain_key = false;
            } else if ch.is_whitespace() {
                break;
            } else if ch == '=' && plain_key && key.is_none() && !text.is_empty() {
                key = Some(std::mem::take(&mut text));
            } else {
                text.push(ch);
            }
        }
        if quote.is_some() {
            bail!("unterminated quote in MCP prompt arguments");
        }
        if let Some(key) = key {
            if named.insert(key.clone(), Value::String(text)).is_some() {
                bail!("duplicate MCP prompt argument: {key}");
            }
        } else {
            positional.push(text);
        }
    }

    let declarations = prompt["arguments"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let free: Vec<_> = declarations
        .iter()
        .filter_map(|decl| decl["name"].as_str())
        .filter(|name| !named.contains_key(*name))
        .collect();
    if positional.len() > free.len() {
        bail!("too many positional arguments for MCP prompt");
    }
    for (key, value) in free.into_iter().zip(positional) {
        named.insert(key.to_string(), Value::String(value));
    }
    let missing: Vec<_> = declarations
        .iter()
        .filter(|decl| decl["required"] == true)
        .filter_map(|decl| decl["name"].as_str())
        .filter(|name| !named.contains_key(*name))
        .collect();
    if !missing.is_empty() {
        bail!(
            "missing required MCP prompt arguments: {}",
            missing.join(", ")
        );
    }
    Ok(named)
}

pub(crate) fn preview(server: &str, name: &str, response: &Value) -> Result<String> {
    let messages = response["messages"]
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| anyhow!("MCP prompt {server}:{name} returned no messages"))?;
    let mut text = format!("MCP prompt from {server}:{name}");
    for message in messages {
        let role = message["role"].as_str().unwrap_or("unknown role");
        let content = &message["content"];
        let _ = write!(text, "\n\n[{role}] ");
        if let Some(value) = content["text"]
            .as_str()
            .filter(|_| content["type"] == "text")
        {
            text.push_str(value);
        } else {
            let kind = content["type"].as_str().unwrap_or("unknown content");
            let _ = write!(text, "[{kind} omitted");
            if let Some(label) = content["resource"]["uri"]
                .as_str()
                .or_else(|| content["uri"].as_str())
                .or_else(|| content["mimeType"].as_str())
            {
                let _ = write!(text, ": {label}");
            }
            text.push(']');
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_arguments_preserve_quoted_values_and_report_missing_names() {
        let prompt = json!({"arguments":[{"name":"first","required":true},{"name":"second","required":true},{"name":"third"}]});
        assert_eq!(
            Value::Object(arguments(r#""a=b" second='two words' """#, &prompt).unwrap()),
            json!({"first":"a=b","second":"two words","third":""})
        );
        assert_eq!(
            Value::Object(arguments(r#"second="" 'two  words' third=one=two"#, &prompt).unwrap()),
            json!({"first":"two  words","second":"","third":"one=two"})
        );
        for invalid in [
            "'unfinished",
            "\"unfinished\\\"",
            "first=a first=b",
            "a b c d",
        ] {
            assert!(arguments(invalid, &prompt).is_err(), "{invalid}");
        }
        let error = arguments("", &prompt).unwrap_err().to_string();
        assert!(error.contains("first, second"));
    }

    #[test]
    fn mcp_prompt_preserves_windows_paths_and_escapes_only_syntax() {
        let prompt = json!({"arguments":[{"name":"path","required":true}]});
        for (raw, want) in [
            (r"path=C:\work\notes.txt", r"C:\work\notes.txt"),
            (
                r#"path="C:\work files\notes.txt""#,
                r"C:\work files\notes.txt",
            ),
            (r"\\server\share\notes.txt", r"\\server\share\notes.txt"),
            (
                r#"path="\\server\team share\notes.txt""#,
                r"\\server\team share\notes.txt",
            ),
            (r"path=C:\work\", r"C:\work\"),
            (r#"path="C:\work\\""#, r"C:\work\"),
            (r"path='C:\work files\'", r"C:\work files\"),
            (r"two\ words", "two words"),
            ("path=end\\ ", "end "),
            (r#"path="\\*""#, r"\*"),
            (r"\\d+", r"\d+"),
            (r"\\server", r"\server"),
            (r"\\server\", r"\server\"),
            (r"\\build-01.example\C$\src", r"\\build-01.example\C$\src"),
            (r"a\=b", "a=b"),
            (r#"path="a\"b\=c\ d""#, r#"a"b\=c\ d"#),
            (r"it\'s", "it's"),
            (r"one\\two", r"one\two"),
        ] {
            assert_eq!(arguments(raw, &prompt).unwrap()["path"], want, "{raw}");
        }
        // A lone backslash before a closing double quote escapes the
        // quote, so the quoted argument remains open.
        let err = arguments(r#"path="C:\work\""#, &prompt).unwrap_err();
        assert!(err.to_string().contains("unterminated quote"), "{err}");
    }

    #[test]
    fn rendered_prompt_distinguishes_roles_and_names_omitted_parts() {
        let text = preview("example", "summary", &json!({"messages":[
            {"role":"user","content":{"type":"text","text":"one"}},
            {"role":"assistant","content":{"type":"image","mimeType":"image/png","data":"unincluded bytes"}},
            {"role":"user","content":{"type":"resource","resource":{"uri":"fixture:two"}}}
        ]})).unwrap();
        assert_eq!(text, "MCP prompt from example:summary\n\n[user] one\n\n[assistant] [image omitted: image/png]\n\n[user] [resource omitted: fixture:two]");
    }
}
