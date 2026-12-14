//! Tool registry helpers (SPEC §7): validation, definitions, redaction.

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::OnceLock;
use unicode_segmentation::UnicodeSegmentation;

use crate::main_topic_suggestions::{self, PROPOSE_TOPIC, READ_TOPIC_CONTEXT};
use crate::storage::{RegistryToolSummary, Store};
use formless_protocol::ToolInfo;

pub const TOPIC_RUN_STEP: &str = "topic_run_step";
pub const TOPIC_REQUEST_HARNESS_SUBSTITUTE: &str = "topic_request_harness_substitute";
pub const TOPIC_ANSWER_QUESTION: &str = "topic_answer_question";
pub const TOPIC_WAIT: &str = "topic_wait";
pub const TOPIC_LIST_CONVERSATIONS: &str = "topic_list_conversations";
pub const TOPIC_READ_CONVERSATION: &str = "topic_read_conversation";
pub const TOPIC_SEARCH_CONVERSATIONS: &str = "topic_search_conversations";
pub const TOPIC_COMPLETE_FEATURE: &str = "topic_complete_feature";
pub const TOPIC_FAIL_FEATURE: &str = "topic_fail_feature";

pub const CREATE_TOOL: &str = "create_tool";
pub const CREATE_MODULE: &str = "create_module";
/// Not a built-in any more (sub-agents are the `agent` Capability), but
/// still reserved so a registry Tool cannot impersonate it.
pub const SPAWN_SUBAGENT: &str = "spawn_subagent";
pub const RETIRE_TOOL: &str = "retire_tool";
pub const AWAIT_INVOCATION: &str = "await_invocation";
pub const CHECK_INVOCATION: &str = "check_invocation";
pub const ABANDON_INVOCATION: &str = "abandon_invocation";
pub const FIND_TOOLS: &str = "find_tools";
pub const READ_TOOL: &str = "read_tool";
pub const TEST_TOOL: &str = "test_tool";
pub const UNLOAD_TOOLS: &str = "unload_tools";
pub const READ_MODULE: &str = "read_module";
pub const READ_ARTIFACT: &str = "read_artifact";
pub const OPEN_CANVAS: &str = "open_canvas";
pub const UPDATE_CANVAS: &str = "update_canvas";
pub const ADD_MCP_SERVER: &str = "add_mcp_server";
pub const REMOVE_MCP_SERVER: &str = "remove_mcp_server";
pub const LIST_MCP_RESOURCES: &str = "list_mcp_resources";
pub const READ_MCP_RESOURCE: &str = "read_mcp_resource";
pub const LOAD_SKILL: &str = "load_skill";
pub const READ_SKILL_FILE: &str = "read_skill_file";
pub const REMEMBER: &str = "remember";
pub const FORGET: &str = "forget";
pub const ASK_USER: &str = "ask_user";
/// Most questions one `ask_user` call may ask.
pub const MAX_QUESTIONS: usize = 4;
pub const SCHEDULE_RUN: &str = "schedule_run";
pub const READ_METRICS: &str = "read_metrics";
pub const RUN_SCRIPT: &str = "run_script";
pub const UPDATE_PLAN: &str = "update_plan";
/// Most steps a plan may have, and longest step text.
pub const MAX_PLAN_ITEMS: usize = 20;
pub const MAX_PLAN_TEXT: usize = 200;
pub const RESERVED: [&str; 39] = [
    TOPIC_REQUEST_HARNESS_SUBSTITUTE,
    TOPIC_WAIT,
    TOPIC_LIST_CONVERSATIONS,
    TOPIC_READ_CONVERSATION,
    TOPIC_SEARCH_CONVERSATIONS,
    CREATE_TOOL,
    CREATE_MODULE,
    SPAWN_SUBAGENT,
    RETIRE_TOOL,
    AWAIT_INVOCATION,
    CHECK_INVOCATION,
    ABANDON_INVOCATION,
    FIND_TOOLS,
    READ_TOOL,
    TEST_TOOL,
    UNLOAD_TOOLS,
    READ_MODULE,
    READ_ARTIFACT,
    OPEN_CANVAS,
    UPDATE_CANVAS,
    ADD_MCP_SERVER,
    REMOVE_MCP_SERVER,
    LIST_MCP_RESOURCES,
    READ_MCP_RESOURCE,
    LOAD_SKILL,
    READ_SKILL_FILE,
    REMEMBER,
    FORGET,
    ASK_USER,
    SCHEDULE_RUN,
    READ_METRICS,
    RUN_SCRIPT,
    UPDATE_PLAN,
    READ_TOPIC_CONTEXT,
    PROPOSE_TOPIC,
    TOPIC_RUN_STEP,
    TOPIC_ANSWER_QUESTION,
    TOPIC_COMPLETE_FEATURE,
    TOPIC_FAIL_FEATURE,
];

/// Built-in (non-registry) tools, dispatched by the daemon itself.
pub fn is_builtin(name: &str) -> bool {
    name != SPAWN_SUBAGENT && RESERVED.contains(&name)
}

pub fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(anyhow!("tool name must be 1-64 chars"));
    }
    if RESERVED.contains(&name.to_lowercase().as_str()) {
        return Err(anyhow!("'{name}' is reserved"));
    }
    if name.to_lowercase().starts_with(crate::mcp::PREFIX) {
        return Err(anyhow!(
            "names starting with '{}' are reserved for MCP tools",
            crate::mcp::PREFIX
        ));
    }
    let ok = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_lowercase() || c == '_')
            .unwrap_or(false);
    if !ok {
        return Err(anyhow!(
            "tool name must be snake_case (lowercase, digits, underscores)"
        ));
    }
    Ok(())
}

pub fn compile_schema(schema: &Value) -> Result<jsonschema::Validator> {
    jsonschema::options()
        .offline()
        .build(schema)
        .map_err(|e| anyhow!("invalid JSON Schema: {e}"))
}

pub fn validate_object_input_schema(schema: &Value) -> Result<()> {
    let ref_siblings_apply = draft_ref_siblings_apply(schema, true);
    let mut state = SchemaCheckState::default();
    if schema.is_object()
        && schema_can_describe_object(schema, schema, ref_siblings_apply, &mut state)
    {
        Ok(())
    } else {
        Err(anyhow!("input_schema must describe object inputs; provider function parameters must accept object inputs"))
    }
}

#[derive(Default)]
struct SchemaCheckState {
    active_refs: std::collections::HashSet<(usize, usize)>,
    completed_refs: std::collections::HashMap<(usize, usize), bool>,
    cycle_count: usize,
}

fn draft_ref_siblings_apply(schema: &Value, inherited: bool) -> bool {
    let Some(draft) = schema.get("$schema").and_then(Value::as_str) else {
        return inherited;
    };
    let draft = draft.to_ascii_lowercase();
    !["draft-03", "draft-04", "draft-06", "draft-07"]
        .iter()
        .any(|older_draft| draft.contains(older_draft))
}

fn schema_can_describe_object(
    resource_root: &Value,
    schema: &Value,
    ref_siblings_apply: bool,
    state: &mut SchemaCheckState,
) -> bool {
    let (resource_root, ref_siblings_apply) = if schema.get("$id").and_then(Value::as_str).is_some()
    {
        (schema, draft_ref_siblings_apply(schema, ref_siblings_apply))
    } else {
        (resource_root, ref_siblings_apply)
    };
    let schema = match schema {
        Value::Bool(allowed) => return *allowed,
        Value::Object(schema) => schema,
        _ => return false,
    };

    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let target = if reference == "#" {
            Some(resource_root)
        } else if let Some(fragment) = reference.strip_prefix('#') {
            let Some(pointer) = decode_uri_fragment(fragment) else {
                return false;
            };
            pointer
                .starts_with('/')
                .then(|| resource_root.pointer(&pointer))
                .flatten()
        } else {
            None
        };
        if let Some(target) = target {
            let key = (
                resource_root as *const Value as usize,
                target as *const Value as usize,
            );
            let allows_objects = if let Some(allows_objects) =
                state.completed_refs.get(&key).copied()
            {
                allows_objects
            } else if state.active_refs.insert(key) {
                let cycle_count = state.cycle_count;
                let allows_objects =
                    schema_can_describe_object(resource_root, target, ref_siblings_apply, state);
                state.active_refs.remove(&key);
                if state.cycle_count == cycle_count {
                    state.completed_refs.insert(key, allows_objects);
                }
                allows_objects
            } else {
                state.cycle_count += 1;
                true
            };
            if !allows_objects {
                return false;
            }
        }
        if !ref_siblings_apply {
            return true;
        }
    }

    if let Some(instance_type) = schema.get("type") {
        let includes_object = match instance_type {
            Value::String(instance_type) => instance_type == "object",
            Value::Array(instance_types) => instance_types
                .iter()
                .any(|instance_type| instance_type.as_str() == Some("object")),
            _ => false,
        };
        if !includes_object {
            return false;
        }
    }
    if schema
        .get("const")
        .is_some_and(|constant| !constant.is_object())
    {
        return false;
    }
    if schema.get("enum").is_some_and(|values| {
        !values
            .as_array()
            .is_some_and(|values| values.iter().any(Value::is_object))
    }) {
        return false;
    }
    if schema.get("not").is_some_and(schema_matches_every_object) {
        return false;
    }

    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema.get(key) {
            let Some(branches) = branches.as_array() else {
                return false;
            };
            if key == "oneOf"
                && branches
                    .iter()
                    .filter(|branch| schema_matches_every_object(branch))
                    .count()
                    > 1
            {
                return false;
            }
            if !branches.iter().any(|branch| {
                schema_can_describe_object(resource_root, branch, ref_siblings_apply, state)
            }) {
                return false;
            }
        }
    }
    if let Some(branches) = schema.get("allOf") {
        let Some(branches) = branches.as_array() else {
            return false;
        };
        if branches.iter().any(|branch| {
            !schema_can_describe_object(resource_root, branch, ref_siblings_apply, state)
        }) {
            return false;
        }
    }
    true
}

fn decode_uri_fragment(fragment: &str) -> Option<String> {
    let bytes = fragment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn schema_matches_every_object(schema: &Value) -> bool {
    match schema {
        Value::Bool(allowed) => *allowed,
        Value::Object(schema) => {
            let includes_object = match schema.get("type") {
                None => true,
                Some(Value::String(instance_type)) => instance_type == "object",
                Some(Value::Array(instance_types)) => instance_types
                    .iter()
                    .any(|instance_type| instance_type.as_str() == Some("object")),
                Some(_) => false,
            };
            includes_object
                && schema.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "type"
                            | "$schema"
                            | "$id"
                            | "$anchor"
                            | "$dynamicAnchor"
                            | "$comment"
                            | "$defs"
                            | "definitions"
                            | "title"
                            | "description"
                            | "default"
                            | "examples"
                            | "deprecated"
                            | "readOnly"
                            | "writeOnly"
                    )
                })
        }
        _ => false,
    }
}

pub fn validate_against(
    validator: &jsonschema::Validator,
    value: &Value,
) -> std::result::Result<(), String> {
    let errors: Vec<String> = validator
        .iter_errors(value)
        .map(|e| {
            let holds_json = e.instance().as_str().is_some_and(|s| {
                serde_json::from_str::<Value>(s.trim())
                    .is_ok_and(|v| v.is_object() || v.is_array())
            });
            if holds_json {
                format!(
                    "{e} (you passed a string containing JSON; pass the object or array itself, not encoded as a string)"
                )
            } else {
                e.to_string()
            }
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Schema-aware smoke input (SPEC §7.1, §16): required fields and safe values.
pub fn minimal_input(schema: &Value) -> Value {
    if schema.as_object().is_some_and(serde_json::Map::is_empty) {
        return json!({});
    }
    let mut work = MAX_SKELETON_WORK;
    schema_skeleton(schema, schema, false, &mut Vec::new(), &mut work, 0)
}

/// Generate a smoke input and make sure it satisfies the Tool's own schema.
pub fn smoke_input(schema: &Value) -> Result<Value> {
    let input = minimal_input(schema);
    let validator = compile_schema(schema)?;
    validate_against(&validator, &input)
        .map_err(|error| anyhow!("generated input does not match input_schema: {error}"))?;
    Ok(input)
}

/// Validate a smoke result using the same full JSON Schema validator as Tool calls.
pub fn validate_smoke_output(schema: &Value, output: &Value) -> Result<()> {
    let validator = compile_schema(schema)?;
    validate_against(&validator, output)
        .map_err(|error| anyhow!("output does not match output_schema: {error}"))
}

/// Basic secret redaction for recorded payloads (SPEC §15).
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let lk = k.to_lowercase();
                if lk.contains("key")
                    || lk.contains("token")
                    || lk.contains("secret")
                    || lk.contains("password")
                    || lk.contains("passwd")
                    || lk.contains("passphrase")
                    || lk == "pwd"
                    || lk.contains("credential")
                    || lk.contains("cookie")
                    || lk.contains("authorization")
                {
                    out.insert(k.clone(), json!("[redacted]"));
                } else {
                    out.insert(k.clone(), redact(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(a) => Value::Array(a.iter().map(redact).collect()),
        // Secrets inside free text, URLs and file contents too (#709).
        Value::String(s) => match crate::secrets::redact(s) {
            (_, None) => value.clone(),
            (clean, Some(_)) => json!(clean),
        },
        _ => value.clone(),
    }
}

pub fn create_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": CREATE_TOOL,
            "description": "Create (or create a new version of) a Tool: persisted plain JavaScript defining `function run(input)`. Validated and smoke-tested before saving; failures are returned as errors. Tools are reused across tasks and projects: first find_tools to check whether an existing Tool handles this with different input (read_tool it to build a new version), and pass every task-specific value (paths, URLs, names, queries) through input_schema instead of hardcoding it.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "snake_case, 1-64 chars; names the general operation (read_text_file), never one project or file"},
                    "title": {"type": "string", "description": "Short human title shown to the user in lists and approval prompts, 2-5 words in sentence case (e.g. \"Last git author\"). Always set it."},
                    "description": {"type": "string"},
                    "tags": {"type": "array", "items": {"type": "string"}, "description": "1-3 lowercase topic tags (git, web, files, finance) that help find_tools; a new version keeps the old tags when omitted"},
                    "input_schema": {"type": "object", "description": "JSON Schema (draft 2020-12) for run(input)"},
                    "output_schema": {"type": "object", "description": "JSON Schema for the return value"},
                    "implementation_js": {"type": "string", "description": "Plain JS defining global function run(input) (may be async). Throw on failure; {error: ...} is data only when output_schema declares an error property."},
                    "capabilities": {"type": "array", "items": {"type": "string"}, "description": "e.g. [\"net\", \"net:$input.url\", \"fs:read:/abs\", \"fs:read:$input.path\", \"fs:write:$input.out\", \"env:KEY\", \"process:cmd\", \"clipboard:read\", \"notify\", \"llm\"]. $input.<field> scopes (fs:read, fs:write, net only) are granted per call for the path(s)/host in that input field."},
                    "allow_breaking": {"type":"boolean","default":false,"description":"Explicitly acknowledge a breaking or inconclusive schema change with live or possible dependent Tools, scripts, pinned definitions or jobs. Inspect the returned compatibility/dependency report before opting in; this never bypasses capability, validation or smoke gates."},
                    "memory_mb": {"type": "integer", "description": "Optional JS heap cap (default 256)"}
                },
                "required": ["name", "description", "input_schema", "output_schema", "implementation_js", "capabilities"]
            }
        }
    })
}

pub fn retire_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": RETIRE_TOOL,
            "description": "Retire a Tool immediately for everyone. The user can restore it; data is retained. If requires_confirmation is true, review the impact and call again with confirm=true and the returned confirmation_token.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "reason": {"type": "string", "description": "At least 8 non-whitespace characters on every call."},
                    "confirm": {"type": "boolean", "default": false, "description": "Confirm retirement after reviewing an impact result that requires_confirmation."},
                    "confirmation_token": {"type": "string", "description": "One-use token returned by the prior impact preview; required when confirming a Tool with dependents."}
                },
                "required": ["name", "reason"]
            }
        }
    })
}

