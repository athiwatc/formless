use super::*;
use regex::Regex;
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ObservedTarget {
    pub(crate) kind: String,
    pub(crate) value: String,
}

struct NormalizedFailure {
    id: String,
    error_class: String,
    target_kind: String,
    target: String,
    message_template: String,
    environmental: bool,
}

fn url_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r#"(?i)\bhttps?://[^\s"'<>]+"#).unwrap())
}

fn normalize_host_token(token: &str) -> Option<String> {
    let token = token
        .trim()
        .trim_end_matches(|character| matches!(character, ',' | ';' | ')' | '>' | '.'));
    if let Some(bracketed) = token.strip_prefix('[') {
        let end = bracketed.find(']')?;
        let host = &bracketed[..end];
        return (!host.is_empty()).then(|| host.to_ascii_lowercase());
    }
    let host_port = token;
    let host = host_port
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
        .map_or(host_port, |(host, _)| host)
        .trim_end_matches('.');
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn host_from_url(value: &str) -> Option<String> {
    let (_, authority) = value.split_once("://")?;
    let authority = authority.split(['/', '?', '#']).next()?;
    normalize_host_token(authority.rsplit('@').next()?)
}

fn host_in(text: &str) -> Option<String> {
    if let Some(host) = url_regex()
        .find_iter(text)
        .find_map(|url| host_from_url(url.as_str()))
    {
        return Some(host);
    }
    static IPV6: OnceLock<Regex> = OnceLock::new();
    if let Some(host) = IPV6
        .get_or_init(|| Regex::new(r"\[[0-9a-f:.%]+\](?::[0-9]{1,5})?").unwrap())
        .find(text)
        .and_then(|host| normalize_host_token(host.as_str()))
    {
        return Some(host);
    }
    static IPV4: OnceLock<Regex> = OnceLock::new();
    if let Some(host) = IPV4
        .get_or_init(|| Regex::new(r"\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}(?::[0-9]{1,5})?\b").unwrap())
        .find(text)
        .and_then(|host| normalize_host_token(host.as_str()))
    {
        return Some(host);
    }
    static DOMAIN: OnceLock<Regex> = OnceLock::new();
    if let Some(host) = DOMAIN
        .get_or_init(|| {
            Regex::new(r"(?i)\b(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\b").unwrap()
        })
        .find_iter(text)
        .find(|host| !text[..host.start()].ends_with('@'))
        .and_then(|host| normalize_host_token(host.as_str()))
    {
        return Some(host);
    }
    static LOCAL_HOST: OnceLock<Regex> = OnceLock::new();
    LOCAL_HOST
        .get_or_init(|| {
            Regex::new(r"(?i)\b(?:host|hostname|server|endpoint|origin|connect(?:ion|ing)?(?:\s+to)?|resolve(?:d)?)\s*(?:=|:|to)?\s*(localhost)(?::[0-9]{1,5})?\b").unwrap()
        })
        .captures(text)
        .and_then(|captures| captures.get(1))
        .and_then(|host| normalize_host_token(host.as_str()))
}

fn path_identity(path: &str) -> String {
    let path = path.trim().trim_matches(['"', '\'']).replace('\\', "/");
    let path = path.trim_end_matches('/');
    let lower_drive =
        path.as_bytes().get(1) == Some(&b':') && path.as_bytes()[0].is_ascii_alphabetic();
    let path = if lower_drive {
        format!(
            "{}{}",
            (path.as_bytes()[0] as char).to_ascii_lowercase(),
            &path[1..]
        )
    } else {
        path.to_string()
    };
    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." if components.last().is_some_and(|last| *last != "..") => {
                components.pop();
            }
            ".." => components.push(component),
            _ => components.push(component),
        }
    }
    let normalized = if path.starts_with('/') {
        format!("/{}", components.join("/"))
    } else {
        components.join("/")
    };
    let mut digest = Sha256::new();
    digest.update(b"formless-failure-path-v1\0");
    digest.update(normalized.as_bytes());
    format!(
        "path:{}",
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    )
}

fn rename_parts(error: &str) -> Option<(&str, &str, &str, &str)> {
    let line = error.lines().next()?.trim_start();
    let (prefix, line) = line
        .strip_prefix("Error: ")
        .map_or(("", line), |line| ("Error: ", line));
    let rename = line.strip_prefix("rename ")?;
    let (source, destination_and_error) = rename.split_once(" -> ")?;
    let (destination, diagnostic) = destination_and_error.split_once(": ")?;
    let (source, destination) = (source.trim(), destination.trim());
    (!source.is_empty() && !destination.is_empty()).then_some((
        prefix,
        source,
        destination,
        diagnostic,
    ))
}