fn create_module_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": CREATE_MODULE,
            "description": "Create (or add a version of) a shared JS module that Tools load with requireModule(name). implementation_js sets module.exports (e.g. module.exports = { helper }). Modules are shared across all Tools and versioned immutably.",
            "parameters": {
                "type": "object",
                "required": ["name", "implementation_js"],
                "properties": {
                    "name": {"type": "string", "pattern": "^[a-z][a-z0-9_-]{0,63}$"},
                    "description": {"type": "string"},
                    "implementation_js": {"type": "string", "description": "Plain JS setting module.exports."}
                }
            }
        }
    })
}

fn pending_definition(name: &str, description: &str) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": {"invocation_id": {"type": "string"}},
                "required": ["invocation_id"]
            }
        }
    })
}

/// Fixed wording: tool definitions are part of every request's cached
/// prefix, so nothing here may depend on the registry's size (a Tool
/// created in one Session would otherwise bust every Session's cache).
fn find_tools_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": FIND_TOOLS,
            "description": "Search the Tool registry by keywords (matched against names and descriptions) and load the matches into this session, so they become callable functions from your next step. The registry may hold more Tools than are listed as functions, so search before assuming a Tool does not exist, and before creating one.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Keywords for the operation you need, e.g. \"read file lines\" or \"http json\". Empty lists the most-used Tools."},
                    "limit": {"type": "integer", "description": "Max results (default 8, max 25)"}
                },
                "required": ["query"]
            }
        }
    })
}

fn read_module_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": READ_MODULE,
            "description": "Read a shared module's source (implementation_js), description, version history and the Tools that require it. Read a module before creating a new version of it. find_tools also lists matching modules.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "version": {"type": "integer", "description": "Optional; defaults to the current version"}
                },
                "required": ["name"]
            }
        }
    })
}

fn read_artifact_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": READ_ARTIFACT,
            "description": "Read a large output this session stored as an artifact (the id from \"[full output ... stored as artifact <id> ...]\"). Returns a slice of the text, or with grep the matching lines with line numbers. No approval needed; only this session's artifacts.",
            "parameters": {
                "type": "object",
                "properties": {
                    "id": {"type": "string"},
                    "offset": {"type": "integer", "description": "Character offset to start at (default 0)"},
                    "length": {"type": "integer", "description": "Characters to return (default 20000, max 100000)"},
                    "grep": {"type": "string", "description": "Return only lines containing this text (case-insensitive), up to 200"}
                },
                "required": ["id"]
            }
        }
    })
}

fn open_canvas_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": OPEN_CANVAS,
            "description": "Create or reopen a named, versioned document beside this Session. Kinds: markdown, code, html, mermaid, csv. Returns the exact current version_id; read that version with read_artifact before continuing.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "minLength": 1, "maxLength": 100},
                    "kind": {"type": "string", "enum": ["markdown", "code", "html", "mermaid", "csv"]},
                    "language": {"type": "string", "maxLength": 40, "description": "Optional syntax-highlighting label for code."}
                },
                "required": ["name", "kind"],
                "additionalProperties": false
            }
        }
    })
}

fn update_canvas_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": UPDATE_CANVAS,
            "description": "Append a new agent-authored version to a Canvas. Never overwrites an earlier version. Pass the version_id returned by open_canvas as base_version_id when available; a stale base returns the current head for review. The result's version_id is pinned in this transcript event and can be read with read_artifact.",
            "parameters": {
                "type": "object",
                "properties": {
                    "canvas_id": {"type": "string"},
                    "content": {"type": "string", "maxLength": 1000000},
                    "base_version_id": {"type": "string"}
                },
                "required": ["canvas_id", "content"],
                "additionalProperties": false
            }
        }
    })
}

fn add_mcp_server_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": ADD_MCP_SERVER,
            "description": "Ask the user to connect an external MCP server, whose tools then become available (find them with find_tools). The user sees the exact command or URL, env keys and your reason, and must approve.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Short server name: letters, digits, '-' or '_'"},
                    "transport": {"type": "string", "enum": ["stdio", "http"]},
                    "command": {"type": "string", "description": "stdio: program to run"},
                    "args": {"type": "array", "items": {"type": "string"}},
                    "url": {"type": "string", "description": "http: server URL"},
                    "env_keys": {"type": "array", "items": {"type": "string"}, "description": "stdio: environment variables the server needs"},
                    "reason": {"type": "string", "description": "Why this server is needed, shown to the user"}
                },
                "required": ["name", "transport", "reason"]
            }
        }
    })
}

fn load_skill_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": LOAD_SKILL,
            "description": "Load an enabled skill's instructions (see the Skills list in the system prompt, or find_tools) before doing the kind of task it covers. Returns its SKILL.md body and the names of its extra files.",
            "parameters": {
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"]
            }
        }
    })
}

fn read_skill_file_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": READ_SKILL_FILE,
            "description": "Read one of a loaded skill's extra files (reference docs, templates) by its relative path.",
            "parameters": {
                "type": "object",
                "properties": {"name": {"type": "string"}, "path": {"type": "string"}},
                "required": ["name", "path"]
            }
        }
    })
}

fn remember_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": REMEMBER,
            "description": "Save a short note (max 300 chars) about a stable user preference or fact, e.g. \"Uses pnpm, not npm\" or \"Answer in Thai\", when the user states one or asks you to remember. Never secrets, credentials or one-off task details. The user sees every note; it applies from the next Session.",
            "parameters": {
                "type": "object",
                "properties": {
                    "text": {"type": "string"},
                    "scope": {"type": "string", "description": "\"global\" (default) or \"project:<absolute path>\" for one project"}
                },
                "required": ["text"]
            }
        }
    })
}

fn update_plan_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": UPDATE_PLAN,
            "description": "For a task of 3 or more distinct steps, keep a short checklist the user sees pinned above the input. Send the whole list each time (it replaces the last one): set a step in_progress when you start it and completed when it is done, with at most one in_progress. Only the main agent of the current Run may replace this Session checklist; sub-agents should return suggested steps instead. The saved checklist is provided as context data, including its source Run and lifecycle. Skip it for simple tasks; send an empty list to clear it.",
            "parameters": {
                "type": "object",
                "properties": {
                    "items": {
                        "type": "array",
                        "maxItems": MAX_PLAN_ITEMS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {"type": "string", "description": "A short imperative step"},
                                "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]}
                            },
                            "required": ["content", "status"]
                        }
                    }
                },
                "required": ["items"]
            }
        }
    })
}

fn ask_user_definition() -> Value {
    let option = json!({
        "anyOf": [
            {"type": "string"},
            {
                "type": "object",
                "properties": {
                    "label": {"type": "string", "description": "1–5 words"},
                    "description": {"type": "string", "description": "What picking it means"}
                },
                "required": ["label"]
            }
        ]
    });
    json!({
        "type": "function",
        "function": {
            "name": ASK_USER,
            "description": "Ask the user and wait for the answer, without ending your Run (pending work keeps going). Use only when a wrong guess would waste real work; offer options when the choices are known (put your pick first). Ask related decisions together in `questions` (up to 4). The user may always type their own answer. Returns {\"answers\": [{question, selected, text?}]} (plus {\"answer\"} for a single top-level question). Fails at once when no user is connected: then proceed on your best assumption and say so.",
            "parameters": {
                "type": "object",
                "properties": {
                    "question": {"type": "string", "description": "A single question (or use `questions`)"},
                    "options": {"type": "array", "items": option, "description": "Suggested answers for `question`"},
                    "multi_select": {"type": "boolean", "description": "The user may pick several options"},
                    "questions": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_QUESTIONS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": {"type": "string"},
                                "header": {"type": "string", "description": "Short label, at most 12 characters"},
                                "options": {"type": "array", "items": option},
                                "multi_select": {"type": "boolean"}
                            },
                            "required": ["question"]
                        }
                    }
                }
            }
        }
    })
}

fn schedule_run_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": SCHEDULE_RUN,
            "description": "Schedule a prompt to run later (at) or periodically (cron or natural-language schedule in local time, e.g. every weekday at 9am, every 2 hours, or daily at 18:30). The original recurring schedule text is preserved as schedule_text. Recurring jobs need the user's approval. Without session_id each run gets a new Session; \"current\" runs in this one.",
            "parameters": {
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "The task, self-contained"},
                    "cron": {"type": "string", "description": "A 5-field cron expression, cron alias, or natural-language recurring schedule, e.g. \"0 3 * * *\" (03:00 daily), \"0 9 * * MON-FRI\" (weekdays), @hourly, @yearly, \"every weekday at 9am\", or \"every 2 hours\". The exact input is preserved as schedule_text."},
                    "at": {"type": "string", "description": "One-shot: RFC 3339, \"YYYY-MM-DD HH:MM\" or \"in 30m\""},
                    "session_id": {"type": "string"}
                },
                "required": ["prompt"]
            }
        }
    })
}

fn read_metrics_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": READ_METRICS,
            "description": "Registry-wide health, to clean up and explain: kind \"tools\" (filter: needs_attention | failing | unused | a name substring), \"audit\" (recent actions; filter: an action prefix such as tool., proposal., job.), \"models\" (measured model reliability and latency), \"runs\" (Run outcomes), \"builtins\" (built-in call stats), \"duplicates\" (near-duplicate Tool pairs to merge), \"mcp_chains\" (raw MCP calls you keep making back to back, worth one Tool).",
            "parameters": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["tools", "audit", "models", "runs", "builtins", "duplicates", "mcp_chains"]},
                    "filter": {"type": "string"},
                    "limit": {"type": "integer", "description": "Default 50, max 200"},
                    "dismiss": {"type": "array", "items": {"type": "string"}, "description": "With kind mcp_chains: a chain's two `calls`, to stop suggesting it"}
                },
                "required": ["kind"]
            }
        }
    })
}

fn forget_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": FORGET,
            "description": "Delete a memory note by its id (shown in [brackets] in the User memory list) when the user asks or it is no longer true.",
            "parameters": {
                "type": "object",
                "properties": {"id": {"type": "string"}},
                "required": ["id"]
            }
        }
    })
}

fn list_mcp_resources_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": LIST_MCP_RESOURCES,
            "description": "List the resources (files, records, docs) that connected MCP servers expose. Optional server and query narrow it. Read one with read_mcp_resource.",
            "parameters": {
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "query": {"type": "string", "description": "Keep resources whose name, uri or description contains this"}
                }
            }
        }
    })
}

fn read_mcp_resource_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": READ_MCP_RESOURCE,
            "description": "Read one MCP resource by server and uri. Large contents are stored as an artifact (read more with read_artifact).",
            "parameters": {
                "type": "object",
                "properties": {"server": {"type": "string"}, "uri": {"type": "string"}},
                "required": ["server", "uri"]
            }
        }
    })
}

fn remove_mcp_server_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": REMOVE_MCP_SERVER,
            "description": "Ask the user to disconnect an MCP server (its tools are retired). Requires approval.",
            "parameters": {
                "type": "object",
                "properties": {"name": {"type": "string"}, "reason": {"type": "string"}},
                "required": ["name", "reason"]
            }
        }
    })
}

fn unload_tools_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": UNLOAD_TOOLS,
            "description": "Stop listing Tools this session no longer needs (fewer, more relevant functions). Takes effect at the next context compaction, so the listing stays stable until then; find_tools loads them again later.",
            "parameters": {
                "type": "object",
                "properties": {
                    "names": {"type": "array", "items": {"type": "string"}}
                },
                "required": ["names"]
            }
        }
    })
}

fn read_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": READ_TOOL,
            "description": "Read a Tool's full definition: implementation_js, input/output schemas, capabilities, memory_mb, version history, metrics and recent failures. Read a Tool before creating a new version of it, so you change it rather than rewrite it from memory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "version": {"type": "integer", "description": "Optional; defaults to the current version"},
                    "diff_from": {"type": "integer", "description": "Optional: also return what changed from this version to the one read"}
                },
                "required": ["name"]
            }
        }
    })
}

fn test_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": TEST_TOOL,
            "description": "Dry-run a Tool on a real input without saving it or recording metrics: either an existing Tool (name only) or an unsaved draft (the create_tool fields). Runs live under the declared Capabilities, with approval as for a normal call. Returns the output or error, console logs, and whether the output matches output_schema. Test drafts here before create_tool.",
            "parameters": {
                "type": "object",
                "properties": {
                    "input": {"description": "The input to run the Tool with"},
                    "name": {"type": "string"},
                    "description": {"type": "string"},
                    "input_schema": {"type": "object"},
                    "output_schema": {"type": "object"},
                    "implementation_js": {"type": "string", "description": "Draft code; omit to test the saved Tool called name"},
                    "capabilities": {"type": "array", "items": {"type": "string"}},
                    "memory_mb": {"type": "integer"}
                },
                "required": ["input"]
            }
        }
    })
}

fn run_script_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": RUN_SCRIPT,
            "description": "Run a short JavaScript script that calls existing Tools, to loop, filter, branch or fan out in one step instead of one call per step; only its return value comes back. The script is the body of an async function: use await and return at top level. `tools` holds only the Tools named in uses, as async functions (`await tools.search_repo({pattern})`), plus tools.call(name, input); Promise.all runs them in parallel. The script itself has no Capabilities: no fetch, fs, process, env, store, llm or agents - anything that reads or changes the world must be a Tool. `input` is the input object. Pass save_as to save a successful script as a Tool; save any script you would run twice.",
            "parameters": {
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "Script body (plain JS, top-level await and return)"},
                    "uses": {"type": "array", "items": {"type": "string"}, "description": "Registry Tools the script may call; approval is asked for these before it runs"},
                    "input": {"type": "object", "description": "Optional; available to the script as `input`"},
                    "save_as": {
                        "type": "object",
                        "description": "Optional: save the script as a Tool if it succeeds (its input is `input`)",
                        "properties": {
                            "name": {"type": "string"},
                            "description": {"type": "string"},
                            "input_schema": {"type": "object"},
                            "output_schema": {"type": "object"}
                        },
                        "required": ["name", "description", "input_schema", "output_schema"]
                    }
                },
                "required": ["code", "uses"]
            }
        }
    })
}

fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn is_spaceless_script(c: char) -> bool {
    matches!(
        c as u32,
        0x0E00..=0x0E7F // Thai
            | 0x0E80..=0x0EFF // Lao
            | 0x1000..=0x109F // Myanmar
            | 0x1780..=0x17FF // Khmer
            | 0x1100..=0x11FF // Hangul Jamo
            | 0x3040..=0x30FF // Hiragana and Katakana
            | 0x31F0..=0x31FF // Katakana extensions
            | 0x3130..=0x318F // Hangul compatibility Jamo
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xA960..=0xA97F // Hangul Jamo Extended-A
            | 0xAC00..=0xD7FF // Hangul syllables and Extended-B
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0xFF65..=0xFF9F // Halfwidth Katakana
            | 0x20000..=0x323AF // CJK Unified Ideographs extensions
    )
}

fn bm25_tokens(s: &str) -> Vec<String> {
    bm25_tokens_with_script_unigrams(s, false)
}

fn bm25_tokens_with_script_unigrams(s: &str, include_script_unigrams: bool) -> Vec<String> {
    fn append_script_terms(
        tokens: &mut Vec<String>,
        run: &mut Vec<&str>,
        include_script_unigrams: bool,
        whole_token: &str,
    ) {
        if include_script_unigrams {
            for grapheme in run.iter().copied() {
                if grapheme != whole_token {
                    tokens.push(grapheme.to_string());
                }
            }
        }
        for pair in run.windows(2) {
            let term = format!("{}{}", pair[0], pair[1]);
            if term != whole_token {
                tokens.push(term);
            }
        }
        run.clear();
    }

    fn append_word(tokens: &mut Vec<String>, word: &mut String, include_script_unigrams: bool) {
        if word.is_empty() {
            return;
        }

        let token = word.to_lowercase();
        tokens.push(token.clone());
        let mut run = Vec::new();
        for grapheme in UnicodeSegmentation::graphemes(token.as_str(), true) {
            if grapheme.chars().any(is_spaceless_script) {
                run.push(grapheme);
            } else {
                append_script_terms(tokens, &mut run, include_script_unigrams, &token);
            }
        }
        append_script_terms(tokens, &mut run, include_script_unigrams, &token);
        word.clear();
    }

    let mut out = Vec::new();
    let mut word = String::new();
    for grapheme in UnicodeSegmentation::graphemes(s, true) {
        if grapheme.chars().any(char::is_alphanumeric) {
            word.push_str(grapheme);
        } else {
            append_word(&mut out, &mut word, include_script_unigrams);
        }
    }
    append_word(&mut out, &mut word, include_script_unigrams);
    out
}

fn is_single_script_grapheme(s: &str) -> bool {
    let mut graphemes = UnicodeSegmentation::graphemes(s, true);
    let Some(grapheme) = graphemes.next() else {
        return false;
    };
    grapheme.chars().any(is_spaceless_script) && graphemes.next().is_none()
}

/// Loose word match: equal, or one is a prefix of the other (both at least
/// 3 chars), so "files" finds "file" and "parse" finds "parser".
fn word_match(a: &str, b: &str) -> bool {
    a == b
        || (a.chars().count() >= 3
            && b.chars().count() >= 3
            && (a.starts_with(b) || b.starts_with(a)))
}

fn skip_trivia(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        if let Some(comment) = text.strip_prefix("/*") {
            text = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else if let Some(comment) = text.strip_prefix("//") {
            text = comment
                .find(['\n', '\r', '\u{2028}', '\u{2029}'])
                .map_or("", |end| &comment[end..]);
        } else {
            return text;
        }
    }
}

/// What a Tool's code depends on: the Tools it calls (`tools.call("x")`,
/// or a saved script's `uses` list) and the modules it loads
/// (`requireModule("y")` or `modules.load("y")`), each sorted and deduplicated.
/// Only literal names count; a name built at run time can't be known.
pub fn code_dependencies(code: &str) -> (Vec<String>, Vec<String>) {
    fn literal_args(code: &str, callee: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (i, _) in code.match_indices(callee) {
            if code[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
            {
                continue;
            }
            let Some(args) = skip_trivia(&code[i + callee.len()..]).strip_prefix('(') else {
                continue;
            };
            let rest = skip_trivia(args);
            let Some(q) = rest
                .chars()
                .next()
                .filter(|c| matches!(c, '"' | '\'' | '`'))
            else {
                continue;
            };
            if let Some(end) = rest[1..].find(q) {
                let name = &rest[1..1 + end];
                let suffix = skip_trivia(&rest[2 + end..]);
                if !name.is_empty()
                    && !name.contains("${")
                    && (suffix.starts_with(')') || suffix.starts_with(','))
                {
                    out.push(name.to_string());
                }
            }
        }
        out
    }
    let mut tools = literal_args(code, "tools.call");
    // Scripts saved as Tools list what they may call (scripts.rs).
    if let Some(i) = code.find("const __uses = ") {
        let rest = &code[i + "const __uses = ".len()..];
        if let Some(end) = rest.find(";\n") {
            if let Ok(names) = serde_json::from_str::<Vec<String>>(&rest[..end]) {
                tools.extend(names);
            }
        }
    }
    let mut modules = literal_args(code, "requireModule");
    modules.extend(literal_args(code, "modules.load"));
    for list in [&mut tools, &mut modules] {
        list.sort();
        list.dedup();
    }
    (tools, modules)
}

/// Literal shared `store` namespaces declared with an options object's `ns`.
/// Dynamic namespace expressions are intentionally not guessed.
pub fn store_namespace_dependencies(code: &str) -> Vec<String> {
    let mut namespaces = Vec::new();
    for (index, _) in code.match_indices("ns") {
        let before = code[..index].chars().next_back();
        if before.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '$') {
            continue;
        }
        let mut rest = &code[index + 2..];
        if let Some(quote @ ('\'' | '"')) = before {
            let Some(suffix) = rest.strip_prefix(quote) else {
                continue;
            };
            rest = suffix;
        }
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(':').map(str::trim_start) else {
            continue;
        };
        let Some(quote) = rest
            .chars()
            .next()
            .filter(|ch| matches!(ch, '\'' | '"' | '`'))
        else {
            continue;
        };
        let Some(end) = rest[1..].find(quote) else {
            continue;
        };
        let name = &rest[1..1 + end];
        let suffix = skip_trivia(&rest[2 + end..]);
        if !name.is_empty() && !name.contains("${") && suffix.starts_with([',', '}']) {
            namespaces.push(name.to_string());
        }
    }
    namespaces.sort();
    namespaces.dedup();
    namespaces
}

/// Tags as stored: lowercase, without `#`, letters, digits, `-` and `_`
/// only, at most 24 characters each, no duplicates, at most 8.
pub fn normalize_tags<'a>(raw: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in raw {
        let tag: String = t
            .trim()
            .trim_start_matches('#')
            .to_lowercase()
            .chars()
            .map(|c| if c.is_whitespace() { '-' } else { c })
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .take(24)
            .collect();
        if !tag.is_empty() && !out.contains(&tag) && out.len() < 8 {
            out.push(tag);
        }
    }
    out
}

/// The Tools the agent may see: neither retired nor switched off.
fn agent_tools(store: &Store) -> Result<Vec<RegistryToolSummary>> {
    Ok(active_agent_tools(store.registry_tool_summaries(false)?))
}

fn active_agent_tools(mut tools: Vec<RegistryToolSummary>) -> Vec<RegistryToolSummary> {
    tools.retain(|t| {
        t.has_current_version
            && !t.disabled
            && !t.retired
            && !main_topic_suggestions::is_topic_tool(&t.name.to_ascii_lowercase())
    });
    tools
}

fn provider_compatible_tools(store: &Store) -> Result<Vec<RegistryToolSummary>> {
    let tools = agent_tools(store)?;
    let mut compatible = Vec::new();
    for info in tools {
        if let Err(error) = validate_stored_input_schema(&info.input_schema) {
            warn_omitted_tool_schema(&info.id, &info.name, &error);
            continue;
        }
        compatible.push(info);
    }
    Ok(compatible)
}

/// Search active Tools with the configured ranking (`tools.search`).
pub fn search_tools_with(
    store: &Store,
    query: &str,
    limit: usize,
    method: &str,
) -> Result<Vec<ToolInfo>> {
    Ok(ToolSearchIndex::load(store)?.rank(query, limit, method, None))
}

pub(crate) type SearchUsage = std::collections::HashMap<String, (i64, Option<f64>)>;

/// Immutable, provider-compatible registry. Each query-dependent tokenization
/// is built at most once per generation; keyword searches need neither.
/// Duplicate analysis is lazy too: no source reads for an empty search.
pub(crate) struct ToolSearchIndex {
    tools: Vec<RegistryToolSummary>,
    bm25: [OnceLock<Bm25Corpus>; 2],
    pub(crate) duplicates: OnceLock<Vec<crate::dupes::Signature>>,
}

impl ToolSearchIndex {
    pub(crate) fn load(store: &Store) -> Result<Self> {
        Ok(Self::new(provider_compatible_tools(store)?))
    }

    fn new(tools: Vec<RegistryToolSummary>) -> Self {
        Self {
            tools,
            bm25: Default::default(),
            duplicates: OnceLock::new(),
        }
    }