fn path_in(error: &str) -> Option<String> {
    if let Some((_, source, _, _)) = rename_parts(error) {
        return Some(source.to_string());
    }
    static PATH: OnceLock<Regex> = OnceLock::new();
    let without_urls = url_regex().replace_all(error, " ");
    let path = PATH
        .get_or_init(|| Regex::new(r#"(?i)(?:[a-z]:\\|/)[^\r\n"'<>]+"#).unwrap())
        .find(&without_urls)
        .map(|path| path.as_str())?;
    let lower = path.to_ascii_lowercase();
    let end = [
        " request id=",
        " trace id=",
        " invocation id=",
        " (os error",
        ": no such file",
        ": file not found",
        ": permission denied",
    ]
    .iter()
    .filter_map(|marker| lower.find(marker))
    .min()
    .unwrap_or(path.len());
    let path = path[..end]
        .trim_end_matches(|character| matches!(character, ',' | ';' | ':' | ')' | ']'))
        .trim();
    (!path.is_empty()).then(|| path.to_string())
}

fn binary_identity(binary: &str) -> Option<String> {
    let binary = binary.trim().trim_matches(['"', '\'', '`']);
    if binary.is_empty() {
        return None;
    }
    let path_like = binary.starts_with('/')
        || binary
            .as_bytes()
            .get(1)
            .is_some_and(|colon| *colon == b':' && binary.as_bytes()[0].is_ascii_alphabetic());
    Some(if path_like {
        path_identity(binary)
    } else {
        binary.to_ascii_lowercase()
    })
}

pub(crate) fn normalize_observed_target(kind: &str, target: &str) -> Option<ObservedTarget> {
    let value = match kind {
        "host" => host_in(target).or_else(|| normalize_host_token(target))?,
        "path" => path_identity(target),
        "binary" => binary_identity(target)?,
        _ => return None,
    };
    Some(ObservedTarget {
        kind: kind.to_string(),
        value,
    })
}

fn normalized_template(error: &str) -> String {
    static PATH: OnceLock<Regex> = OnceLock::new();
    static CREDENTIALS: OnceLock<Regex> = OnceLock::new();
    static UUID: OnceLock<Regex> = OnceLock::new();
    static LABELLED_ID: OnceLock<Regex> = OnceLock::new();
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    let mut text = if let Some((prefix, _, _, diagnostic)) = rename_parts(error) {
        let rest = error
            .split_once('\n')
            .map_or(String::new(), |(_, rest)| format!("\n{rest}"));
        format!("{prefix}rename <user-path> -> <user-path>: {diagnostic}{rest}")
    } else {
        error.to_string()
    };
    if let Some(path) = path_in(error) {
        text = text.replace(&path, "<user-path>");
    }
    text = url_regex().replace_all(&text, "<url>").into_owned();
    text = CREDENTIALS
        .get_or_init(|| Regex::new(r"(?i)\b[a-z0-9._~+-]+:[^@\s/]+@").unwrap())
        .replace_all(&text, "<credentials>@")
        .into_owned();
    text = PATH
        .get_or_init(|| {
            Regex::new(r#"(?i)(?:[a-z]:\\[^\s\"'<>]+|/(?:[^\s/\"'<>]+/)*[^\s/\"'<>]+)"#).unwrap()
        })
        .replace_all(&text, "<user-path>")
        .into_owned();
    text = UUID
        .get_or_init(|| {
            Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
                .unwrap()
        })
        .replace_all(&text, "<id>")
        .into_owned();
    text = LABELLED_ID
        .get_or_init(|| {
            Regex::new(r"(?i)\b(id|request|trace|run|invocation)[=:\s-]+[a-z0-9_-]{5,}\b").unwrap()
        })
        .replace_all(&text, "$1=<id>")
        .into_owned();
    text = NUMBER
        .get_or_init(|| Regex::new(r"\b\d+\b").unwrap())
        .replace_all(&text, "<n>")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.len() > 512 {
        let mut end = 512;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn binary_in(error: &str) -> Option<String> {
    static BINARY: OnceLock<Regex> = OnceLock::new();
    if let Some(binary) = BINARY
        .get_or_init(|| {
            Regex::new(r#"(?i)(?:spawn|exec(?:ute|uting)?|binary|command)\s+['"`]?([^\s'"`]+)['"`]?[^\n]{0,120}(?:not found|enoent|no such file)"#).unwrap()
        })
        .captures(error)
        .and_then(|captures| captures.get(1))
    {
        return Some(binary.as_str().to_string());
    }
    static MISSING_EXECUTABLE: OnceLock<Regex> = OnceLock::new();
    let suffix = MISSING_EXECUTABLE.get_or_init(|| {
        Regex::new(r"(?i)executable not found in the effective child PATH or not executable")
            .unwrap()
    });
    let end = suffix.find(error)?.start();
    let prefix = error[..end].trim().trim_end_matches(':').trim();
    let binary = prefix
        .rsplit_once(": ")
        .map(|(_, binary)| binary)
        .unwrap_or(prefix);
    (!binary.is_empty()).then(|| binary.to_string())
}

fn normalize_failure(error: &str) -> Option<NormalizedFailure> {
    let error = crate::secrets::redact(error).0;
    if error.trim().is_empty() {
        return None;
    }
    static HTTP: OnceLock<Regex> = OnceLock::new();
    let lower = error.to_ascii_lowercase();
    let host = host_in(&error);
    let binary = binary_in(&error);
    let (error_class, target_kind, target, environmental) = if lower.starts_with("typeerror") {
        ("type_error".into(), "tool".into(), "Tool".into(), false)
    } else if lower.contains("schema mismatch")
        || lower.contains("does not match schema")
        || lower.contains("schema validation")
    {
        ("schema_mismatch".into(), "tool".into(), "Tool".into(), false)
    } else if let Some(status) = HTTP
        .get_or_init(|| {
            Regex::new(
                r"(?i)\b(?:http(?:/[0-9.]+)?(?:\s+error)?(?:\s+status)?|status(?:\s+code)?|response(?:\s+status)?)[\s:=#-]*(401|403|5[0-9]{2})\b|\b(401|403|5[0-9]{2})\s+(?:unauthorized|forbidden|internal server error|bad gateway|service unavailable|gateway timeout)\b",
            )
            .unwrap()
        })
        .captures(&error)
        .and_then(|captures| captures.get(1).or_else(|| captures.get(2)))
    {
        let environmental = host.is_some();
        (
            format!("http_{}", status.as_str()),
            "host".to_string(),
            host.unwrap_or_else(|| "<unknown host>".into()),
            environmental,
        )
    } else if [
        "enotfound",
        "econnrefused",
        "econnreset",
        "etimedout",
        "fetch timed out",
        "fetch connection failed",
        "operation timed out",
        "dns resolution for",
        "unreachable",
        "could not resolve",
        "failed to connect",
        "connection timed out",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
    {
        let environmental = host.is_some();
        (
            "network_unreachable".into(),
            "host".into(),
            host.unwrap_or_else(|| "<unknown host>".into()),
            environmental,
        )
    } else if let Some(binary) = binary {
        (
            "binary_not_found".into(),
            "binary".into(),
            binary_identity(&binary).unwrap_or_else(|| "<unknown binary>".into()),
            true,
        )
    } else if ["enoent", "no such file or directory", "path not found"]
        .iter()
        .any(|phrase| lower.contains(phrase))
    {
        let target = path_in(&error).map(|path| path_identity(&path));
        (
            "path_missing".into(),
            "path".into(),
            target.clone().unwrap_or_else(|| "<unknown path>".into()),
            target.is_some(),
        )
    } else {
        ("other".into(), "tool".into(), "Tool".into(), false)
    };
    let message_template = normalized_template(&error);
    let signature = format!("{error_class}\0{target_kind}\0{target}\0{message_template}");
    let digest = Sha256::digest(signature.as_bytes());
    let id = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(NormalizedFailure {
        id,
        error_class,
        target_kind,
        target,
        message_template,
        environmental,
    })
}

pub(super) fn normalized_failure_target(error: &str) -> Option<ObservedTarget> {
    let failure = normalize_failure(error)?;
    matches!(failure.target_kind.as_str(), "host" | "path" | "binary").then(|| ObservedTarget {
        kind: failure.target_kind,
        value: failure.target,
    })
}

fn timestamp_duration_ms(start: &str, end: &str) -> Option<i64> {
    let start = chrono::DateTime::parse_from_rfc3339(start).ok()?;
    let end = chrono::DateTime::parse_from_rfc3339(end).ok()?;
    Some((end - start).num_milliseconds().max(0))
}

pub(super) fn record_signature_event(
    tx: &Connection,
    invocation_id: &str,
    tool_id: &str,
    tool_name: &str,
    session_id: Option<&str>,
    status: &str,
    error: &str,
) -> Result<()> {
    let occurred_at = now();
    if status != "failure" {
        return Ok(());
    }
    let Some(failure) = normalize_failure(error) else {
        return Ok(());
    };
    tx.execute(
        "INSERT INTO failure_signatures(id,error_class,target_kind,target,message_template,environmental,example,first_seen,last_seen)
         VALUES(?1,?2,?3,?4,?5,?6,?5,?7,?7)
         ON CONFLICT(id) DO UPDATE SET last_seen=excluded.last_seen",
        params![
            failure.id,
            failure.error_class,
            failure.target_kind,
            failure.target,
            failure.message_template,
            failure.environmental,
            occurred_at,
        ],
    )?;
    tx.execute(
        "INSERT INTO failure_signature_targets(signature_id,tool_id,tool_name,first_seen,last_failed_at,cleared_at)
         VALUES(?1,?2,?3,?4,?4,NULL)
         ON CONFLICT(signature_id,tool_id) DO UPDATE SET
           tool_name=excluded.tool_name,last_failed_at=excluded.last_failed_at,cleared_at=NULL",
        params![failure.id, tool_id, tool_name, occurred_at],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO failure_signature_events(signature_id,invocation_id,tool_id,tool_name,session_id,outcome,created_at)
         VALUES(?1,?2,?3,?4,?5,'failure',?6)",
        params![failure.id, invocation_id, tool_id, tool_name, session_id, occurred_at],
    )?;
    Ok(())
}

pub(super) fn record_signature_recoveries(
    tx: &Connection,
    invocation_id: &str,
    tool_id: &str,
    tool_name: &str,
    session_id: Option<&str>,
    observed_targets: &[ObservedTarget],
    failed_target: Option<&ObservedTarget>,
    recover_code_shaped: bool,
) -> Result<()> {
    let occurred_at = now();
    let targets: std::collections::BTreeSet<_> = observed_targets
        .iter()
        .map(|target| (target.kind.as_str(), target.value.as_str()))
        .collect();
    for (kind, value) in targets {
        if failed_target.is_some_and(|failed| failed.kind == kind && failed.value == value) {
            continue;
        }
        let signatures = {
            let mut statement = tx.prepare(
                "SELECT s.id FROM failure_signature_targets t
                 JOIN failure_signatures s ON s.id=t.signature_id
                 WHERE t.tool_id=?1 AND s.environmental=1
                   AND s.target_kind=?2 AND s.target=?3",
            )?;
            let rows = statement
                .query_map(params![tool_id, kind, value], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        for signature_id in signatures {
            record_signature_recovery(
                tx,
                &signature_id,
                invocation_id,
                tool_id,
                tool_name,
                session_id,
                &occurred_at,
            )?;
        }
    }
    if !recover_code_shaped {
        return Ok(());
    }
    let code_signatures = {
        let mut statement = tx.prepare(
            "SELECT s.id FROM failure_signature_targets t
             JOIN failure_signatures s ON s.id=t.signature_id
             WHERE t.tool_id=?1
               AND s.environmental=0 AND s.target_kind='tool'",
        )?;
        let rows = statement
            .query_map(params![tool_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for signature_id in code_signatures {
        record_signature_recovery(
            tx,
            &signature_id,
            invocation_id,
            tool_id,
            tool_name,
            session_id,
            &occurred_at,
        )?;
    }
    Ok(())
}

fn record_signature_recovery(
    tx: &Connection,
    signature_id: &str,
    invocation_id: &str,
    tool_id: &str,
    tool_name: &str,
    session_id: Option<&str>,
    occurred_at: &str,
) -> Result<()> {
    let changed = tx.execute(
        "UPDATE failure_signature_targets SET cleared_at=COALESCE(cleared_at,?3)
         WHERE signature_id=?1 AND tool_id=?2",
        params![signature_id, tool_id, occurred_at],
    )?;
    if changed > 0 {
        tx.execute(
            "INSERT OR IGNORE INTO failure_signature_events(signature_id,invocation_id,tool_id,tool_name,session_id,outcome,created_at)
             VALUES(?1,?2,?3,?4,?5,'recovery',?6)",
            params![signature_id, invocation_id, tool_id, tool_name, session_id, occurred_at],
        )?;
    }
    Ok(())
}

impl Store {
    pub fn list_failure_signatures(&self) -> Result<Vec<ToolFailureSignatureInfo>> {
        let signatures = {
            let mut statement = self.conn.prepare(
                "SELECT id,error_class,target,message_template,environmental,first_seen,last_seen,example
                 FROM failure_signatures ORDER BY last_seen DESC,id",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, bool>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, String>(7)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        signatures
            .into_iter()
            .map(
                |(id, error_class, target, message_template, environmental, first_seen, last_seen, example)| {
                    let affected_tools = {
                        let mut statement = self.conn.prepare(
                            "SELECT t.tool_id,t.tool_name,
                                    (SELECT COUNT(*) FROM failure_signature_events e
                                     WHERE e.signature_id=t.signature_id AND e.tool_id=t.tool_id AND e.outcome='failure'),
                                    t.first_seen,t.last_failed_at,t.cleared_at
                             FROM failure_signature_targets t WHERE t.signature_id=?1
                             ORDER BY t.first_seen,t.tool_id",
                        )?;
                        let rows = statement
                            .query_map(params![id], |row| {
                                let first: String = row.get(3)?;
                                let last: String = row.get(4)?;
                                let cleared_at: Option<String> = row.get(5)?;
                                let status = if cleared_at.is_some() { "cleared" } else { "active" };
                                let duration_ms = cleared_at
                                    .as_deref()
                                    .and_then(|cleared| timestamp_duration_ms(&first, cleared));
                                Ok(ToolFailureImpact {
                                    tool_id: row.get(0)?,
                                    tool_name: row.get(1)?,
                                    failures: row.get(2)?,
                                    first_seen: first,
                                    last_seen: last,
                                    status: status.into(),
                                    cleared_at,
                                    duration_ms,
                                })
                            })?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        rows
                    };
                    let affected_sessions = {
                        let mut statement = self.conn.prepare(
                            "SELECT DISTINCT session_id FROM failure_signature_events
                             WHERE signature_id=?1 AND outcome='failure' AND session_id IS NOT NULL
                             ORDER BY session_id",
                        )?;
                        let rows = statement
                            .query_map(params![id], |row| row.get::<_, String>(0))?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        rows
                    };
                    let status = if affected_tools.iter().any(|tool| tool.status == "active") {
                        "active"
                    } else {
                        "cleared"
                    };
                    let duration_ms = if status == "cleared" {
                        let cleared_at: Option<String> = self.conn.query_row(
                            "SELECT MAX(cleared_at) FROM failure_signature_targets WHERE signature_id=?1",
                            params![id],
                            |row| row.get(0),
                        )?;
                        cleared_at
                            .as_deref()
                            .and_then(|cleared| timestamp_duration_ms(&first_seen, cleared))
                    } else {
                        None
                    };
                    let failures: i64 = self.conn.query_row(
                        "SELECT COUNT(*) FROM failure_signature_events WHERE signature_id=?1 AND outcome='failure'",
                        params![id],
                        |row| row.get(0),
                    )?;
                    Ok(ToolFailureSignatureInfo {
                        id,
                        error_class,
                        target,
                        message_template,
                        environmental,
                        first_seen,
                        last_seen,
                        failures,
                        affected_tools,
                        affected_sessions,
                        example,
                        status: status.into(),
                        duration_ms,
                    })
                },
            )
            .collect()
    }

    pub fn failure_signature_invocations(
        &self,
        signature_id: &str,
        cursor: Option<i64>,
    ) -> Result<formless_protocol::FailureSignatureInvocationPage> {
        let example: Option<String> = self
            .conn
            .query_row(
                "SELECT example FROM failure_signatures WHERE id=?1",
                params![signature_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(example) = example else {
            return Ok(formless_protocol::FailureSignatureInvocationPage {
                invocations: Vec::new(),
                next_cursor: None,
            });
        };
        let limit = formless_protocol::FAILURE_SIGNATURE_INVOCATION_PAGE_SIZE as i64 + 1;
        let mut statement = self.conn.prepare(
            "SELECT id,invocation_id,tool_id,tool_name,session_id,outcome,created_at
             FROM failure_signature_events WHERE signature_id=?1 AND id>?2
             ORDER BY id LIMIT ?3",
        )?;
        let rows = statement
            .query_map(params![signature_id, cursor.unwrap_or(0), limit], |row| {
                let outcome: String = row.get(5)?;
                Ok((
                    row.get::<_, i64>(0)?,
                    FailureSignatureInvocationInfo {
                        invocation_id: row.get(1)?,
                        tool_id: row.get(2)?,
                        tool_name: row.get(3)?,
                        session_id: row.get(4)?,
                        error: if outcome == "failure" {
                            example.clone()
                        } else {
                            "Recovered after a matching successful Invocation.".into()
                        },
                        outcome,
                        created_at: row.get(6)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let has_more = rows.len() > formless_protocol::FAILURE_SIGNATURE_INVOCATION_PAGE_SIZE;
        let next_cursor =
            has_more.then(|| rows[formless_protocol::FAILURE_SIGNATURE_INVOCATION_PAGE_SIZE - 1].0);
        let invocations = rows
            .into_iter()
            .take(formless_protocol::FAILURE_SIGNATURE_INVOCATION_PAGE_SIZE)
            .map(|(_, event)| event)
            .collect();
        Ok(formless_protocol::FailureSignatureInvocationPage {
            invocations,
            next_cursor,
        })
    }

    pub fn failure_holds_for_tool(
        &self,
        tool_id: &str,
        cooldown_secs: u64,
    ) -> Result<Vec<ToolFailureHoldInfo>> {
        let cooldown_secs = cooldown_secs.min(i64::MAX as u64) as i64;
        let cutoff = (chrono::Utc::now() - chrono::Duration::seconds(cooldown_secs)).to_rfc3339();
        let mut statement = self.conn.prepare(
            "SELECT s.id,s.error_class,s.target,s.example
             FROM failure_signature_targets t JOIN failure_signatures s ON s.id=t.signature_id
             WHERE t.tool_id=?1 AND t.cleared_at IS NULL AND s.environmental=1
               AND t.last_failed_at>=?2
             ORDER BY t.last_failed_at DESC,s.id",
        )?;
        let rows = statement
            .query_map(params![tool_id, cutoff], |row| {
                Ok(ToolFailureHoldInfo {
                    signature_id: row.get(0)?,
                    error_class: row.get(1)?,
                    target: row.get(2)?,
                    example: row.get(3)?,
                    release_condition:
                        "matching success through this Tool and target or cooldown expiry".into(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_tool(store: &Store, id: &str, name: &str, capabilities: &[&str]) {
        store
            .conn
            .execute(
                "INSERT INTO tools(id,name,name_lower,created_at,updated_at) VALUES(?1,?2,?3,?4,?4)",
                params![id, name, name.to_ascii_lowercase(), now()],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO tool_versions(id,tool_id,version,input_schema,output_schema,code,capabilities,created_at)
                 VALUES(?1,?2,1,'{}','{}','function run() {}',?3,?4)",
                params![
                    format!("{id}-v1"),
                    id,
                    serde_json::to_string(&capabilities).unwrap(),
                    now()
                ],
            )
            .unwrap();
    }

    fn record(store: &Store, tool: &str, session: &str, status: &str, input: &str, error: &str) {
        store
            .record_invocation(
                tool,
                1,
                Some(session),
                None,
                None,
                status,
                "",
                input,
                "",
                error,
                1,
                100,
            )
            .unwrap();
    }

    fn record_success(store: &Store, tool: &str, session: &str, targets: &[ObservedTarget]) {
        record_success_with_input(store, tool, session, "{}", targets);
    }

    fn record_success_with_input(
        store: &Store,
        tool: &str,
        session: &str,
        input: &str,
        targets: &[ObservedTarget],
    ) {
        let invocation_id = store
            .start_invocation(tool, 1, Some(session), None, None, input)
            .unwrap();
        store
            .finish_invocation_with_observed_targets(
                &invocation_id,
                tool,
                "success",
                "",
                "{}",
                "",
                1,
                100,
                targets,
            )
            .unwrap();
    }

    fn observed(kind: &str, target: &str) -> ObservedTarget {
        normalize_observed_target(kind, target).unwrap()
    }

    #[test]
    fn deleting_one_recovery_session_preserves_duration_from_earliest_surviving_recovery() {
        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "reader", &["api.example.test"]);
        let failure_session = store.create_session(None).unwrap().id;
        let prior_recovery_session = store.create_session(None).unwrap().id;
        let last_failure_session = store.create_session(None).unwrap().id;
        let deleted_recovery_session = store.create_session(None).unwrap().id;
        let next_recovery_session = store.create_session(None).unwrap().id;
        let latest_recovery_session = store.create_session(None).unwrap().id;
        let base = chrono::Utc::now();
        let failure_at = (base.clone() - chrono::Duration::seconds(60)).to_rfc3339();
        let prior_recovery_at = (base.clone() - chrono::Duration::seconds(50)).to_rfc3339();
        let last_failure_at = (base.clone() - chrono::Duration::seconds(40)).to_rfc3339();
        let deleted_recovery_at = (base.clone() - chrono::Duration::seconds(30)).to_rfc3339();
        let next_recovery_at = (base.clone() - chrono::Duration::seconds(20)).to_rfc3339();
        let latest_recovery_at = (base - chrono::Duration::seconds(10)).to_rfc3339();
        record(
            &store,
            "tool-a",
            &failure_session,
            "failure",
            "{}",
            "HTTP 503 for https://api.example.test/items",
        );
        let signature_id = store.list_failure_signatures().unwrap().pop().unwrap().id;
        store
            .conn
            .execute(
                "UPDATE failure_signature_events SET created_at=?1
                 WHERE signature_id=?2 AND session_id=?3 AND outcome='failure'",
                params![failure_at, signature_id, failure_session],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE failure_signature_targets SET first_seen=?1,last_failed_at=?1
                 WHERE signature_id=?2 AND tool_id='tool-a'",
                params![failure_at, signature_id],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE failure_signatures SET first_seen=?1,last_seen=?1 WHERE id=?2",
                params![failure_at, signature_id],
            )
            .unwrap();
        let target = observed("host", "api.example.test");
        record_success(&store, "tool-a", &prior_recovery_session, &[target.clone()]);
        let set_recovery_time = |session_id: &str, created_at: &str| {
            store
                .conn
                .execute(
                    "UPDATE failure_signature_events SET created_at=?1
                     WHERE signature_id=?2 AND session_id=?3 AND outcome='recovery'",
                    params![created_at, signature_id, session_id],
                )
                .unwrap();
        };
        set_recovery_time(&prior_recovery_session, &prior_recovery_at);
        store
            .conn
            .execute(
                "UPDATE failure_signature_targets SET cleared_at=?1
                 WHERE signature_id=?2 AND tool_id='tool-a'",
                params![prior_recovery_at, signature_id],
            )
            .unwrap();
        record(
            &store,
            "tool-a",
            &last_failure_session,
            "failure",
            "{}",
            "HTTP 503 for https://api.example.test/items",
        );
        store
            .conn
            .execute(
                "UPDATE failure_signature_events SET created_at=?1
                 WHERE signature_id=?2 AND session_id=?3 AND outcome='failure'",
                params![last_failure_at, signature_id, last_failure_session],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE failure_signature_targets SET last_failed_at=?1
                 WHERE signature_id=?2 AND tool_id='tool-a'",
                params![last_failure_at, signature_id],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE failure_signatures SET last_seen=?1 WHERE id=?2",
                params![last_failure_at, signature_id],
            )
            .unwrap();
        record_success(
            &store,
            "tool-a",
            &deleted_recovery_session,
            &[target.clone()],
        );
        set_recovery_time(&deleted_recovery_session, &deleted_recovery_at);
        store
            .conn
            .execute(
                "UPDATE failure_signature_targets SET cleared_at=?1
                 WHERE signature_id=?2 AND tool_id='tool-a'",
                params![deleted_recovery_at, signature_id],
            )
            .unwrap();
        record_success(&store, "tool-a", &next_recovery_session, &[target.clone()]);
        set_recovery_time(&next_recovery_session, &next_recovery_at);
        record_success(&store, "tool-a", &latest_recovery_session, &[target]);
        set_recovery_time(&latest_recovery_session, &latest_recovery_at);

        let before_delete = store.list_failure_signatures().unwrap().pop().unwrap();
        assert_eq!(
            before_delete.affected_tools[0].cleared_at.as_deref(),
            Some(deleted_recovery_at.as_str())
        );
        assert_eq!(before_delete.duration_ms, Some(30_000));

        store.delete_session(&deleted_recovery_session).unwrap();

        let signature = store.list_failure_signatures().unwrap().pop().unwrap();
        assert_eq!(signature.status, "cleared");
        assert_eq!(signature.duration_ms, Some(40_000));
        assert_eq!(
            signature.affected_tools[0].cleared_at.as_deref(),
            Some(next_recovery_at.as_str())
        );
        let history = store
            .failure_signature_invocations(&signature.id, None)
            .unwrap();
        assert!(history.invocations.iter().any(|event| {
            event.session_id.as_deref() == Some(next_recovery_session.as_str())
                && event.outcome == "recovery"
        }));
        assert!(history.invocations.iter().any(|event| {
            event.session_id.as_deref() == Some(latest_recovery_session.as_str())
                && event.outcome == "recovery"
        }));
        assert!(history.invocations.iter().any(|event| {
            event.session_id.as_deref() == Some(prior_recovery_session.as_str())
                && event.outcome == "recovery"
        }));
        assert!(!history.invocations.iter().any(|event| {
            event.session_id.as_deref() == Some(deleted_recovery_session.as_str())
        }));
    }

    #[test]
    fn two_tools_share_a_host_403_signature_but_type_error_is_distinct() {
        let left =
            normalize_failure("TypeError at /opt/synthetic/one/tool.js request id=123").unwrap();
        let right =
            normalize_failure("TypeError at /srv/synthetic/two/tool.js request id=987").unwrap();
        assert_eq!(left.id, right.id);
        assert!(!left.message_template.contains("/opt/synthetic"));

        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "one", &["net:api.example.test"]);
        add_tool(&store, "tool-b", "two", &["net:api.example.test"]);
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "HTTP 403 for https://api.example.test/v1/items/123 request id=98765",
        );
        record(
            &store,
            "tool-b",
            "session-b",
            "failure",
            "{}",
            "HTTP 403 for https://api.example.test/v2/items/456 request id=12345",
        );
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "TypeError: expected object status 503 id=99887 at /Users/synthetic/private/tool.js",
        );

        let signatures = store.list_failure_signatures().unwrap();
        assert_eq!(signatures.len(), 2);
        let host = signatures
            .iter()
            .find(|signature| signature.error_class == "http_403")
            .unwrap();
        assert_eq!(host.failures, 2);
        assert_eq!(host.affected_tools.len(), 2);
        assert_eq!(host.affected_sessions.len(), 2);
        assert!(host.example.contains("<url>"));
        assert!(!host.example.contains("123"));
        assert!(!host.example.contains("api.example.test/v1"));
        let code = signatures
            .iter()
            .find(|signature| signature.error_class == "type_error")
            .unwrap();
        assert_eq!(code.status, "active");
        assert!(!code.environmental);
        assert!(!code.example.contains("/Users/synthetic"));
    }

    #[test]
    fn runtime_fetch_timeout_and_dns_diagnostics_hold_their_host() {
        let errors = [
            "fetch timed out: DNS resolution for api.example.test exceeded the connection/total deadline (configured tools.fetch_connect_timeout_secs=1s)",
            "fetch connection failed: error sending request for url (https://api.example.test/items): connection failed",
            "fetch failed: operation timed out for https://api.example.test/items (reading response body)",
        ];
        for error in errors {
            let normalized = normalize_failure(error).unwrap();
            assert_eq!(normalized.error_class, "network_unreachable");
            assert_eq!(normalized.target, "api.example.test", "{error}");
            assert!(normalized.environmental, "{error}");
        }

        let unknown_host = normalize_failure("fetch timed out: operation timed out").unwrap();
        assert_eq!(unknown_host.target, "<unknown host>");
        assert!(!unknown_host.environmental);
    }

    #[test]
    fn failure_invocation_history_is_bounded_and_continuable() {
        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "one", &["https://api.example.test"]);
        for _ in 0..=formless_protocol::FAILURE_SIGNATURE_INVOCATION_PAGE_SIZE {
            record(
                &store,
                "tool-a",
                "session-a",
                "failure",
                "{}",
                "HTTP 503 from https://api.example.test",
            );
        }
        let signature = store.list_failure_signatures().unwrap().remove(0);
        let first = store
            .failure_signature_invocations(&signature.id, None)
            .unwrap();
        assert_eq!(
            first.invocations.len(),
            formless_protocol::FAILURE_SIGNATURE_INVOCATION_PAGE_SIZE
        );
        assert!(first.next_cursor.is_some());
        let cursor = first.next_cursor.unwrap();
        store
            .conn
            .execute(
                "DELETE FROM failure_signature_events WHERE signature_id=?1 AND id<=?2",
                params![signature.id, cursor],
            )
            .unwrap();
        let second = store
            .failure_signature_invocations(&signature.id, Some(cursor))
            .unwrap();
        assert_eq!(second.invocations.len(), 1);
        assert_eq!(second.next_cursor, None);
        assert_ne!(
            first.invocations.last().unwrap().invocation_id,
            second.invocations[0].invocation_id
        );
    }

    #[test]
    fn failure_invocation_history_cursor_uses_indexed_event_id_seek() {
        let store = Store::open_in_memory().unwrap();
        let mut statement = store
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id,invocation_id,tool_id,tool_name,session_id,outcome,created_at
                 FROM failure_signature_events
                 WHERE signature_id=?1 AND id>?2
                 ORDER BY id LIMIT ?3",
            )
            .unwrap();
        let plan = statement
            .query_map(params!["synthetic-signature", 100i64, 101i64], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| {
                step.contains("SEARCH") && step.contains("idx_failure_events_cursor")
            }),
            "{plan:#?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:#?}"
        );
    }

    #[test]
    fn enriched_process_run_executable_errors_keep_the_binary_target() {
        let normalized = normalize_failure(
            "process.run: synthetic-runner: synthetic-runner: executable not found in the effective child PATH or not executable\nruntime context appended",
        )
        .unwrap();
        assert_eq!(normalized.error_class, "binary_not_found");
        assert_eq!(normalized.target, "synthetic-runner");
        assert!(normalized.environmental);
    }

    #[test]
    fn missing_paths_with_spaces_keep_exact_privacy_safe_recovery_identity() {
        let path = "/home/synthetic/Private Project/missing file.txt";
        let normalized =
            normalize_failure(&format!("ENOENT: open {path} request id=12345")).unwrap();
        assert_eq!(normalized.target, path_identity(path));
        assert!(!normalized.message_template.contains(path));
        let sibling = normalize_failure(
            "ENOENT: open /home/synthetic/Other Project/missing file.txt request id=98765",
        )
        .unwrap();
        assert_ne!(normalized.id, sibling.id);

        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-spaced-path", "reader", &[]);
        record(
            &store,
            "tool-spaced-path",
            "session-spaced-path",
            "failure",
            "{}",
            &format!("ENOENT: open {path} request id=12345"),
        );
        record_success(
            &store,
            "tool-spaced-path",
            "session-spaced-path",
            &[observed(
                "path",
                "/home/synthetic/Other Project/missing file.txt",
            )],
        );
        assert_eq!(store.list_failure_signatures().unwrap()[0].status, "active");
        record_success(
            &store,
            "tool-spaced-path",
            "session-spaced-path",
            &[observed("path", path)],
        );
        assert_eq!(
            store.list_failure_signatures().unwrap()[0].status,
            "cleared"
        );
    }

    #[test]
    fn host_and_path_normalization_scrub_credentials_and_preserve_opaque_identity() {
        let ipv6 = normalize_failure(
            "HTTP 403 for https://synthetic-user:synthetic-pass@[2001:db8::1]:8443/v1/items/123",
        )
        .unwrap();
        assert_eq!(ipv6.target, "2001:db8::1");
        assert!(ipv6.environmental);
        assert!(!ipv6.message_template.contains("synthetic-user"));
        assert!(!ipv6.message_template.contains("synthetic-pass"));

        let host = normalize_failure("connect ECONNREFUSED api.example.test:443 request id=12345")
            .unwrap();
        assert_eq!(host.target, "api.example.test");
        assert!(host.environmental);

        let path_a =
            normalize_failure("ENOENT: open /home/synthetic/private/a.txt request id=12345")
                .unwrap();
        let path_a_again =
            normalize_failure("ENOENT: open /home/synthetic/private/a.txt request id=98765")
                .unwrap();
        let path_b =
            normalize_failure("ENOENT: open /home/synthetic/private/b.txt request id=98765")
                .unwrap();
        let windows_path =
            normalize_failure(r"ENOENT: open C:\Users\synthetic\private\a.txt request id=12345")
                .unwrap();
        assert_eq!(path_a.id, path_a_again.id);
        assert_ne!(path_a.id, path_b.id);
        assert!(path_a.target.starts_with("path:"));
        assert!(!path_a.target.contains("/home/synthetic"));
        assert!(!path_a.message_template.contains("/home/synthetic"));
        assert!(windows_path.target.starts_with("path:"));
        assert!(!windows_path
            .message_template
            .contains(r"C:\Users\synthetic"));

        let missing_binary = normalize_failure(
            "synthetic-runner: executable not found in the effective child PATH or not executable",
        )
        .unwrap();
        let observed_binary = normalize_observed_target("binary", "synthetic-runner").unwrap();
        assert_eq!(missing_binary.error_class, "binary_not_found");
        assert_eq!(missing_binary.target, observed_binary.value);
        assert!(missing_binary.environmental);

        let missing_binary_path = normalize_failure(
            r"C:\Users\synthetic\runner.exe: executable not found in the effective child PATH or not executable",
        )
        .unwrap();
        let observed_binary_path =
            normalize_observed_target("binary", r"C:\Users\synthetic\runner.exe").unwrap();
        assert_eq!(missing_binary_path.target, observed_binary_path.value);
        assert!(!missing_binary_path
            .message_template
            .contains(r"C:\Users\synthetic"));
    }

    #[test]
    fn missing_source_rename_diagnostic_groups_and_redacts_spaced_paths_and_urls() {
        let source = "/tmp/synthetic source project/missing file.txt";
        let first_destination = "/tmp/synthetic destination project/first output.txt";
        let next_destination = "/tmp/synthetic destination project/next output.txt";
        let first_url =
            "https://synthetic-user:synthetic-password@private.example.test/private/path?token=synthetic-url-secret";
        let next_url =
            "http://synthetic-user:synthetic-password@private.example.test/private/path?token=synthetic-url-secret";
        let first_error = format!(
            "rename {source} -> {first_destination}: No such file or directory (os error 2): {first_url}"
        );
        let next_error = format!(
            "rename {source} -> {next_destination}: No such file or directory (os error 2): {next_url}"
        );
        let first = normalize_failure(&first_error).unwrap();
        let next = normalize_failure(&next_error).unwrap();
        assert_eq!(first.error_class, "path_missing");
        assert_eq!(first.target, path_identity(source));
        assert_eq!(first.id, next.id);
        assert_eq!(first.message_template, next.message_template);
        assert!(first.message_template.contains("<url>"));
        for private_value in [
            source,
            first_destination,
            next_destination,
            first_url,
            next_url,
            "source project",
            "missing file.txt",
            "destination project",
            "first output.txt",
            "next output.txt",
            "http://",
            "https://",
            "synthetic-user",
            "synthetic-password",
            "private.example.test",
            "/private/path",
            "synthetic-url-secret",
        ] {
            assert!(!first.message_template.contains(private_value));
        }

        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "renamer", &[]);
        let first_session = store.create_session(None).unwrap().id;
        let next_session = store.create_session(None).unwrap().id;
        record(
            &store,
            "tool-a",
            &first_session,
            "failure",
            "{}",
            &first_error,
        );
        record(
            &store,
            "tool-a",
            &next_session,
            "failure",
            "{}",
            &next_error,
        );
        let signatures = store.list_failure_signatures().unwrap();
        assert_eq!(signatures.len(), 1, "{signatures:#?}");
        assert_eq!(signatures[0].failures, 2);
        assert_eq!(signatures[0].target, path_identity(source));
        assert_eq!(signatures[0].example, first.message_template);
        for private_value in [
            source,
            first_destination,
            next_destination,
            first_url,
            next_url,
            "synthetic-user",
            "synthetic-password",
            "private.example.test",
            "/private/path",
            "synthetic-url-secret",
        ] {
            assert!(!signatures[0].example.contains(private_value));
        }
    }

    #[test]
    fn recovery_requires_the_same_tool_and_successfully_exercised_target() {
        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "one", &["net:api.example.test"]);
        add_tool(&store, "tool-b", "two", &["net:api.example.test"]);
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "HTTP 403 for https://api.example.test/items",
        );
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "HTTP 403 for https://other.example.test/items",
        );
        record(
            &store,
            "tool-b",
            "session-b",
            "failure",
            "{}",
            "HTTP 403 for https://api.example.test/items",
        );
        record_success(&store, "tool-a", "session-a", &[]);
        record_success_with_input(
            &store,
            "tool-a",
            "session-a",
            r#"{"url":"https://api.example.test/items"}"#,
            &[],
        );
        record_success(
            &store,
            "tool-a",
            "session-a",
            &[observed("host", "https://unrelated.example.test/path")],
        );
        let signatures = store.list_failure_signatures().unwrap();
        let api = signatures
            .iter()
            .find(|signature| signature.target == "api.example.test")
            .unwrap();
        assert_eq!(api.status, "active");
        assert!(api
            .affected_tools
            .iter()
            .all(|tool| tool.status == "active"));

        record_success(
            &store,
            "tool-a",
            "session-a",
            &[observed("host", "https://other.example.test/path")],
        );
        record_success(
            &store,
            "tool-b",
            "session-b",
            &[observed("host", "https://api.example.test/path")],
        );
        let signatures = store.list_failure_signatures().unwrap();
        let api = signatures
            .iter()
            .find(|signature| signature.target == "api.example.test")
            .unwrap();
        assert_eq!(api.status, "active");
        assert_eq!(
            api.affected_tools
                .iter()
                .find(|tool| tool.tool_id == "tool-a")
                .unwrap()
                .status,
            "active"
        );
        assert_eq!(
            api.affected_tools
                .iter()
                .find(|tool| tool.tool_id == "tool-b")
                .unwrap()
                .status,
            "cleared"
        );

        record_success(
            &store,
            "tool-a",
            "session-a",
            &[observed("host", "https://api.example.test/path")],
        );
        let signatures = store.list_failure_signatures().unwrap();
        let api = signatures
            .iter()
            .find(|signature| signature.target == "api.example.test")
            .unwrap();
        assert_eq!(api.status, "cleared");
        let history = store
            .failure_signature_invocations(&api.id, None)
            .unwrap()
            .invocations;
        assert_eq!(
            history
                .iter()
                .filter(|entry| entry.outcome == "failure")
                .count(),
            2
        );
        assert_eq!(
            history
                .iter()
                .filter(|entry| entry.outcome == "recovery")
                .count(),
            2
        );
        let other = signatures
            .iter()
            .find(|signature| signature.target == "other.example.test")
            .unwrap();
        assert_eq!(other.status, "cleared");
        assert_eq!(
            store
                .failure_signature_invocations(&other.id, None)
                .unwrap()
                .invocations
                .iter()
                .filter(|entry| entry.outcome == "recovery")
                .count(),
            1
        );
    }

    #[test]
    fn missing_path_recovery_uses_private_exact_path_identity() {
        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "one", &["fs:read:/home/synthetic"]);
        add_tool(&store, "tool-b", "two", &["fs:read:/home/synthetic"]);
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "ENOENT: open /home/synthetic/private/a.txt",
        );
        record(
            &store,
            "tool-b",
            "session-b",
            "failure",
            "{}",
            "ENOENT: open /home/synthetic/private/a.txt",
        );
        let signature = store.list_failure_signatures().unwrap().remove(0);
        assert_eq!(signature.affected_tools.len(), 2);
        assert!(signature.environmental);
        assert!(signature.target.starts_with("path:"));
        assert!(!signature.example.contains("/home/synthetic"));

        record_success_with_input(
            &store,
            "tool-a",
            "session-a",
            r#"{"path":"/home/synthetic/private/a.txt"}"#,
            &[],
        );
        record_success(
            &store,
            "tool-a",
            "session-a",
            &[observed("path", "/home/synthetic/private/b.txt")],
        );
        let active = store.list_failure_signatures().unwrap().remove(0);
        assert_eq!(active.status, "active");
        assert!(active
            .affected_tools
            .iter()
            .all(|tool| tool.status == "active"));

        record_success(
            &store,
            "tool-a",
            "session-a",
            &[observed("path", "/home/synthetic/private/a.txt")],
        );
        let recovered = store.list_failure_signatures().unwrap().remove(0);
        assert_eq!(recovered.status, "active");
        assert_eq!(
            recovered
                .affected_tools
                .iter()
                .find(|tool| tool.tool_id == "tool-a")
                .unwrap()
                .status,
            "cleared"
        );
        assert_eq!(
            recovered
                .affected_tools
                .iter()
                .find(|tool| tool.tool_id == "tool-b")
                .unwrap()
                .status,
            "active"
        );
    }

    #[test]
    fn code_shaped_signatures_clear_after_same_tool_success_without_holding_candidates() {
        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "one", &[]);
        add_tool(&store, "tool-b", "two", &[]);
        let failures = [
            ("TypeError: invalid value", "type_error"),
            ("schema mismatch: invalid data", "schema_mismatch"),
            ("runtime rejected a value", "other"),
        ];
        for (error, _) in failures {
            record(&store, "tool-a", "session-a", "failure", "{}", error);
        }
        let signatures = store.list_failure_signatures().unwrap();
        assert_eq!(signatures.len(), failures.len());
        assert!(signatures
            .iter()
            .all(|signature| !signature.environmental && signature.status == "active"));
        assert!(store
            .failure_holds_for_tool("tool-a", 3600)
            .unwrap()
            .is_empty());

        record_success(&store, "tool-b", "session-b", &[]);
        let other_tool_success = store.list_failure_signatures().unwrap();
        assert!(other_tool_success
            .iter()
            .all(|signature| signature.status == "active"));

        record_success(&store, "tool-a", "session-a", &[]);
        let recovered = store.list_failure_signatures().unwrap();
        for (_, error_class) in failures {
            let signature = recovered
                .iter()
                .find(|signature| signature.error_class == error_class)
                .unwrap();
            assert_eq!(signature.status, "cleared");
            assert!(store
                .failure_signature_invocations(&signature.id, None)
                .unwrap()
                .invocations
                .iter()
                .any(|event| event.outcome == "recovery"));
        }
        assert!(store
            .failure_holds_for_tool("tool-a", 3600)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn deleting_a_session_purges_only_its_signature_history_and_recomputes_state() {
        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "reader", &["net:api.example.test"]);
        let session_a = store.create_session(None).unwrap().id;
        let session_b = store.create_session(None).unwrap().id;
        record(
            &store,
            "tool-a",
            &session_a,
            "failure",
            "{}",
            "HTTP 403 for https://api.example.test/items",
        );
        record(
            &store,
            "tool-a",
            &session_b,
            "failure",
            "{}",
            "HTTP 403 for https://api.example.test/items",
        );
        record(
            &store,
            "tool-a",
            &session_a,
            "failure",
            "{}",
            "TypeError: only in the deleted session",
        );
        let shared_id = store
            .list_failure_signatures()
            .unwrap()
            .into_iter()
            .find(|signature| signature.error_class == "http_403")
            .unwrap()
            .id;
        record_success(
            &store,
            "tool-a",
            &session_a,
            &[observed("host", "https://api.example.test/items")],
        );
        assert_eq!(
            store
                .list_failure_signatures()
                .unwrap()
                .iter()
                .find(|signature| signature.id == shared_id)
                .unwrap()
                .status,
            "cleared"
        );

        assert!(store.delete_session(&session_a).unwrap());
        let signatures = store.list_failure_signatures().unwrap();
        assert_eq!(signatures.len(), 1);
        let shared = &signatures[0];
        assert_eq!(shared.id, shared_id);
        assert_eq!(shared.failures, 1);
        assert_eq!(shared.affected_sessions, vec![session_b.clone()]);
        assert_eq!(shared.affected_tools[0].status, "active");
        let history = store
            .failure_signature_invocations(&shared_id, None)
            .unwrap()
            .invocations;
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].session_id.as_deref(), Some(session_b.as_str()));
        assert_eq!(history[0].outcome, "failure");
    }

    #[test]
    fn failed_invocations_recover_other_observed_targets_but_not_the_failed_target() {
        let store = Store::open_in_memory().unwrap();
        add_tool(
            &store,
            "tool-a",
            "network client",
            &["net:api-a.example.test", "net:api-b.example.test"],
        );
        for host in ["api-a.example.test", "api-b.example.test"] {
            record(
                &store,
                "tool-a",
                "session-a",
                "failure",
                "{}",
                &format!("HTTP 403 from https://{host}/items"),
            );
        }
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "TypeError: later failure",
        );

        let invocation_id = store
            .start_invocation("tool-a", 1, Some("session-a"), None, None, "{}")
            .unwrap();
        store
            .finish_invocation_with_observed_targets_and_signature_error(
                &invocation_id,
                "tool-a",
                "failure",
                "",
                "",
                "enriched TypeError details",
                Some("TypeError: later failure"),
                1,
                100,
                &[observed("host", "https://api-a.example.test/items")],
            )
            .unwrap();
        let signatures = store.list_failure_signatures().unwrap();
        assert_eq!(
            signatures
                .iter()
                .find(|signature| signature.target == "api-a.example.test")
                .unwrap()
                .status,
            "cleared"
        );
        assert_eq!(
            signatures
                .iter()
                .find(|signature| signature.target == "api-b.example.test")
                .unwrap()
                .status,
            "active"
        );
        assert!(signatures
            .iter()
            .find(|signature| signature.error_class == "type_error")
            .is_some_and(|signature| signature.status == "active"));

        let repeated_failure = store
            .start_invocation("tool-a", 1, Some("session-a"), None, None, "{}")
            .unwrap();
        store
            .finish_invocation_with_observed_targets_and_signature_error(
                &repeated_failure,
                "tool-a",
                "failure",
                "",
                "",
                "enriched HTTP details",
                Some("HTTP 403 from https://api-a.example.test/another-path"),
                1,
                100,
                &[observed("host", "https://api-a.example.test/items")],
            )
            .unwrap();
        let signatures = store.list_failure_signatures().unwrap();
        assert_eq!(
            signatures
                .iter()
                .find(|signature| signature.target == "api-a.example.test")
                .unwrap()
                .status,
            "active"
        );
    }

    #[test]
    fn environmental_holds_expire_without_clearing_and_code_errors_do_not_hold() {
        let store = Store::open_in_memory().unwrap();
        add_tool(&store, "tool-a", "one", &["net:api.example.test"]);
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "HTTP 503 service unavailable",
        );
        let unknown_host = store
            .list_failure_signatures()
            .unwrap()
            .into_iter()
            .find(|signature| signature.target == "<unknown host>")
            .unwrap();
        assert!(!unknown_host.environmental);
        assert!(store
            .failure_holds_for_tool("tool-a", 3600)
            .unwrap()
            .is_empty());

        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "HTTP 503 for https://api.example.test/items",
        );
        assert_eq!(
            store.failure_holds_for_tool("tool-a", 3600).unwrap().len(),
            1
        );
        add_tool(&store, "tool-code", "code", &[]);
        record(
            &store,
            "tool-code",
            "session-code",
            "failure",
            "{}",
            "TypeError: invalid value",
        );
        assert!(store
            .failure_holds_for_tool("tool-code", 3600)
            .unwrap()
            .is_empty());
        record(
            &store,
            "tool-a",
            "session-a",
            "failure",
            "{}",
            "TypeError: invalid value",
        );
        assert_eq!(
            store.failure_holds_for_tool("tool-a", 3600).unwrap().len(),
            1
        );

        store
            .conn
            .execute(
                "UPDATE failure_signature_targets SET last_failed_at='2000-01-01T00:00:00Z'
                 WHERE signature_id IN (SELECT id FROM failure_signatures WHERE error_class='http_503')",
                [],
            )
            .unwrap();
        assert!(store
            .failure_holds_for_tool("tool-a", 3600)
            .unwrap()
            .is_empty());
        let still_active = store
            .list_failure_signatures()
            .unwrap()
            .into_iter()
            .find(|signature| signature.error_class == "http_503")
            .unwrap();
        assert_eq!(still_active.status, "active");
        assert!(still_active.affected_tools[0].cleared_at.is_none());
        assert!(store
            .failure_signature_invocations(&still_active.id, None)
            .unwrap()
            .invocations
            .iter()
            .all(|event| event.outcome != "recovery"));
        record_success(
            &store,
            "tool-a",
            "session-a",
            &[observed("host", "https://api.example.test/items")],
        );
        assert!(store
            .failure_holds_for_tool("tool-a", 3600)
            .unwrap()
            .is_empty());
        let recovered = store
            .list_failure_signatures()
            .unwrap()
            .into_iter()
            .find(|signature| signature.error_class == "http_503")
            .unwrap();
        assert_eq!(recovered.status, "cleared");
        assert_eq!(
            store
                .failure_signature_invocations(&recovered.id, None)
                .unwrap()
                .invocations
                .iter()
                .filter(|event| event.outcome == "recovery")
                .count(),
            1
        );
    }
}