    pub(crate) fn rank(
        &self,
        query: &str,
        limit: usize,
        method: &str,
        live: Option<&SearchUsage>,
    ) -> Vec<ToolInfo> {
        let (match_all, scores) = if method.eq_ignore_ascii_case("keyword") {
            keyword_scores(&self.tools, query)
        } else {
            let stems = stems(query);
            let singleton = stems.len() == 1 && is_single_script_grapheme(&stems[0]);
            let corpus = self.bm25[usize::from(singleton)]
                .get_or_init(|| Bm25Corpus::build(&self.tools, singleton));
            (stems.is_empty(), corpus.scores(stems))
        };
        let mut ranked: Vec<_> = self
            .tools
            .iter()
            .zip(scores)
            .filter(|(_, score)| match_all || *score != 0.0)
            .map(|(t, score)| {
                let (calls, rate) = match live {
                    Some(rows) => rows.get(&t.id).copied().unwrap_or_default(),
                    None => (t.invocations, t.success_rate),
                };
                let usage = (calls as f64 + 1.0).ln() * rate.unwrap_or(0.5);
                (score * 10.0 + usage, t, calls, rate)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        ranked
            .into_iter()
            .take(limit)
            .map(|(_, summary, calls, rate)| {
                let mut info = ToolInfo::from(formless_protocol::ToolSummary::from(summary));
                info.invocations = calls;
                info.success_rate = rate;
                info
            })
            .collect()
    }
}

/// Word groups treated as related when searching ("download web page"
/// should find `http_get_text`). Small and generic on purpose.
const SYNONYMS: &[&[&str]] = &[
    &[
        "fetch", "download", "get", "http", "url", "web", "page", "request", "curl", "site",
    ],
    &["count", "stat", "statistic", "number", "tally", "metric"],
    &["word", "text", "string", "character"],
    &["file", "fs", "path", "disk", "folder"],
    &["read", "load", "open", "cat"],
    &["write", "save", "store", "persist"],
    &["list", "ls", "dir", "directory", "enumerate"],
    &["search", "find", "grep", "match", "lookup", "query"],
    &["delete", "remove", "rm", "erase"],
    &["run", "exec", "execute", "command", "shell", "process"],
    &["date", "time", "clock", "timestamp"],
    &["summar", "summary", "digest", "tldr"],
    &["convert", "transform", "format", "translate"],
];

/// Lowercase, split, and strip common English suffixes so "files",
/// "filed" and "filing" meet "file".
fn stems(s: &str) -> Vec<String> {
    stems_with_script_unigrams(s, false)
}

fn stems_with_script_unigrams(s: &str, include_script_unigrams: bool) -> Vec<String> {
    let tokens = if include_script_unigrams {
        bm25_tokens_with_script_unigrams(s, true)
    } else {
        bm25_tokens(s)
    };
    tokens
        .into_iter()
        .map(|t| {
            for suffix in ["ing", "ies", "es", "ed", "s"] {
                if t.chars().count() > suffix.chars().count() + 2 {
                    if let Some(stem) = t.strip_suffix(suffix) {
                        return if suffix == "ies" {
                            format!("{stem}y")
                        } else {
                            stem.to_string()
                        };
                    }
                }
            }
            t
        })
        .collect()
}

/// BM25 search (SPEC §7.1) over each Tool's name (weighted), description
/// and input-schema property names/descriptions, with stemming, prefix
/// matches and the [`SYNONYMS`] groups at reduced weight. Ties go to the
/// more used, more reliable Tool.
pub fn search_tools_bm25(store: &Store, query: &str, limit: usize) -> Result<Vec<ToolInfo>> {
    Ok(ToolSearchIndex::new(agent_tools(store)?).rank(query, limit, "bm25", None))
}

struct Bm25Corpus {
    // One posting per (token, document); its value includes repeated name/tag weight.
    postings: std::collections::HashMap<String, Vec<(usize, usize)>>,
    lengths: Vec<usize>,
    avg_len: f64,
}

impl Bm25Corpus {
    fn build(tools: &[RegistryToolSummary], include_script_unigrams: bool) -> Self {
        let mut postings: std::collections::HashMap<String, Vec<(usize, usize)>> =
            Default::default();
        let mut lengths = Vec::with_capacity(tools.len());
        for (i, t) in tools.iter().enumerate() {
            let name = stems_with_script_unigrams(&t.name, include_script_unigrams);
            let mut doc: Vec<String> = name.iter().chain(&name).chain(&name).cloned().collect();
            // Tags weigh like the name; the title like the description.
            for tag in &t.tags {
                let tag = stems_with_script_unigrams(tag, include_script_unigrams);
                doc.extend(tag.iter().chain(&tag).chain(&tag).cloned());
            }
            doc.extend(stems_with_script_unigrams(
                &t.title,
                include_script_unigrams,
            ));
            doc.extend(stems_with_script_unigrams(
                &t.description,
                include_script_unigrams,
            ));
            if let Ok(schema) = serde_json::from_str::<Value>(&t.input_schema) {
                for (prop, def) in schema["properties"].as_object().into_iter().flatten() {
                    doc.extend(stems_with_script_unigrams(prop, include_script_unigrams));
                    doc.extend(stems_with_script_unigrams(
                        def["description"].as_str().unwrap_or_default(),
                        include_script_unigrams,
                    ));
                }
            }
            lengths.push(doc.len());
            for token in doc {
                let entries = postings.entry(token).or_default();
                if let Some((_, count)) = entries.last_mut().filter(|(id, _)| *id == i) {
                    *count += 1;
                } else {
                    entries.push((i, 1));
                }
            }
        }
        let avg_len = lengths.iter().sum::<usize>() as f64 / tools.len().max(1) as f64;
        Self {
            postings,
            lengths,
            avg_len,
        }
    }

    fn scores(&self, query_terms: Vec<String>) -> Vec<f64> {
        // Query terms with weights: the words themselves, then their synonyms.
        let mut terms: Vec<(String, f64)> = Vec::new();
        for w in query_terms {
            for group in SYNONYMS
                .iter()
                .filter(|g| g.iter().any(|s| word_match(s, &w)))
            {
                for s in group.iter() {
                    if !terms.iter().any(|(t, _)| t == s) {
                        terms.push((s.to_string(), 0.4));
                    }
                }
            }
            match terms.iter_mut().find(|(t, _)| *t == w) {
                Some(t) => t.1 = 1.0,
                None => terms.push((w, 1.0)),
            }
        }
        let n = self.lengths.len() as f64;
        let (k1, b) = (1.2, 0.75);
        let mut scores = vec![0.0; self.lengths.len()];
        let mut frequencies = vec![0.0; self.lengths.len()];
        for (term, weight) in terms {
            // Count distinct matching documents once per expanded term. A
            // single document can have both an exact and several prefix hits.
            frequencies.fill(0.0);
            let mut df = 0;
            for (word, entries) in &self.postings {
                let credit = if word == &term {
                    1.0
                } else if word_match(word, &term) {
                    0.5
                } else {
                    continue;
                };
                for &(i, count) in entries {
                    if frequencies[i] == 0.0 {
                        df += 1;
                    }
                    frequencies[i] += count as f64 * credit;
                }
            }
            let df = df as f64;
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            for (i, &f) in frequencies.iter().enumerate() {
                if f != 0.0 {
                    let len_norm = 1.0 - b + b * self.lengths[i] as f64 / self.avg_len.max(1.0);
                    scores[i] += weight * idf * f * (k1 + 1.0) / (f + k1 * len_norm);
                }
            }
        }
        scores
    }
}

/// Keyword search over active Tools (SPEC §7.1). Name hits outrank
/// description hits; ties go to the more used, more reliable Tool.
pub fn search_tools(store: &Store, query: &str, limit: usize) -> Result<Vec<ToolInfo>> {
    Ok(ToolSearchIndex::new(agent_tools(store)?).rank(query, limit, "keyword", None))
}

fn keyword_scores(tools: &[RegistryToolSummary], query: &str) -> (bool, Vec<f64>) {
    let q = tokens(query);
    let scores = tools
        .iter()
        .map(|t| {
            let name = tokens(&t.name);
            let desc = tokens(&format!("{} {}", t.title, t.description));
            let mut score = 0.0;
            for w in &q {
                if name.iter().any(|n| n == w) || t.tags.iter().any(|g| g == w) {
                    score += 3.0;
                } else if name.iter().any(|n| word_match(n, w)) {
                    score += 2.0;
                } else if desc.iter().any(|d| word_match(d, w)) {
                    score += 1.0;
                }
            }
            score
        })
        .collect();
    (q.is_empty(), scores)
}

/// The function definition a registry Tool is listed to the model with.
pub fn registry_definition(info: &ToolInfo, v: &formless_protocol::ToolVersionInfo) -> Value {
    registry_definition_with_input_schema(&info.name, &info.description, &v.input_schema)
}

pub(crate) fn registry_definition_with_input_schema(
    name: &str,
    description: &str,
    input_schema: &str,
) -> Value {
    let params: Value =
        serde_json::from_str(input_schema).unwrap_or_else(|_| json!({"type": "object"}));
    json!({
        "type": "function",
        "function": {"name": name, "description": crate::descriptions::model_text(description), "parameters": params}
    })
}

pub(crate) fn validate_stored_input_schema(input_schema: &str) -> Result<()> {
    let schema: Value = serde_json::from_str(input_schema)
        .map_err(|error| anyhow!("invalid stored input_schema JSON: {error}"))?;
    validate_object_input_schema(&schema)
}

fn validate_definition_input_schema(definition: &Value) -> Result<()> {
    let schema = definition
        .pointer("/function/parameters")
        .ok_or_else(|| anyhow!("Tool definition has no input schema"))?;
    validate_object_input_schema(schema)
}

fn warn_omitted_tool_schema(tool_id: &str, tool_name: &str, error: &anyhow::Error) {
    tracing::warn!(
        tool_id = %tool_id,
        tool_name = %tool_name,
        error = %error,
        "omitting Tool with provider-incompatible input schema"
    );
}

/// The built-in tools' definitions, as listed to the model.
fn topic_step_definition() -> Value {
    json!({"type":"function","function":{"name":TOPIC_RUN_STEP,"description":"Launch one isolated harness step asynchronously; returns attempt_id and conversation_session_id immediately. Use topic_wait for results and pending interactions. One step per feature may run at a time, with concurrent writes in separate workspaces. Inputs must be exact artifacts from finalized outputs of any feature in this topic. All selected inputs are supplied, allowing an explicitly requested combining step. Never push or change the source workspace or its branch.","parameters":{
        "type":"object","properties":{"feature_id":{"type":"string"},"title":{"type":"string"},"instructions":{"type":"string"},"harness":{"type":"string","enum":["claude","codex","pi","opencode","antigravity","acp","muse"]},"acp_agent":{"type":"string"},"model":{"type":"string"},"access":{"type":"string","enum":["read_only","write"]},"inputs":{"type":"array","items":{"type":"object"}}},
        "required":["feature_id","title","instructions","harness","access"],"additionalProperties":false}}})
}
fn topic_feature_definition(name: &str, field: &str) -> Value {
    json!({"type":"function","function":{"name":name,"description":"Finish a topic feature explicitly after considering the step results. No merge or push is performed.","parameters":{
        "type":"object","properties":{"feature_id":{"type":"string"},(field):{"type":"string"}},"required":["feature_id",field],"additionalProperties":false}}})
}
fn topic_context_definition(name: &str, field: Option<&str>) -> Value {
    let parameters = match field {
        Some(field) => {
            json!({"type":"object","properties":{(field):{"type":"string"}},"required":[field],"additionalProperties":false})
        }
        None => json!({"type":"object","properties":{},"additionalProperties":false}),
    };
    json!({"type":"function","function":{"name":name,"description":"Read or search the topic branch's canonical conversations. Other contexts require the user's explicit context-access setting.","parameters":parameters}})
}
pub fn builtin_definitions() -> Vec<Value> {
    vec![
        json!({"type":"function","function":{"name":TOPIC_WAIT,"description":"Wait for the next finished attempt, harness question or informational user-only permission notice. Answer a harness question only with exact storage-verified evidence through topic_answer_question; basis text alone is not proof. Unsupported or ambiguous evidence must remain pending for direct user response; do not create a duplicate ask_user prompt. Permissions cannot be decided by the model. With no active work, or after a timeout, returns a status snapshot.","parameters":{"type":"object","properties":{"attempt_ids":{"type":"array","items":{"type":"string"}},"timeout_secs":{"type":"integer","minimum":1,"maximum":600,"default":600}},"additionalProperties":false}}}),
        json!({"type":"function","function":{"name":TOPIC_ANSWER_QUESTION,"description":"Answer only when evidence is an exact whole-message quote from this feature's approved request in the narrow form '<stem>: <one offered option>' (optional one final period on source), or a prior human-answer receipt for this same attempt with identical questions and answers. Request stems and option labels allow only ASCII letters, digits, spaces, hyphens and underscores; punctuation/quotes within either atom and nonempty option descriptions are unsupported. Conditional, negation, conjunction and uncertainty tokens (maybe, perhaps, might, could, possibly, probably) are rejected. No paraphrase or general semantic matching: ambiguous, changed or unsupported evidence must remain pending for direct user response; do not create a duplicate ask_user prompt. basis is explanation, not proof. User-only questions and permissions cannot be answered by the model.","parameters":{"type":"object","properties":{"question_id":{"type":"string"},"answers":{"type":"array","items":{"type":"object","properties":{"selected":{"type":"array","items":{"type":"string"}},"text":{"type":"string"}}}},"basis":{"type":"string","minLength":1},"evidence":{"type":"object","properties":{"message_id":{"type":"string","minLength":1},"quote":{"type":"string","minLength":1}},"required":["message_id","quote"],"additionalProperties":false}},"required":["question_id","answers","basis","evidence"],"additionalProperties":false}}}),
        topic_step_definition(),
        json!({"type":"function","function":{"name":TOPIC_REQUEST_HARNESS_SUBSTITUTE,"description":"Ask the user to approve a different harness for this exact feature and step. Never substitute without approval. The user may sign in and retry, use the substitute, or skip. The model cannot answer this user-only question.","parameters":{"type":"object","properties":{
            "feature_id":{"type":"string"},"step_title":{"type":"string"},"wanted":{"type":"object","properties":{"harness":{"type":"string"},"acp_agent":{"type":"string"}},"required":["harness"],"additionalProperties":false},
            "substitute":{"type":"object","properties":{"harness":{"type":"string"},"acp_agent":{"type":"string"},"model":{"type":"string"}},"required":["harness"],"additionalProperties":false},"reason":{"type":"string","minLength":1,"maxLength":8192}
        },"required":["feature_id","step_title","wanted","substitute","reason"],"additionalProperties":false}}}),
        topic_context_definition(TOPIC_LIST_CONVERSATIONS,None),
        topic_context_definition(TOPIC_READ_CONVERSATION,Some("session_id")),
        topic_context_definition(TOPIC_SEARCH_CONVERSATIONS,Some("query")),
        topic_feature_definition(TOPIC_COMPLETE_FEATURE,"summary"),
        topic_feature_definition(TOPIC_FAIL_FEATURE,"reason"),
        create_tool_definition(),
        create_module_definition(),
        retire_tool_definition(),
        find_tools_definition(),
        read_tool_definition(),
        unload_tools_definition(),
        read_module_definition(),
        read_artifact_definition(),
        open_canvas_definition(),
        update_canvas_definition(),
        add_mcp_server_definition(),
        remove_mcp_server_definition(),
        load_skill_definition(),
        read_skill_file_definition(),
        remember_definition(),
        forget_definition(),
        ask_user_definition(),
        schedule_run_definition(),
        read_metrics_definition(),
        list_mcp_resources_definition(),
        read_mcp_resource_definition(),
        test_tool_definition(),
        run_script_definition(),
        update_plan_definition(),
        pending_definition(AWAIT_INVOCATION, "Wait (unbounded) for a Pending Invocation handle and return its final result."),
        pending_definition(CHECK_INVOCATION, "Check a Pending Invocation handle: returns status pending, or its final result if complete."),
        pending_definition(ABANDON_INVOCATION, "Abandon a Pending Invocation handle: it still finishes and is recorded, but its result will not be delivered."),
    ]
}

/// A built-in tool's input schema (its `parameters`).
pub fn builtin_schema(name: &str) -> Option<Value> {
    // Built once: the definitions don't change while the process runs (#773).
    static SCHEMAS: std::sync::OnceLock<std::collections::HashMap<String, Value>> =
        std::sync::OnceLock::new();
    SCHEMAS
        .get_or_init(|| {
            builtin_definitions()
                .into_iter()
                .chain(main_topic_suggestions::definitions())
                .filter_map(|d| {
                    let name = d["function"]["name"].as_str()?.to_string();
                    Some((name, d["function"]["parameters"].clone()))
                })
                .collect()
        })
        .get(name)
        .cloned()
}

/// Lenient input (some models, e.g. Qwen, send nested objects as JSON
/// strings): where `schema` expects an object or array and `value` holds a
/// string that parses as one, use the parsed value. Follows local `$ref`s,
/// `allOf`/`anyOf`/`oneOf` and `additionalProperties`, the shapes MCP
/// servers' schemas use (#773). Returns the paths it changed (`""` is the
/// whole input).
pub fn coerce_json_strings(schema: &Value, value: &mut Value) -> Vec<String> {
    let mut changed = Vec::new();
    coerce_at(schema, schema, value, String::new(), &mut changed, 0);
    changed
}

/// `schema` with a local `$ref` (`#/$defs/X`, `#/definitions/X`) followed.
fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let mut s = schema;
    for _ in 0..8 {
        match s["$ref"].as_str().and_then(|r| r.strip_prefix('#')) {
            Some(pointer) => match root.pointer(pointer) {
                Some(target) => s = target,
                None => break,
            },
            None => break,
        }
    }
    s
}

fn types_of(schema: &Value) -> Vec<&str> {
    match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Whether `value`'s JSON type is one `schema` names (no type: any).
fn type_fits(schema: &Value, value: &Value) -> bool {
    let types = types_of(schema);
    types.is_empty()
        || types.iter().any(|t| match *t {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        })
}

fn coerce_at(
    root: &Value,
    schema: &Value,
    value: &mut Value,
    path: String,
    changed: &mut Vec<String>,
    depth: usize,
) {
    if depth > 32 {
        return;
    }
    let schema = resolve(root, schema);
    // allOf: every branch applies.
    if let Some(all) = schema["allOf"].as_array() {
        for branch in all {
            coerce_at(root, branch, value, path.clone(), changed, depth + 1);
        }
    }
    // anyOf / oneOf: the first branch the coerced value fits.
    for key in ["anyOf", "oneOf"] {
        if let Some(branches) = schema[key].as_array() {
            for branch in branches {
                let branch = resolve(root, branch);
                let mut trial = value.clone();
                let mut trial_changed = Vec::new();
                coerce_at(
                    root,
                    branch,
                    &mut trial,
                    path.clone(),
                    &mut trial_changed,
                    depth + 1,
                );
                if type_fits(branch, &trial) && !types_of(branch).is_empty() {
                    if !trial_changed.is_empty() {
                        *value = trial;
                        changed.extend(trial_changed);
                    }
                    break;
                }
            }
        }
    }
    let types = types_of(schema);
    let wants = |t: &str| types.contains(&t) && !types.contains(&"string");
    if let Value::String(s) = value {
        if wants("object") || wants("array") {
            if let Ok(parsed) = serde_json::from_str::<Value>(s.trim()) {
                if (parsed.is_object() && wants("object")) || (parsed.is_array() && wants("array"))
                {
                    *value = parsed;
                    changed.push(path.clone());
                }
            }
        }
    }
    let join = |k: &str| {
        if path.is_empty() {
            k.to_string()
        } else {
            format!("{path}.{k}")
        }
    };
    match value {
        Value::Object(map) => {
            let props = schema["properties"].as_object();
            for (k, v) in map.iter_mut() {
                let sub = match props.and_then(|p| p.get(k)) {
                    Some(sub) => sub,
                    // Map-like objects: every other key's value schema.
                    None if schema["additionalProperties"].is_object() => {
                        &schema["additionalProperties"]
                    }
                    None => continue,
                };
                coerce_at(root, sub, v, join(k), changed, depth + 1);
            }
        }
        Value::Array(items) if schema["items"].is_object() => {
            for (i, v) in items.iter_mut().enumerate() {
                coerce_at(
                    root,
                    &schema["items"],
                    v,
                    format!("{path}[{i}]"),
                    changed,
                    depth + 1,
                );
            }
        }
        _ => {}
    }
}

/// Provider tool definitions: the built-ins plus registry Tools, sorted by
/// name. Small registries are listed whole. Past `inline_limit`, a Session
/// sees the Tools it has loaded (found, created or called) plus the
/// most-used ones, frozen the first time it lists Tools, and reaches the
/// rest through `find_tools` (SPEC §7.1). The list therefore changes only
/// when the Session loads a Tool, which keeps the request prefix cacheable.
pub fn tool_definitions(
    store: &Store,
    session_id: Option<&str>,
    inline_limit: usize,
) -> Result<Vec<Value>> {
    definitions(store, session_id, inline_limit, true)
}

pub fn preview_tool_definitions(
    store: &Store,
    session_id: Option<&str>,
    inline_limit: usize,
) -> Result<Vec<Value>> {
    definitions(store, session_id, inline_limit, false)
}

fn definitions(
    store: &Store,
    session_id: Option<&str>,
    inline_limit: usize,
    persist: bool,
) -> Result<Vec<Value>> {
    let (all_tools, pinned_names) = if session_id.is_some() {
        let summaries = store.registry_tool_summaries(true)?;
        let pinned_names = summaries
            .iter()
            .filter(|tool| tool.pinned)
            .map(|tool| tool.name.to_lowercase())
            .collect::<std::collections::HashSet<_>>();
        (active_agent_tools(summaries), pinned_names)
    } else {
        (agent_tools(store)?, Default::default())
    };
    let loaded_tool_ids = match session_id {
        Some(session) => store.session_tool_ids(session)?,
        None => Default::default(),
    };
    let mut cached_pins = session_id.and_then(|session| {
        let ids: Vec<&str> = all_tools
            .iter()
            .filter(|tool| loaded_tool_ids.contains(&tool.id))
            .map(|tool| tool.id.as_str())
            .collect();
        store.pinned_definitions_for(session, &ids).ok()
    });
    let mut tools = Vec::new();
    for info in all_tools {
        let pinned = if loaded_tool_ids.contains(&info.id) {
            match cached_pins.as_mut().and_then(|pins| pins.remove(&info.id)) {
                Some(pinned) => Some(pinned),
                None => match session_id {
                    Some(session) => store.pinned_definition(session, &info.id)?,
                    None => None,
                },
            }
        } else {
            None
        };
        let pinned_check = pinned
            .as_ref()
            .and_then(|(_, definition)| serde_json::from_str::<Value>(definition).ok())
            .map(|definition| validate_definition_input_schema(&definition));
        let validation = match pinned_check {
            Some(validation) => validation,
            None => validate_stored_input_schema(&info.input_schema),
        };
        if let Err(error) = validation {
            warn_omitted_tool_schema(&info.id, &info.name, &error);
            continue;
        }
        tools.push(info);
    }
    // Every Session's listing is frozen at its first step (in small and
    // large registries alike): Tool definitions are part of the cached
    // prompt prefix, so a Tool created or used in another Session must not
    // change this one's. A Session's own creations and `find_tools` results
    // are added to it; everything else is reached through `find_tools`.
    let shown: Vec<RegistryToolSummary> = {
        let mut loaded = loaded_tool_ids.clone();
        let active_ids: std::collections::HashSet<&str> =
            tools.iter().map(|tool| tool.id.as_str()).collect();
        loaded.retain(|id| active_ids.contains(id.as_str()));
        let frozen = match session_id {
            Some(s) => store.session_has_filler(s)?,
            None => false,
        };
        if !frozen {
            // Pinned Tools are always listed (they join at this refresh
            // point, never mid-Session, so the cached prefix holds).
            let pinned: Vec<String> = tools
                .iter()
                .filter(|t| t.pinned && !loaded.contains(&t.id))
                .map(|t| t.id.clone())
                .collect();
            if let Some(s) = session_id.filter(|_| persist) {
                store.load_session_tools(s, &pinned, "pinned")?;
            }
            loaded.extend(pinned);
            let mut rest: Vec<&RegistryToolSummary> =
                tools.iter().filter(|t| !loaded.contains(&t.id)).collect();
            rest.sort_by_key(|t| std::cmp::Reverse(t.invocations));
            let filler: Vec<String> = rest
                .into_iter()
                .take(inline_limit.saturating_sub(loaded.len()))
                .map(|t| t.id.clone())
                .collect();
            if let Some(s) = session_id.filter(|_| persist) {
                store.load_session_tools(s, &filler, "filler")?;
            }
            loaded.extend(filler);
        }
        // Pinned Tools first, then the rest; each group by name.
        let mut shown: Vec<RegistryToolSummary> = tools
            .iter()
            .filter(|t| loaded.contains(&t.id))
            .cloned()
            .collect();
        shown.sort_by_cached_key(|t| (!t.pinned, t.name.to_lowercase()));
        shown
    };
    let mut defs = builtin_definitions();
    if let Some(session_id) = session_id {
        if store.topic_suggestion_source(session_id)?.is_some() {
            defs.extend(main_topic_suggestions::definitions());
        }
    }
    if !session_id
        .map(|id| store.is_topic_orchestrator(id))
        .transpose()?
        .unwrap_or(false)
    {
        defs.retain(|definition| {
            !matches!(
                definition["function"]["name"].as_str(),
                Some(
                    TOPIC_RUN_STEP
                        | TOPIC_REQUEST_HARNESS_SUBSTITUTE
                        | TOPIC_WAIT
                        | TOPIC_ANSWER_QUESTION
                        | TOPIC_COMPLETE_FEATURE
                        | TOPIC_FAIL_FEATURE
                        | TOPIC_LIST_CONVERSATIONS
                        | TOPIC_READ_CONVERSATION
                        | TOPIC_SEARCH_CONVERSATIONS
                )
            )
        });
    }
    let trusted_builtins = defs.len();
    // Read after membership writes, and use keyed lookup only: shown still
    // controls order. A failed batch must not make every snapshot look absent.
    let mut pins = session_id.and_then(|session| {
        let ids: Vec<&str> = shown.iter().map(|tool| tool.id.as_str()).collect();
        store.pinned_definitions_for(session, &ids).ok()
    });
    for info in shown {
        // A Session keeps the definition it first listed (a promotion or
        // rollback elsewhere must not rewrite its cached prefix); it picks
        // up the current one after find_tools/read_tool or compaction.
        if let Some(s) = session_id {
            let pinned = match pins.as_mut() {
                Some(pins) => pins.remove(&info.id),
                None => store.pinned_definition(s, &info.id)?,
            };
            if let Some((_, def)) = pinned {
                if let Ok(def) = serde_json::from_str(&def) {
                    if let Err(error) = validate_definition_input_schema(&def) {
                        warn_omitted_tool_schema(&info.id, &info.name, &error);
                        continue;
                    }
                    defs.push(def);
                    continue;
                }
            }
        }
        let def = registry_definition_with_input_schema(
            &info.name,
            &info.description,
            &info.input_schema,
        );
        if let Some(s) = session_id.filter(|_| persist) {
            store.pin_definition(s, &info.id, info.current_version, &def.to_string())?;
            // Preserve legacy read/write ordering, including triggers or
            // refreshes caused by a missing/invalid pin's fallback write.
            // Fully pinned listings keep the bounded batch fast path.
            pins = None;
        }
        defs.push(def);
    }
    // A Tool retired since the Session listed it (an MCP server dropped
    // it, or a user retired it) stays listed, as pinned, until the next
    // refresh point (compaction): removing it would rewrite the cached
    // prefix. Calling it reports that it is retired.
    if let Some(s) = session_id {
        let mut registry: Vec<Value> = defs.split_off(trusted_builtins);
        for (tool_id, def) in store.pinned_inactive(s)? {
            if let Ok(def) = serde_json::from_str::<Value>(&def) {
                let name = fn_name(&def);
                if main_topic_suggestions::is_topic_tool(&name.to_ascii_lowercase()) {
                    continue;
                }
                if let Err(error) = validate_definition_input_schema(&def) {
                    warn_omitted_tool_schema(&tool_id, name, &error);
                    continue;
                }
                registry.push(def);
            }
        }
        // Same order as the listing itself: pinned first, then by name.
        registry.sort_by_key(|d| {
            let name = fn_name(d).to_lowercase();
            (!pinned_names.contains(&name), name)
        });
        defs.extend(registry);
    }
    // Persisted active/inactive definitions are immutable snapshots, but their
    // old raw descriptions still need the current model-facing data boundary.
    // Do not write the projection back or reinterpret any schema value.
    for definition in defs.iter_mut().skip(trusted_builtins) {
        if let Some(function) = definition
            .get_mut("function")
            .and_then(Value::as_object_mut)
        {
            if let Some(description) = function.get("description").and_then(Value::as_str) {
                let description = crate::descriptions::project_model_text(description);
                function.insert("description".into(), Value::String(description));
            }
        }
    }
    Ok(defs)
}

fn fn_name(def: &Value) -> &str {
    def["function"]["name"].as_str().unwrap_or_default()
}

/// A starting input for running a Tool by hand (SPEC §10.4): properties filled
/// with schema hints or values that satisfy their basic shape constraints.
pub fn input_skeleton(schema: &Value) -> Value {
    if let Some(hint) = manual_explicit_skeleton_hint(schema) {
        return hint;
    }
    let mut work = MAX_SKELETON_WORK;
    schema_skeleton(schema, schema, true, &mut Vec::new(), &mut work, 0)
}

fn manual_explicit_skeleton_hint(schema: &Value) -> Option<Value> {
    schema
        .get("default")
        .or_else(|| schema.get("examples").and_then(|values| values.get(0)))
        .or_else(|| schema.get("enum").and_then(|values| values.get(0)))
        .cloned()
}

const MAX_SKELETON_DEPTH: usize = 64;
const MAX_SKELETON_ITEMS: usize = 128;
const MAX_SKELETON_STRING_LENGTH: usize = 4096;
const MAX_SKELETON_WORK: usize = 4096;
const SKELETON_OBJECT_HINT_PRIORITY: u8 = 1;
const SKELETON_ENUM_PRIORITY: u8 = 2;
const SKELETON_CONST_PRIORITY: u8 = 3;

fn schema_skeleton(
    schema: &Value,
    root: &Value,
    include_optional: bool,
    active_refs: &mut Vec<String>,
    work: &mut usize,
    depth: usize,
) -> Value {
    if depth >= MAX_SKELETON_DEPTH || *work == 0 {
        return Value::Null;
    }
    *work -= 1;
    if include_optional {
        if let Some(hint) = manual_explicit_skeleton_hint(schema) {
            return hint;
        }
    }
    let Some(object) = schema.as_object() else {
        return Value::Null;
    };
    let ref_siblings_apply = draft_ref_siblings_apply(schema, true);
    let mut value = Value::Null;
    let mut has_ref = false;
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        has_ref = true;
        if let Some(fragment) = reference.strip_prefix('#') {
            if let Some(pointer) = decode_uri_fragment(fragment) {
                let target = if pointer.is_empty() {
                    Some(root)
                } else if pointer.starts_with('/') {
                    root.pointer(&pointer)
                } else {
                    None
                };
                if let Some(target) = target {
                    if !active_refs.iter().any(|active| active == reference) {
                        active_refs.push(reference.to_string());
                        value = schema_skeleton(
                            target,
                            root,
                            include_optional,
                            active_refs,
                            work,
                            depth + 1,
                        );
                        active_refs.pop();
                    }
                }
            }
        }
    }
    if has_ref && !ref_siblings_apply {
        return value;
    }
    if has_ref
        || ["allOf", "anyOf", "oneOf"]
            .iter()
            .any(|key| object.contains_key(*key))
    {
        if let Some((priority, candidate)) =
            schema_fixed_candidate(schema, root, include_optional, active_refs, work, depth + 1)
        {
            return if priority == SKELETON_OBJECT_HINT_PRIORITY && !include_optional {
                complete_object_hint(schema, root, candidate, active_refs, work, depth + 1)
            } else {
                candidate
            };
        }
    }

    let mut local =
        schema_local_skeleton(schema, root, include_optional, active_refs, work, depth + 1);
    let fixed_value = object.contains_key("const") || object.contains_key("enum");
    if !fixed_value {
        if let Some(branch) = object
            .get("anyOf")
            .or_else(|| object.get("oneOf"))
            .and_then(Value::as_array)
            .and_then(|branches| branches.first())
        {
            local = merge_skeletons(
                local,
                schema_skeleton(branch, root, include_optional, active_refs, work, depth + 1),
                work,
            );
        }
        if let Some(branches) = object.get("allOf").and_then(Value::as_array) {
            for branch in branches {
                if *work == 0 {
                    break;
                }
                local = merge_skeletons(
                    local,
                    schema_skeleton(branch, root, include_optional, active_refs, work, depth + 1),
                    work,
                );
            }
        }
    }
    value = if fixed_value {
        local
    } else {
        merge_skeletons(value, local, work)
    };
    apply_skeleton_constraints(
        schema,
        value,
        root,
        include_optional,
        active_refs,
        work,
        depth + 1,
    )
}

fn local_fixed_skeleton_candidate(schema: &Value) -> Option<(u8, Value)> {
    let object = schema.as_object()?;
    if let Some(constant) = object.get("const") {
        return Some((SKELETON_CONST_PRIORITY, constant.clone()));
    }
    let values = object.get("enum").and_then(Value::as_array)?;
    let preferred = object.get("default");
    let example = object
        .get("examples")
        .and_then(Value::as_array)
        .and_then(|values| values.first());
    let candidate = [preferred, example]
        .into_iter()
        .flatten()
        .find(|candidate| {
            values.contains(candidate) && matches_simple_skeleton_constraints(schema, candidate)
        })
        .cloned()
        .or_else(|| {
            values
                .iter()
                .find(|value| matches_simple_skeleton_constraints(schema, value))
                .or_else(|| values.first())
                .cloned()
        })?;
    Some((SKELETON_ENUM_PRIORITY, candidate))
}

fn prefer_fixed_skeleton_candidate(
    candidate: &mut Option<(u8, Value)>,
    found: Option<(u8, Value)>,
) -> bool {
    if let Some(found) = found {
        if candidate
            .as_ref()
            .map_or(true, |(priority, _)| found.0 > *priority)
        {
            *candidate = Some(found);
        }
    }
    candidate
        .as_ref()
        .is_some_and(|(priority, _)| *priority == SKELETON_CONST_PRIORITY)
}

fn schema_fixed_candidate(
    schema: &Value,
    root: &Value,
    include_optional: bool,
    active_refs: &mut Vec<String>,
    work: &mut usize,
    depth: usize,
) -> Option<(u8, Value)> {
    if depth >= MAX_SKELETON_DEPTH || *work == 0 {
        return None;
    }
    *work -= 1;
    let object = schema.as_object()?;
    let mut candidate = local_fixed_skeleton_candidate(schema);
    if candidate.is_none() && !include_optional {
        let hint = object
            .get("default")
            .filter(|value| value.is_object())
            .or_else(|| {
                object
                    .get("examples")
                    .and_then(Value::as_array)
                    .and_then(|values| values.first())
                    .filter(|value| value.is_object())
            });
        candidate = hint
            .cloned()
            .map(|value| (SKELETON_OBJECT_HINT_PRIORITY, value));
    }
    if candidate
        .as_ref()
        .is_some_and(|(priority, _)| *priority == SKELETON_CONST_PRIORITY)
    {
        return candidate;
    }

    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        if !active_refs.iter().any(|active| active == reference) {
            if let Some(fragment) = reference.strip_prefix('#') {
                if let Some(pointer) = decode_uri_fragment(fragment) {
                    let target = if pointer.is_empty() {
                        Some(root)
                    } else if pointer.starts_with('/') {
                        root.pointer(&pointer)
                    } else {
                        None
                    };
                    if let Some(target) = target {
                        active_refs.push(reference.to_string());
                        let referenced = schema_fixed_candidate(
                            target,
                            root,
                            include_optional,
                            active_refs,
                            work,
                            depth + 1,
                        );
                        active_refs.pop();
                        if prefer_fixed_skeleton_candidate(&mut candidate, referenced) {
                            return candidate;
                        }
                    }
                }
            }
        }
    }

    for branch in object
        .get("allOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if *work == 0 {
            return candidate;
        }
        let found =
            schema_fixed_candidate(branch, root, include_optional, active_refs, work, depth + 1);
        if prefer_fixed_skeleton_candidate(&mut candidate, found) {
            return candidate;
        }
    }
    for key in ["anyOf", "oneOf"] {
        if *work == 0 {
            return candidate;
        }
        if let Some(branch) = object
            .get(key)
            .and_then(Value::as_array)
            .and_then(|branches| branches.first())
        {
            let found = schema_fixed_candidate(
                branch,
                root,
                include_optional,
                active_refs,
                work,
                depth + 1,
            );
            if prefer_fixed_skeleton_candidate(&mut candidate, found) {
                return candidate;
            }
        }
    }
    candidate
}

fn complete_object_hint(
    schema: &Value,
    root: &Value,
    hint: Value,
    active_refs: &mut Vec<String>,
    work: &mut usize,
    depth: usize,
) -> Value {
    let Value::Object(mut fields) = hint else {
        return hint;
    };
    let hint = Value::Object(fields.clone());
    if validate_schema_fragment_in_root(schema, root, &hint) != Some(false) {
        return hint;
    }
    fill_required_object_fields(schema, root, &mut fields, active_refs, work, depth + 1);
    Value::Object(fields)
}

fn validate_schema_fragment_in_root(schema: &Value, root: &Value, value: &Value) -> Option<bool> {
    let pointer = schema_pointer(root, schema)?;
    let root_uri = "urn:formless:tool-smoke-root";
    let registry = jsonschema::Registry::new()
        .add(root_uri, jsonschema::Resource::from_contents(root.clone()))
        .ok()?
        .prepare()
        .ok()?;
    let reference = format!("{root_uri}#{}", encode_pointer_fragment(&pointer));
    let probe_schema = json!({"$ref": reference});
    let validator = jsonschema::options()
        .with_registry(&registry)
        .build(&probe_schema)
        .ok()?;
    Some(validate_against(&validator, value).is_ok())
}

fn schema_pointer(root: &Value, schema: &Value) -> Option<String> {
    fn find(current: &Value, target: &Value, parts: &mut Vec<String>, depth: usize) -> bool {
        if std::ptr::eq(current, target) {
            return true;
        }
        if depth >= MAX_SKELETON_DEPTH {
            return false;
        }
        match current {
            Value::Array(values) => {
                for (index, value) in values.iter().enumerate() {
                    parts.push(index.to_string());
                    if find(value, target, parts, depth + 1) {
                        return true;
                    }
                    parts.pop();
                }
            }
            Value::Object(values) => {
                for (key, value) in values {
                    parts.push(key.replace('~', "~0").replace('/', "~1"));
                    if find(value, target, parts, depth + 1) {
                        return true;
                    }
                    parts.pop();
                }
            }
            _ => {}
        }
        false
    }

    let mut parts = Vec::new();
    if find(root, schema, &mut parts, 0) {
        if parts.is_empty() {
            Some(String::new())
        } else {
            Some(format!("/{}", parts.join("/")))
        }
    } else {
        None
    }
}

fn encode_pointer_fragment(pointer: &str) -> String {
    let mut fragment = String::with_capacity(pointer.len());
    for byte in pointer.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            fragment.push(char::from(byte));
        } else {
            fragment.push_str(&format!("%{byte:02X}"));
        }
    }
    fragment
}

fn fill_required_object_fields(
    schema: &Value,
    root: &Value,
    fields: &mut serde_json::Map<String, Value>,
    active_refs: &mut Vec<String>,
    work: &mut usize,
    depth: usize,
) {
    if depth >= MAX_SKELETON_DEPTH || *work == 0 {
        return;
    }
    *work -= 1;
    let Some(object) = schema.as_object() else {
        return;
    };
    let ref_siblings_apply = draft_ref_siblings_apply(schema, true);
    if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
        if !active_refs.iter().any(|active| active == reference) {
            if let Some(fragment) = reference.strip_prefix('#') {
                if let Some(pointer) = decode_uri_fragment(fragment) {
                    let target = if pointer.is_empty() {
                        Some(root)
                    } else if pointer.starts_with('/') {
                        root.pointer(&pointer)
                    } else {
                        None
                    };
                    if let Some(target) = target {
                        active_refs.push(reference.to_string());
                        fill_required_object_fields(
                            target,
                            root,
                            fields,
                            active_refs,
                            work,
                            depth + 1,
                        );
                        active_refs.pop();
                    }
                }
            }
        }
        if !ref_siblings_apply {
            return;
        }
    }

    if let Some(required) = object.get("required").and_then(Value::as_array) {
        for key in required.iter().filter_map(Value::as_str) {
            if fields.contains_key(key) {
                continue;
            }
            let property_schema = object
                .get("properties")
                .and_then(Value::as_object)
                .and_then(|properties| properties.get(key));
            let additional = object.get("additionalProperties");
            if property_schema.is_none() && additional == Some(&Value::Bool(false)) {
                continue;
            }
            if *work == 0 {
                return;
            }
            *work -= 1;
            let value = property_schema
                .or(additional)
                .map_or(Value::Null, |schema| {
                    schema_skeleton(schema, root, false, active_refs, work, depth + 1)
                });
            fields.insert(key.to_string(), value);
        }
    }

    if let Some(branches) = object.get("allOf").and_then(Value::as_array) {
        for branch in branches {
            if *work == 0 {
                return;
            }
            fill_required_object_fields(branch, root, fields, active_refs, work, depth + 1);
        }
    }
    for key in ["anyOf", "oneOf"] {
        if *work == 0 {
            return;
        }
        if let Some(branch) = object
            .get(key)
            .and_then(Value::as_array)
            .and_then(|branches| branches.first())
        {
            fill_required_object_fields(branch, root, fields, active_refs, work, depth + 1);
        }
    }
}

fn schema_local_skeleton(
    schema: &Value,
    root: &Value,
    include_optional: bool,
    active_refs: &mut Vec<String>,
    work: &mut usize,
    depth: usize,
) -> Value {
    let object = schema.as_object().expect("schema object checked by caller");
    let preferred = object.get("default").cloned();
    let example = object
        .get("examples")
        .and_then(|values| values.get(0))
        .cloned();
    let hinted = preferred.clone().or(example.clone());
    let fixed_value = local_fixed_skeleton_candidate(schema).map(|(_, value)| value);
    if let Some(fixed_value) = fixed_value {
        return fixed_value;
    }
    if let Some(Value::Object(hint)) = hinted.as_ref() {
        if !include_optional {
            return complete_object_hint(
                schema,
                root,
                Value::Object(hint.clone()),
                active_refs,
                work,
                depth + 1,
            );
        }
    }
    let seed = hinted.clone();
    let ty = schema_type(schema, seed.as_ref());
    let mut value = match ty {
        "object" => {
            let required: Vec<&str> = object
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut properties = serde_json::Map::new();
            if let Some(schema_properties) = object.get("properties").and_then(Value::as_object) {
                for (key, property_schema) in schema_properties {
                    if *work == 0 {
                        break;
                    }
                    *work -= 1;
                    let include = include_optional
                        || required.contains(&key.as_str())
                        || has_skeleton_hint(property_schema);
                    if include {
                        properties.insert(
                            key.clone(),
                            schema_skeleton(
                                property_schema,
                                root,
                                include_optional,
                                active_refs,
                                work,
                                depth + 1,
                            ),
                        );
                    }
                }
            }
            for key in required {
                if *work == 0 {
                    break;
                }
                *work -= 1;
                if properties.contains_key(key)
                    || object.get("additionalProperties") == Some(&Value::Bool(false))
                {
                    continue;
                }
                let value = object
                    .get("additionalProperties")
                    .map_or(Value::Null, |additional| {
                        schema_skeleton(
                            additional,
                            root,
                            include_optional,
                            active_refs,
                            work,
                            depth + 1,
                        )
                    });
                properties.insert(key.to_string(), value);
            }
            Value::Object(properties)
        }
        "array" => {
            let mut items = Vec::new();
            let minimum = object
                .get("minItems")
                .and_then(Value::as_u64)
                .unwrap_or_default()
                .min(MAX_SKELETON_ITEMS as u64) as usize;
            let item_schema = object.get("items").unwrap_or(&Value::Null);
            for _ in 0..minimum {
                if *work == 0 {
                    break;
                }
                items.push(schema_skeleton(
                    item_schema,
                    root,
                    include_optional,
                    active_refs,
                    work,
                    depth + 1,
                ));
            }
            Value::Array(items)
        }
        "string" => json!(""),
        "integer" | "number" => json!(0),
        "boolean" => json!(false),
        _ => Value::Null,
    };
    if let Some(preferred) = hinted {
        value = preferred;
    }
    apply_skeleton_constraints(
        schema,
        value,
        root,
        include_optional,
        active_refs,
        work,
        depth + 1,
    )
}

fn schema_type<'a>(schema: &'a Value, seed: Option<&'a Value>) -> &'a str {
    if let Some(types) = schema.get("type") {
        return match types {
            Value::Array(types) => types
                .iter()
                .filter_map(Value::as_str)
                .find(|ty| *ty != "null")
                .or_else(|| types.iter().find_map(Value::as_str))
                .unwrap_or("null"),
            Value::String(ty) => ty,
            _ => "null",
        };
    }
    if schema.get("properties").is_some() || schema.get("required").is_some() {
        return "object";
    }
    match seed {
        Some(Value::Object(_)) => "object",
        Some(Value::Array(_)) => "array",
        Some(Value::String(_)) => "string",
        Some(Value::Number(number)) if number.is_i64() || number.is_u64() => "integer",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
        _ => "null",
    }
}

fn has_skeleton_hint(schema: &Value) -> bool {
    ["const", "default", "examples", "enum"]
        .iter()
        .any(|key| schema.get(key).is_some())
}

fn apply_skeleton_constraints(
    schema: &Value,
    mut value: Value,
    root: &Value,
    include_optional: bool,
    active_refs: &mut Vec<String>,
    work: &mut usize,
    depth: usize,
) -> Value {
    let Some(object) = schema.as_object() else {
        return value;
    };
    if object.contains_key("const") || object.contains_key("enum") {
        return value;
    }
    if let Value::String(string) = &value {
        value = Value::String(schema_string_skeleton(object, string));
    } else if let Value::Number(number) = &value {
        value = schema_number_skeleton(
            object,
            number,
            schema_type(schema, Some(&value)) == "integer",
        );
    } else if let Value::Array(items) = &mut value {
        let minimum = object
            .get("minItems")
            .and_then(Value::as_u64)
            .unwrap_or_default()
            .min(MAX_SKELETON_ITEMS as u64) as usize;
        if let Some(item_schema) = object.get("items") {
            while items.len() < minimum && *work > 0 {
                items.push(schema_skeleton(
                    item_schema,
                    root,
                    include_optional,
                    active_refs,
                    work,
                    depth + 1,
                ));
            }
        } else {
            let additional = minimum.saturating_sub(items.len()).min(*work);
            items.resize(items.len() + additional, Value::Null);
            *work -= additional;
        }
    }
    value
}

fn schema_string_skeleton(schema: &serde_json::Map<String, Value>, seed: &str) -> String {
    let minimum = schema
        .get("minLength")
        .and_then(Value::as_u64)
        .unwrap_or_default()
        .min(MAX_SKELETON_STRING_LENGTH as u64) as usize;
    if seed.chars().count() >= minimum {
        seed.to_string()
    } else {
        "x".repeat(minimum)
    }
}

fn schema_number_skeleton(
    schema: &serde_json::Map<String, Value>,
    seed: &serde_json::Number,
    integer: bool,
) -> Value {
    let mut candidate = if integer && !number_is_integer(seed) {
        serde_json::Number::from(0)
    } else {
        seed.clone()
    };
    if let Some(minimum) = schema.get("minimum").and_then(Value::as_number) {
        if number_is_less_than(&candidate, minimum) {
            candidate = if integer {
                integer_ceiling(minimum).unwrap_or_else(|| serde_json::Number::from(0))
            } else {
                minimum.clone()
            };
        }
    }
    Value::Number(candidate)
}

fn exact_integer(number: &serde_json::Number) -> Option<i128> {
    number
        .as_i64()
        .map(i128::from)
        .or_else(|| number.as_u64().map(i128::from))
}

fn number_is_integer(number: &serde_json::Number) -> bool {
    exact_integer(number).is_some()
        || number
            .as_f64()
            .is_some_and(|value| value.is_finite() && value.fract() == 0.0)
}

fn number_is_less_than(left: &serde_json::Number, right: &serde_json::Number) -> bool {
    match (exact_integer(left), exact_integer(right)) {
        (Some(left), Some(right)) => left < right,
        _ => left
            .as_f64()
            .zip(right.as_f64())
            .is_some_and(|(left, right)| left < right),
    }
}

fn integer_ceiling(number: &serde_json::Number) -> Option<serde_json::Number> {
    if number_is_integer(number) {
        return Some(number.clone());
    }
    serde_json::Number::from_f64(number.as_f64()?.ceil())
}

fn matches_simple_skeleton_constraints(schema: &Value, value: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return true;
    };
    if let Value::String(string) = value {
        if object
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|minimum| string.chars().count() < minimum as usize)
        {
            return false;
        }
    }
    if let (Some(number), Some(minimum)) = (
        value.as_number(),
        object.get("minimum").and_then(Value::as_number),
    ) {
        if number_is_less_than(number, minimum) {
            return false;
        }
    }
    if let Value::Array(items) = value {
        if object
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|minimum| items.len() < minimum as usize)
        {
            return false;
        }
    }
    true
}

fn merge_skeletons(base: Value, overlay: Value, work: &mut usize) -> Value {
    if *work == 0 {
        return base;
    }
    *work -= 1;
    match (base, overlay) {
        (base, Value::Null) => base,
        (Value::Object(mut base), Value::Object(overlay)) => {
            for (key, value) in overlay {
                if let Some(existing) = base.remove(&key) {
                    base.insert(key, merge_skeletons(existing, value, work));
                } else {
                    base.insert(key, value);
                }
            }
            Value::Object(base)
        }
        (Value::Array(mut base), Value::Array(overlay)) => {
            for (index, value) in overlay.into_iter().enumerate() {
                if index < base.len() {
                    let existing = std::mem::replace(&mut base[index], Value::Null);
                    base[index] = merge_skeletons(existing, value, work);
                } else {
                    base.push(value);
                }
            }
            Value::Array(base)
        }
        (Value::Number(base), Value::Number(overlay)) => {
            if number_is_less_than(&base, &overlay) {
                Value::Number(overlay)
            } else {
                Value::Number(base)
            }
        }
        (Value::String(base), Value::String(overlay)) => {
            if base.chars().count() < overlay.chars().count() {
                Value::String(overlay)
            } else {
                Value::String(base)
            }
        }
        (Value::Null, overlay) => overlay,
        (_, overlay) => overlay,
    }
}

#[cfg(test)]
mod skeleton_tests {
    use super::*;

    #[test]
    fn skeletons_follow_the_input_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "url": {"type": "string"},
                "limit": {"type": "integer", "default": 5},
                "mode": {"enum": ["fast", "full"]},
                "tags": {"type": "array", "items": {"type": "string"}},
                "deep": {"type": ["boolean", "null"]},
                "opts": {"properties": {"retry": {"type": "number"}}},
            }
        });
        assert_eq!(
            input_skeleton(&schema),
            json!({"url": "", "limit": 5, "mode": "fast", "tags": [], "deep": false, "opts": {"retry": 0}})
        );
        assert_eq!(input_skeleton(&json!({})), Value::Null);
        assert_eq!(minimal_input(&json!({})), json!({}));
    }

    #[test]
    fn nested_manual_hints_consume_generation_work() {
        let schema = json!({
            "type": "array",
            "minItems": 6,
            "items": {"default": "hint"}
        });
        let mut work = 3;

        let input = schema_local_skeleton(&schema, &schema, true, &mut Vec::new(), &mut work, 0);

        assert_eq!(input, json!(["hint", "hint", "hint"]));
        assert_eq!(work, 0);
    }

    #[test]
    fn smoke_inputs_follow_refs_compositions_and_constraints() {
        let schema = json!({
            "type": "object",
            "required": ["mode", "constant", "defaulted", "sample", "union", "choice", "number", "text", "tags", "typed", "nested", "extra"],
            "properties": {
                "mode": {"enum": ["fast", "full"]},
                "constant": {"const": 7},
                "defaulted": {"type": "integer", "default": 8, "minimum": 4},
                "sample": {"type": "string", "examples": ["sample"]},
                "union": {"anyOf": [{"type": "string", "const": "first"}, {"type": "string", "const": "second"}]},
                "choice": {"oneOf": [{"type": "string", "const": "first"}, {"type": "string", "const": "second"}]},
                "number": {"type": "integer", "minimum": 3},
                "text": {"type": "string", "minLength": 3},
                "tags": {"type": "array", "minItems": 2, "items": {"type": "integer", "minimum": 1}},
                "typed": {"type": ["string", "null"], "minLength": 2},
                "nested": {"$ref": "#/$defs/nested"}
            },
            "allOf": [{
                "required": ["extra"],
                "properties": {"extra": {"type": "integer", "minimum": 2}}
            }],
            "$defs": {
                "nested": {
                    "type": "object",
                    "required": ["key"],
                    "properties": {"key": {"type": "string", "minLength": 2}}
                }
            }
        });
        let input = smoke_input(&schema).unwrap();
        assert_eq!(input["mode"], "fast");
        assert_eq!(input["constant"], 7);
        assert_eq!(input["defaulted"], 8);
        assert_eq!(input["sample"], "sample");
        assert_eq!(input["union"], "first");
        assert_eq!(input["choice"], "first");
        assert_eq!(input["number"], 3);
        assert_eq!(input["text"].as_str().unwrap().chars().count(), 3);
        assert_eq!(input["tags"], json!([1, 1]));
        assert_eq!(input["typed"].as_str().unwrap().chars().count(), 2);
        assert_eq!(input["nested"]["key"].as_str().unwrap().chars().count(), 2);
        assert_eq!(input["extra"], 2);
    }

    #[test]
    fn smoke_inputs_prefer_compatible_hints_and_keep_large_integers_exact() {
        let largest = u64::MAX;
        let schema = json!({
            "type": "object",
            "required": ["default", "example", "fallback", "constant", "enumerated", "large_default"],
            "properties": {
                "default": {"type": "string", "default": "chosen", "enum": ["first", "chosen"]},
                "example": {"type": "string", "examples": ["sample"], "enum": ["first", "sample"]},
                "fallback": {"type": "string", "default": "not-listed", "examples": ["sample"], "enum": ["first", "sample"]},
                "constant": {"type": "integer", "const": largest},
                "enumerated": {"type": "integer", "default": largest, "enum": [largest, 1]},
                "large_default": {"type": "integer", "default": largest, "minimum": largest - 1}
            }
        });

        let input = smoke_input(&schema).unwrap();
        assert_eq!(input["default"], "chosen");
        assert_eq!(input["example"], "sample");
        assert_eq!(input["fallback"], "sample");
        assert_eq!(input["constant"], json!(largest));
        assert_eq!(input["enumerated"], json!(largest));
        assert_eq!(input["large_default"], json!(largest));
    }

    #[test]
    fn object_defaults_and_examples_override_generated_property_values() {
        let schema = json!({
            "type": "object",
            "required": ["defaulted", "sampled"],
            "properties": {
                "defaulted": {
                    "type": "object",
                    "default": {"count": -5, "text": "a"},
                    "required": ["count", "text"],
                    "properties": {
                        "count": {"type": "integer"},
                        "text": {"type": "string", "default": "longer"}
                    }
                },
                "sampled": {
                    "type": "object",
                    "examples": [{"count": -7, "text": "b"}],
                    "required": ["count", "text"],
                    "properties": {
                        "count": {"type": "integer"},
                        "text": {"type": "string", "default": "longer"}
                    }
                }
            }
        });

        let input = smoke_input(&schema).unwrap();
        assert_eq!(input["defaulted"], json!({"count": -5, "text": "a"}));
        assert_eq!(input["sampled"], json!({"count": -7, "text": "b"}));
    }

    #[test]
    fn object_hints_do_not_gain_optional_generated_properties() {
        let schema = json!({
            "type": "object",
            "required": ["defaulted", "sampled"],
            "properties": {
                "defaulted": {
                    "type": "object",
                    "default": {"a": 1},
                    "maxProperties": 1,
                    "properties": {
                        "a": {"type": "integer", "default": 1},
                        "b": {"type": "integer", "default": 2}
                    }
                },
                "sampled": {
                    "type": "object",
                    "examples": [{"a": 1}],
                    "maxProperties": 1,
                    "properties": {
                        "a": {"type": "integer", "default": 1},
                        "b": {"type": "integer", "default": 2}
                    }
                }
            }
        });

        let input = smoke_input(&schema).unwrap();
        assert_eq!(input["defaulted"], json!({"a": 1}));
        assert_eq!(input["sampled"], json!({"a": 1}));

        let manual = input_skeleton(&schema);
        assert_eq!(manual["defaulted"], json!({"a": 1}));
        assert_eq!(manual["sampled"], json!({"a": 1}));
    }

    #[test]
    fn manual_input_skeleton_returns_explicit_hints_before_generation() {
        for (schema, expected) in [
            (
                json!({
                    "default": {"a": 1},
                    "examples": [{"a": 2}],
                    "enum": [{"a": 3}],
                    "properties": {"b": {"type": "integer"}}
                }),
                json!({"a": 1}),
            ),
            (
                json!({"examples": [{"a": 2}, {"a": 3}], "enum": [{"a": 4}]}),
                json!({"a": 2}),
            ),
            (json!({"enum": [{"a": 4}, {"a": 5}]}), json!({"a": 4})),
        ] {
            assert_eq!(input_skeleton(&schema), expected);
        }
    }

    #[test]
    fn object_hints_fill_missing_required_fields_without_optional_fields() {
        let schema = json!({
            "type": "object",
            "required": ["defaulted", "sampled"],
            "properties": {
                "defaulted": {
                    "type": "object",
                    "default": {"a": 1},
                    "required": ["a", "b"],
                    "maxProperties": 2,
                    "properties": {
                        "a": {"type": "integer"},
                        "b": {"type": "string", "default": "required"},
                        "optional": {"type": "string", "default": "skip"}
                    }
                },
                "sampled": {
                    "type": "object",
                    "examples": [{"a": 2}],
                    "required": ["a", "b"],
                    "maxProperties": 2,
                    "properties": {
                        "a": {"type": "integer"},
                        "b": {"type": "integer", "default": 3},
                        "optional": {"type": "integer", "default": 4}
                    }
                }
            }
        });

        let input = smoke_input(&schema).unwrap();
        assert_eq!(input["defaulted"], json!({"a": 1, "b": "required"}));
        assert_eq!(input["sampled"], json!({"a": 2, "b": 3}));
    }

    #[test]
    fn object_hints_fill_missing_required_fields_through_root_local_refs() {
        let schema = json!({
            "type": "object",
            "required": ["nested"],
            "properties": {
                "nested": {
                    "$ref": "#/$defs/payload",
                    "default": {"name": "kept"}
                }
            },
            "$defs": {
                "payload": {
                    "type": "object",
                    "required": ["name", "count"],
                    "properties": {
                        "name": {"type": "string"},
                        "count": {"type": "integer", "default": 7}
                    }
                }
            }
        });

        assert_eq!(
            smoke_input(&schema).unwrap(),
            json!({"nested": {"name": "kept", "count": 7}})
        );
    }

    #[test]
    fn valid_object_hint_matching_later_one_of_branch_stays_exact() {
        let schema = json!({
            "type": "object",
            "required": ["choice"],
            "properties": {
                "choice": {
                    "default": {"right": "kept"},
                    "oneOf": [
                        {
                            "type": "object",
                            "required": ["left"],
                            "properties": {"left": {"type": "string"}}
                        },
                        {
                            "type": "object",
                            "required": ["right"],
                            "properties": {"right": {"type": "string"}}
                        }
                    ]
                }
            }
        });

        assert_eq!(
            smoke_input(&schema).unwrap(),
            json!({"choice": {"right": "kept"}})
        );
    }

    #[test]
    fn all_of_scalar_constraints_are_merged_independent_of_order() {
        for branches in [
            json!([{"type": "integer", "minimum": 3}, {"type": "integer", "minimum": 1}]),
            json!([{"type": "integer", "minimum": 1}, {"type": "integer", "minimum": 3}]),
        ] {
            let schema = json!({"allOf": branches});
            assert_eq!(smoke_input(&schema).unwrap(), json!(3));
        }
    }

    #[test]
    fn all_of_fixed_candidates_precede_type_heuristics_in_either_order() {
        for branches in [
            json!([{"const": -5}, {"type": "integer"}]),
            json!([{"type": "integer"}, {"const": -5}]),
        ] {
            assert_eq!(smoke_input(&json!({"allOf": branches})).unwrap(), json!(-5));
        }
    }

    #[test]
    fn any_of_and_one_of_candidate_search_use_only_the_first_branch() {
        for schema in [
            json!({"anyOf": [{"type": "string"}, {"const": 5}]}),
            json!({"oneOf": [{"type": "string"}, {"const": 5}]}),
        ] {
            assert_eq!(smoke_input(&schema).unwrap(), json!(""));
        }
    }

    #[test]
    fn cyclic_local_refs_make_smoke_input_inconclusive() {
        let schema = json!({
            "type": "object",
            "required": ["node"],
            "properties": {"node": {"$ref": "#/$defs/node"}},
            "$defs": {
                "node": {
                    "type": "object",
                    "required": ["next"],
                    "properties": {"next": {"$ref": "#/$defs/node"}}
                }
            }
        });
        assert!(smoke_input(&schema).is_err());
    }

    #[test]
    fn shared_local_refs_stop_at_the_global_work_budget() {
        let depth = 14;
        let mut definitions = serde_json::Map::new();
        definitions.insert(
            "level_0".to_string(),
            json!({"type": "object", "required": ["leaf"], "properties": {"leaf": {"type": "string"}}}),
        );
        for level in 1..=depth {
            let child = format!("#/$defs/level_{}", level - 1);
            definitions.insert(
                format!("level_{level}"),
                json!({
                    "type": "object",
                    "required": ["left", "right"],
                    "properties": {"left": {"$ref": child}, "right": {"$ref": child}}
                }),
            );
        }
        let schema = json!({
            "type": "object",
            "required": ["tree"],
            "properties": {"tree": {"$ref": format!("#/$defs/level_{depth}")}},
            "$defs": definitions
        });
        let mut work = MAX_SKELETON_WORK;

        let _generated = schema_skeleton(&schema, &schema, false, &mut Vec::new(), &mut work, 0);
        assert_eq!(work, 0);
    }

    #[test]
    fn smoke_input_reports_when_constraints_cannot_be_satisfied() {
        let schema = json!({
            "type": "object",
            "required": ["value"],
            "properties": {"value": {"type": "string", "minLength": 3, "maxLength": 2}}
        });
        assert!(smoke_input(&schema)
            .unwrap_err()
            .to_string()
            .contains("generated input does not match input_schema"));
    }

    #[test]
    fn smoke_outputs_are_checked_against_the_full_output_schema() {
        let schema = json!({
            "type": "object",
            "required": ["result"],
            "properties": {"result": {"type": "integer", "minimum": 0}},
            "additionalProperties": false
        });
        validate_smoke_output(&schema, &json!({"result": 1})).unwrap();
        assert!(validate_smoke_output(&schema, &json!({"resutl": 1}))
            .unwrap_err()
            .to_string()
            .contains("output does not match output_schema"));
    }

    #[test]
    fn smoke_outputs_reject_nested_ref_composition_and_constraint_violations() {
        let schema = json!({
            "type": "object",
            "required": ["payload"],
            "properties": {"payload": {"$ref": "#/$defs/payload"}},
            "$defs": {
                "payload": {
                    "allOf": [
                        {
                            "type": "object",
                            "required": ["name", "count", "details"],
                            "properties": {
                                "name": {"type": "string", "minLength": 2},
                                "count": {"type": "integer", "minimum": 3},
                                "details": {"$ref": "#/$defs/details"}
                            }
                        },
                        {"properties": {"count": {"type": "integer", "minimum": 1}}}
                    ]
                },
                "details": {
                    "oneOf": [{
                        "type": "object",
                        "required": ["status"],
                        "properties": {"status": {"enum": ["ok", "ready"]}}
                    }]
                }
            }
        });
        validate_smoke_output(
            &schema,
            &json!({"payload": {"name": "ok", "count": 3, "details": {"status": "ok"}}}),
        )
        .unwrap();
        assert!(validate_smoke_output(
            &schema,
            &json!({"payload": {"name": "x", "count": 2, "details": {"status": "bad"}}}),
        )
        .unwrap_err()
        .to_string()
        .contains("output does not match output_schema"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_dependencies_allow_comments_but_not_computed_names() {
        assert_eq!(
            code_dependencies(
                "tools.call /*callee*/ (/*argument*/ 'target' /*delimiter*/, {});
                 modules.load('utility' // delimiter
                 );
                 requireModule('part' /* computed */ + '_name');
                 notrequireModule('unrelated');"
            ),
            (vec!["target".into()], vec!["utility".into()])
        );
    }

    #[test]
    fn bm25_counts_a_document_once_even_when_multiple_prefixes_match() {
        let docs =
            ["parse parser parse", "parser", "unrelated"].map(|description| RegistryToolSummary {
                name: "fixture".into(),
                description: description.into(),
                ..Default::default()
            });
        let corpus = Bm25Corpus::build(&docs, false);
        // 3x name + description. Two, not three, documents match.
        let expected = |frequency: f64, len: f64| {
            let idf = (1.0_f64 + 1.5 / 2.5).ln();
            idf * frequency * 2.2 / (frequency + 1.2 * (0.25 + 0.75 * len / (14.0 / 3.0)))
        };
        for (term, first, second) in [("parse", 2.5, 0.5), ("parser", 2.0, 1.0)] {
            let scores = corpus.scores(stems(term));
            assert!((scores[0] - expected(first, 6.0)).abs() < 1e-12);
            assert!((scores[1] - expected(second, 4.0)).abs() < 1e-12);
            assert_eq!(scores[2], 0.0);
        }
    }

    #[test]
    fn indexed_search_keeps_usage_live_and_invalidates_for_metadata_and_version_changes() {
        let store = Store::open_in_memory().unwrap();
        let add = |name: &str, description: &str| {
            store
                .create_tool_version(
                    name,
                    description,
                    "{}",
                    "{}",
                    "function run() {}",
                    &Default::default(),
                    64,
                    "test",
                )
                .unwrap()
                .0
        };
        let a = add("ledger_a", "ledger records");
        let b = add("ledger_b", "ledger records");
        let index = ToolSearchIndex::load(&store).unwrap();
        let rank = || {
            index.rank(
                "ledger",
                2,
                "bm25",
                Some(&store.tool_search_usage().unwrap()),
            )
        };
        assert_eq!(rank()[0].id, a.id);
        let stamp = store.tool_search_fingerprint().unwrap();
        store
            .record_invocation(
                &b.id, 1, None, None, None, "success", "", "{}", "{}", "", 1, 10,
            )
            .unwrap();
        let ranked = rank();
        assert_eq!(ranked[0].id, b.id);
        assert_eq!(
            (ranked[0].invocations, ranked[0].success_rate),
            (1, Some(1.0))
        );
        assert_eq!(store.tool_search_fingerprint().unwrap(), stamp);
        let mut previous = stamp;
        let mut changed = || {
            let current = store.tool_search_fingerprint().unwrap();
            assert_ne!(current, previous);
            previous = current;
        };
        store.set_tool_title(&a.id, "index title").unwrap();
        changed();
        store.set_tool_tags(&a.id, &["tagged".into()]).unwrap();
        changed();
        store.set_tool_disabled(&a.id, true).unwrap();
        changed();
        store.set_tool_disabled(&a.id, false).unwrap();
        changed();
        add("ledger_a", "new edition");
        changed();
        store.rollback_tool(&a.id, 1).unwrap();
        changed();
        store.set_tool_retired(&a.id, true).unwrap();
        changed();
        store.set_tool_retired(&a.id, false).unwrap();
        changed();
        assert!(store.purge_tool(&a.id).unwrap());
        changed();
    }

    #[test]
    fn indexed_duplicate_hints_match_the_full_report_including_ties() {
        let store = Store::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for (name, code) in [
            ("read_file", "function run(){ return 1 }"),
            ("file_text_read", "function run(){ return 2 }"),
            ("alpha", "function run(){ return 1 }"),
            ("zeta", "function run(){ return 1 }"),
            ("mcp__raw__read", "function run(){ return 1 }"),
            ("retired", "function run(){ return 1 }"),
        ] {
            let (info, _) = store
                .create_tool_version(
                    name,
                    "read the file",
                    "{}",
                    "{}",
                    code,
                    &Default::default(),
                    64,
                    "test",
                )
                .unwrap();
            ids.push(info.id);
        }
        store.set_tool_disabled(&ids[2], true).unwrap();
        store.set_tool_retired(&ids[5], true).unwrap();
        let all = store.current_tools().unwrap();
        let pairs = crate::dupes::near_duplicates(&all);
        let signatures = store.tool_duplicate_signatures().unwrap();
        assert_eq!(
            crate::dupes::similar_names(&signatures, "read_file"),
            ["alpha", "zeta", "file_text_read"]
        );
        for (tool, _) in all {
            let expected: Vec<_> = pairs
                .iter()
                .filter_map(|p| {
                    (p.a == tool.name)
                        .then_some(p.b.as_str())
                        .or((p.b == tool.name).then_some(p.a.as_str()))
                })
                .collect();
            assert_eq!(
                crate::dupes::similar_names(&signatures, &tool.name),
                expected
            );
        }
    }

    #[test]
    fn bm25_searches_thai_chinese_and_english_fixture_descriptions() {
        let store = Store::open_in_memory().unwrap();
        let capabilities = formless_runtime::Capabilities::default();
        let add_tool = |name: &str, description: &str| {
            store
                .create_tool_version(
                    name,
                    description,
                    "{}",
                    "{}",
                    "function run(input){}",
                    &capabilities,
                    64,
                    "test",
                )
                .unwrap();
        };
        add_tool("thai_pdf_summary", "สรุปเนื้อหาจากไฟล์ PDF");
        add_tool("thai_meeting_notes", "สรุปการประชุมและเนื้อเรื่อง");
        add_tool("chinese_page_summary", "读取并总结网页内容");
        add_tool("chinese_report_summary", "总结报告");
        add_tool(
            "english_report_downloader",
            "Download the latest report file",
        );
        add_tool("english_report_archiver", "Archive the report");

        for (query, expected_name, distractor_name) in [
            ("สรุปไฟล์", "thai_pdf_summary", "thai_meeting_notes"),
            ("เนื้อหา", "thai_pdf_summary", "thai_meeting_notes"),
            ("总结网页", "chinese_page_summary", "chinese_report_summary"),
            (
                "download report",
                "english_report_downloader",
                "english_report_archiver",
            ),
        ] {
            let results = search_tools_bm25(&store, query, 10).unwrap();
            let target_rank = results
                .iter()
                .position(|tool| tool.name == expected_name)
                .unwrap_or_else(|| {
                    panic!("query {query:?} did not find {expected_name}: {results:?}")
                });
            let distractor_rank = results
                .iter()
                .position(|tool| tool.name == distractor_name)
                .unwrap_or_else(|| {
                    panic!("query {query:?} did not find distractor {distractor_name}: {results:?}")
                });
            assert!(
                target_rank < distractor_rank,
                "query {query:?} ranked {distractor_name} ahead of {expected_name}: {results:?}"
            );
        }
    }

    #[test]
    fn bm25_searches_single_grapheme_thai_fragment_with_unrelated_controls() {
        let store = Store::open_in_memory().unwrap();
        let capabilities = formless_runtime::Capabilities::default();
        let add_tool = |name: &str, description: &str| {
            store
                .create_tool_version(
                    name,
                    description,
                    "{}",
                    "{}",
                    "function run(input){}",
                    &capabilities,
                    64,
                    "test",
                )
                .unwrap();
        };
        add_tool("thai_water_reminder", "เตือนดื่มน้ำ");
        add_tool("thai_tea_reminder", "เตือนดื่มชา");
        add_tool("thai_meeting_notes", "บันทึกการประชุม");
        add_tool("chinese_tax_lookup", "税率查询");
        add_tool(
            "english_report_downloader",
            "Download the latest report file",
        );

        let results = search_tools_bm25(&store, "น้ำ", 10).unwrap();
        assert_eq!(
            results
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            vec!["thai_water_reminder"],
            "unexpected results for one-grapheme Thai query: {results:?}"
        );
    }

    #[test]
    fn bm25_ranks_repeated_graphemes_above_singleton_duplicate() {
        let store = Store::open_in_memory().unwrap();
        let capabilities = formless_runtime::Capabilities::default();
        let add_tool = |name: &str, description: &str| {
            store
                .create_tool_version(
                    name,
                    description,
                    "{}",
                    "{}",
                    "function run(input){}",
                    &capabilities,
                    64,
                    "test",
                )
                .unwrap();
        };
        add_tool("water_single", "水");
        add_tool("water_repeated", "水水");

        let results = search_tools_bm25(&store, "水", 10).unwrap();
        let repeated_rank = results
            .iter()
            .position(|tool| tool.name == "water_repeated")
            .unwrap_or_else(|| panic!("repeated grapheme result missing: {results:?}"));
        let single_rank = results
            .iter()
            .position(|tool| tool.name == "water_single")
            .unwrap_or_else(|| panic!("single grapheme result missing: {results:?}"));
        assert!(
            repeated_rank < single_rank,
            "single-occurrence result outranked repeated graphemes: {results:?}"
        );
    }

    #[test]
    fn bm25_avoids_duplicate_root_terms_but_keeps_repeated_grams() {
        assert_eq!(bm25_tokens_with_script_unigrams("水", true), ["水"]);
        assert_eq!(bm25_tokens("水库"), ["水库"]);
        assert_eq!(
            bm25_tokens_with_script_unigrams("水水", true),
            ["水水", "水", "水"]
        );
        assert_eq!(
            bm25_tokens("水库水库"),
            ["水库水库", "水库", "库水", "水库"]
        );
    }

    #[test]
    fn bm25_prefix_and_stemming_gates_count_characters() {
        assert!(!word_match("ก", "กำลัง"));
        assert!(word_match("file", "files"));
        assert!(!word_match("甲乙", "甲乙丙"));
        assert!(word_match("甲乙丙", "甲乙丙丁"));
        assert_eq!(stems("cats"), ["cat"]);
        assert_eq!(stems("gas"), ["gas"]);
        assert_eq!(stems("猫s"), ["猫s"]);
        assert_eq!(bm25_tokens("นื้"), ["นื้"]);
        let thai_grams = bm25_tokens("เนื้อหา");
        assert!(thai_grams.contains(&"นื้อ".to_string()));
        assert!(!thai_grams.contains(&"นื".to_string()));
    }

    #[test]
    fn ask_user_schema_accepts_plain_string_options() {
        let schema = builtin_schema(ASK_USER).unwrap();
        let validator = compile_schema(&schema).unwrap();
        for input in [
            json!({"question": "Pick one", "options": ["A", "B"]}),
            json!({"questions": [{"question": "Pick one", "options": ["A", "B"]}]}),
        ] {
            validate_against(&validator, &input).unwrap();
        }
    }

    #[test]
    fn schedule_run_schema_documents_natural_schedules_and_source_text() {
        let definition = schedule_run_definition();
        let description = definition["function"]["description"].as_str().unwrap();
        let schedule = definition["function"]["parameters"]["properties"]["cron"]["description"]
            .as_str()
            .unwrap();
        assert!(
            description.contains("natural-language schedule"),
            "{description}"
        );
        assert!(
            description.contains("preserved as schedule_text"),
            "{description}"
        );
        assert!(schedule.contains("every weekday at 9am"), "{schedule}");
        assert!(
            schedule.contains("preserved as schedule_text"),
            "{schedule}"
        );
    }

    #[test]
    fn object_input_schema_semantics_follow_instance_types_and_combinators() {
        let accepted = [
            json!({"type": "object"}),
            json!({"properties": {"name": {"type": "string"}}}),
            json!({
                "allOf": [{
                    "type": "object",
                    "properties": {"name": {"type": "string"}}
                }]
            }),
            json!({"$defs": {"Object": {"type": "object"}}, "$ref": "#/$defs/Object"}),
            json!({"not": {"type": "string"}}),
        ];
        for schema in accepted {
            compile_schema(&schema).unwrap();
            validate_object_input_schema(&schema).unwrap();
        }

        let rejected = [
            json!({"type": "string"}),
            json!({"type": "array", "items": {"type": "string"}}),
            json!({"anyOf": [{"type": "string"}, {"type": "array"}]}),
            json!({"oneOf": [{"type": "object"}, {"type": "object"}]}),
            json!({"$defs": {"String": {"type": "string"}}, "$ref": "#/$defs/String"}),
            json!({"$defs": {"Scalar Input": {"type": "string"}}, "$ref": "#/$defs/Scalar%20Input"}),
            json!({"not": {"type": "object"}}),
        ];
        for schema in rejected {
            compile_schema(&schema).unwrap();
            let error = validate_object_input_schema(&schema)
                .unwrap_err()
                .to_string();
            assert!(error.contains("input_schema"), "{error}");
            assert!(error.contains("provider function parameters"), "{error}");
        }
    }

    #[test]
    fn tool_schemas_require_external_references_to_be_supplied_locally() {
        let url = "https://schemas.example.invalid/value";
        let external = json!({"type": "object", "properties": {"value": {"$ref": url}}});
        let error = compile_schema(&external)
            .err()
            .expect("unresolved reference must fail");
        assert!(error.to_string().contains(url), "{error}");

        let mut bundled = external;
        bundled["$defs"] = json!({"value": {"$id": url, "type": "integer"}});
        let validator = compile_schema(&bundled).unwrap();
        assert!(validator.is_valid(&json!({"value": 7})));
        assert!(!validator.is_valid(&json!({"value": "seven"})));
    }

    #[test]
    fn object_input_schema_resolves_local_refs_within_nested_id_resources() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "$defs": {
                "leaf": {"type": "string"},
                "nested": {
                    "$id": "https://example.test/nested.json",
                    "type": "object",
                    "$defs": {"leaf": {"type": "object"}},
                    "allOf": [{"$ref": "#/$defs/leaf"}]
                }
            },
            "allOf": [{"$ref": "#/$defs/nested"}]
        });
        compile_schema(&schema).unwrap();
        validate_object_input_schema(&schema).unwrap();
    }

    #[test]
    fn draft_7_ref_siblings_do_not_constrain_object_inputs() {
        let legacy = json!({
            "$schema": "http://json-schema.org/draft-07/schema#",
            "$defs": {"object": {"type": "object"}},
            "$ref": "#/$defs/object",
            "not": {"type": "object"}
        });
        compile_schema(&legacy).unwrap();
        validate_object_input_schema(&legacy).unwrap();

        let current = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {"object": {"type": "object"}},
            "$ref": "#/$defs/object",
            "not": {"type": "object"}
        });
        assert!(validate_object_input_schema(&current).is_err());
    }

    #[test]
    fn repeated_shared_schema_refs_use_completed_results() {
        let depth = 16;
        let mut definitions = serde_json::Map::new();
        for index in (0..depth).rev() {
            let schema = if index + 1 == depth {
                json!({"type": "object"})
            } else {
                let reference = format!("#/$defs/node{}", index + 1);
                json!({
                    "type": "object",
                    "allOf": [{"$ref": reference}, {"$ref": reference}]
                })
            };
            definitions.insert(format!("node{index}"), schema);
        }
        let schema = json!({
            "type": "object",
            "$defs": definitions,
            "allOf": [{"$ref": "#/$defs/node0"}]
        });
        let mut state = SchemaCheckState::default();
        assert!(schema_can_describe_object(
            &schema, &schema, true, &mut state
        ));
        assert_eq!(state.completed_refs.len(), depth);
        assert_eq!(state.cycle_count, 0);
    }

    #[test]
    fn joined_current_input_schema_drives_search_documents() {
        let store = Store::open_in_memory().unwrap();
        let initial_schema = r#"{"type":"object","properties":{"oldneedle":{"type":"string"}}}"#;
        let current_schema =
            r#"{"type":"object","properties":{"currentneedle":{"type":"string"}}}"#;
        let (tool, _) = store
            .create_tool_version(
                "schema_batch_search",
                "schema batch fixture",
                initial_schema,
                "{}",
                "function run(input){return input;}",
                &formless_runtime::Capabilities::default(),
                64,
                "agent",
            )
            .unwrap();
        let (_, current_version) = store
            .create_tool_version_with_schema_policy(
                &tool.name,
                "schema batch fixture",
                current_schema,
                "{}",
                "function run(input){return input;}",
                &formless_runtime::Capabilities::default(),
                64,
                "agent",
                crate::tool_compatibility::SchemaWritePolicy::Agent {
                    allow_breaking: true,
                },
            )
            .unwrap();

        let summaries = store.registry_tool_summaries(false).unwrap();
        let current_entry = summaries
            .iter()
            .find(|summary| summary.id == tool.id)
            .unwrap();
        assert_eq!(current_entry.current_version, current_version);
        assert_eq!(current_entry.input_schema, current_schema);
        assert!(search_tools_bm25(&store, "currentneedle", 10)
            .unwrap()
            .iter()
            .any(|result| result.id == tool.id));
        assert!(!search_tools_bm25(&store, "oldneedle", 10)
            .unwrap()
            .iter()
            .any(|result| result.id == tool.id));
    }

    #[test]
    fn listing_and_definition_query_counts_do_not_scale_with_registry_size() {
        let store = Store::open_in_memory().unwrap();
        let caps = formless_runtime::Capabilities::default();
        let add_tool = |index: usize| {
            store
                .create_tool_version(
                    &format!("query_count_{index:03}"),
                    "query count fixture",
                    r#"{"type":"object"}"#,
                    "{}",
                    "function run(){}",
                    &caps,
                    64,
                    "test",
                )
                .unwrap();
        };
        add_tool(0);

        let (_, one_list_query) =
            store.count_forecast_statements(|| store.list_tool_summaries(false).unwrap());
        let (_, one_definition_query) =
            store.count_forecast_statements(|| tool_definitions(&store, None, 40).unwrap());

        for index in 1..50 {
            add_tool(index);
        }

        let (_, many_list_queries) =
            store.count_forecast_statements(|| store.list_tool_summaries(false).unwrap());
        let (_, many_definition_queries) =
            store.count_forecast_statements(|| tool_definitions(&store, None, 40).unwrap());

        assert_eq!(one_list_query, 1);
        assert_eq!(many_list_queries, one_list_query);
        assert_eq!(one_definition_query, 1);
        assert_eq!(many_definition_queries, one_definition_query);
    }

    #[test]
    fn warm_session_definition_query_count_does_not_scale_with_registry_size() {
        let warm_query_count = |tool_count: usize| {
            let store = Store::open_in_memory().unwrap();
            let caps = formless_runtime::Capabilities::default();
            for index in 0..tool_count {
                store
                    .create_tool_version(
                        &format!("warm_query_count_{index:03}"),
                        "warm query count fixture",
                        r#"{"type":"object"}"#,
                        "{}",
                        "function run(){}",
                        &caps,
                        64,
                        "test",
                    )
                    .unwrap();
            }
            let session = store
                .create_session(Some("warm query count".into()))
                .unwrap()
                .id;
            // The cold call loads membership and writes one pin per shown Tool; preserve that behavior.
            tool_definitions(&store, Some(&session), 40).unwrap();
            let (_, statements) = store.count_forecast_statements(|| {
                tool_definitions(&store, Some(&session), 40).unwrap()
            });
            statements
        };

        assert_eq!(warm_query_count(1), warm_query_count(50));
    }

    #[test]
    fn invocation_rollups_track_lifecycle_and_distinct_sessions() {
        let store = Store::open_in_memory().unwrap();
        let first_session = store.create_session(Some("first".into())).unwrap().id;
        let second_session = store.create_session(Some("second".into())).unwrap().id;
        let (tool, version) = store
            .create_tool_version(
                "invocation_rollup_fixture",
                "invocation rollup fixture",
                r#"{"type":"object"}"#,
                "{}",
                "function run(){}",
                &formless_runtime::Capabilities::default(),
                64,
                "agent",
            )
            .unwrap();
        for (session, status, tag) in [
            (first_session.as_str(), "success", ""),
            (first_session.as_str(), "failure", "validation"),
            (second_session.as_str(), "denied", ""),
        ] {
            store
                .record_invocation(
                    &tool.id,
                    version,
                    Some(session),
                    None,
                    None,
                    status,
                    tag,
                    "{}",
                    "",
                    "",
                    1,
                    100,
                )
                .unwrap();
        }

        let summary = |store: &Store| {
            store
                .registry_tool_summaries(false)
                .unwrap()
                .into_iter()
                .find(|summary| summary.id == tool.id)
                .unwrap()
        };
        let recorded = summary(&store);
        assert_eq!(recorded.invocations, 3);
        assert_eq!(recorded.success, 1);
        assert_eq!(recorded.failure, 1);
        assert_eq!(recorded.validation_failures, 1);
        assert_eq!(recorded.denied, 1);
        assert_eq!(recorded.sessions, 2);

        let running_id = store
            .start_invocation(&tool.id, version, Some(&first_session), None, None, "{}")
            .unwrap();
        assert_eq!(summary(&store).invocations, 4);
        store
            .finish_invocation(&running_id, &tool.id, "success", "", "", "", 1, 100)
            .unwrap();
        assert_eq!(summary(&store).success, 2);
        store.set_invocation_tag(&running_id, "validation").unwrap();
        assert_eq!(summary(&store).validation_failures, 2);

        store
            .record_invocation(
                &tool.id,
                version,
                Some(&second_session),
                None,
                None,
                "failure",
                "",
                "{}",
                "",
                "",
                1,
                1,
            )
            .unwrap();
        let retained = summary(&store);
        assert_eq!(retained.invocations, 1);
        assert_eq!(retained.success, 0);
        assert_eq!(retained.failure, 1);
        assert_eq!(retained.validation_failures, 0);
        assert_eq!(retained.denied, 0);
        assert_eq!(retained.sessions, 1);
    }

    #[test]
    fn json_string_arguments_are_parsed_where_objects_are_expected() {
        let schema = json!({"type": "object", "properties": {
            "input": {"type": "object"},
            "tags": {"type": "array", "items": {"type": "string"}},
            "note": {"type": "string"},
            "nested": {"type": "object", "properties": {"inner": {"type": "object"}}}
        }});
        let mut v = json!({"input": "{\"path\": \"/etc/hosts\"}", "tags": "[\"a\"]",
            "note": "{\"stays\": 1}", "nested": {"inner": "{}"}});
        let changed = coerce_json_strings(&schema, &mut v);
        assert_eq!(v["input"]["path"], "/etc/hosts");
        assert_eq!(v["tags"][0], "a");
        assert!(v["note"].is_string(), "a string field stays a string");
        assert!(v["nested"]["inner"].is_object());
        assert_eq!(changed, ["input", "nested.inner", "tags"]);
        let mut whole = json!("{\"a\": 1}");
        coerce_json_strings(&json!({"type": "object"}), &mut whole);
        assert_eq!(whole["a"], 1);
    }

    #[test]
    fn a_json_string_in_place_of_an_object_gets_an_actionable_error() {
        let v =
            compile_schema(&json!({"type": "object", "properties": {"input": {"type": "object"}}}))
                .unwrap();
        let e = validate_against(&v, &json!({"input": "{not json"})).unwrap_err();
        assert!(!e.contains("string containing JSON"), "{e}");
        let e = validate_against(&v, &json!({"input": "{\"a\": 1}"})).unwrap_err();
        assert!(e.contains("pass the object or array itself"), "{e}");
    }

    /// MCP-shaped schemas: `$ref`, `anyOf` and map values are followed
    /// (#773).
    #[test]
    fn coercion_follows_refs_branches_and_maps() {
        let schema = serde_json::json!({
            "type": "object",
            "$defs": {"Filter": {"type": "object", "properties": {"tags": {"type": "array"}}}},
            "properties": {
                "filter": {"$ref": "#/$defs/Filter"},
                "target": {"anyOf": [{"type": "null"}, {"type": "object", "properties": {"id": {"type": "string"}}}]},
                "labels": {"type": "object", "additionalProperties": {"type": "array"}},
                "both": {"allOf": [{"type": "object"}]}
            }
        });
        let mut v = serde_json::json!({
            "filter": "{\"tags\": \"[1, 2]\"}",
            "target": "{\"id\": \"x\"}",
            "labels": {"a": "[\"p\"]"},
            "both": "{\"k\": 1}"
        });
        let changed = coerce_json_strings(&schema, &mut v);
        assert_eq!(v["filter"]["tags"], serde_json::json!([1, 2]));
        assert_eq!(v["target"]["id"], "x");
        assert_eq!(v["labels"]["a"], serde_json::json!(["p"]));
        assert_eq!(v["both"]["k"], 1);
        assert!(changed.contains(&"filter.tags".to_string()), "{changed:?}");
        // A string that isn't JSON stays as it is, for validation to report.
        let mut bad = serde_json::json!({"filter": "not json"});
        assert!(coerce_json_strings(&schema, &mut bad).is_empty());
        assert_eq!(bad["filter"], "not json");
        // Built-in schemas come from the cache.
        assert!(builtin_schema("find_tools").is_some());
        assert!(builtin_schema("nope").is_none());
    }
}
