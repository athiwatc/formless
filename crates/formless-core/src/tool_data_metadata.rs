//! Owner-initiated, metadata-only Tool store inspection. Not a sandbox API.
use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use formless_protocol::{ToolDataEntry, ToolDataPage};
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ToolDataInputError {
    #[error("unknown Tool ID")]
    UnknownTool,
    #[error("shared store not declared by the current Tool version")]
    UndeclaredScope,
    #[error("invalid Tool data cursor for this scope")]
    InvalidCursor,
}

const PAGE: usize = 100;
const PREFIX: &str = "td1.";

// A key may contain NULs or start with a dash. Encode the exclusive boundary
// for argv, binding it to the selected Tool and namespace (not authorization).
fn boundary(scope: &[u8], cursor: &str) -> Option<String> {
    let payload = cursor.strip_prefix(PREFIX)?;
    // SHA-256 scope + at most 256 bytes of key, base64url encoded.
    if payload.len() > 384 {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let key = decoded.strip_prefix(scope)?;
    if key.is_empty() {
        return None;
    }
    String::from_utf8(key.to_vec()).ok()
}

impl Store {
    pub(crate) fn tool_data_page(
        &self,
        id: &str,
        shared: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<ToolDataPage> {
        // The audit is the only write. A failed audit must not release a page.
        self.transaction(|st| {
            let caps: String = st
                .ps(
                    "SELECT v.capabilities FROM tools t LEFT JOIN tool_versions v
                 ON v.tool_id=t.id AND v.version=t.current_version WHERE t.id=?1",
                )?
                .query_row([id], |row| row.get::<_, Option<String>>(0))
                .optional()?
                .ok_or(ToolDataInputError::UnknownTool)?
                .context("missing current Tool version")?;
            let namespace = if let Some(ns) = shared {
                let specs: Vec<String> = serde_json::from_str(&caps)
                    .map_err(|_| anyhow!("could not read current Tool capabilities"))?;
                let current = Capabilities::parse(&specs)
                    .map_err(|_| anyhow!("could not verify current Tool capabilities"))?;
                anyhow::ensure!(
                    current.store_shared.iter().any(|name| name == ns),
                    ToolDataInputError::UndeclaredScope
                );
                format!("shared:{ns}")
            } else {
                format!("tool:{id}")
            };
            let scope = Sha256::digest(serde_json::to_vec(&(id, &namespace))?);
            let after = match cursor {
                Some(c) => boundary(&scope, c).ok_or(ToolDataInputError::InvalidCursor)?,
                None => String::new(), // keys are nonempty
            };
            let mut statement = st.ps(
                "SELECT key,formless_utf8_bytes(value),updated_at FROM tool_kv
                 WHERE namespace=?1 AND key>?2 ORDER BY key LIMIT ?3",
            )?;
            let mut entries = statement
                .query_map(params![namespace, after, PAGE + 1], |row| {
                    let key: String = row.get(0)?;
                    Ok(ToolDataEntry {
                        key_bytes: key.len(),
                        key,
                        value_bytes: row.get(1)?,
                        updated_at: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let next_cursor = (entries.len() > PAGE).then(|| {
                entries.truncate(PAGE);
                let key = entries[PAGE - 1].key.as_bytes();
                let payload = URL_SAFE_NO_PAD.encode([&scope[..], key].concat());
                format!("{PREFIX}{payload}")
            });
            st.audit(
                "user",
                "tool.data.list",
                &json!({
                    "tool_id": id, "shared": shared.is_some(), "count": entries.len(),
                })
                .to_string(),
            )?;
            Ok(ToolDataPage {
                tool_id: id.into(),
                namespace,
                entries,
                next_cursor,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn register(st: &Store, name: &str, scopes: &[&str]) -> String {
        let specs = scopes
            .iter()
            .map(|ns| format!("store:{ns}"))
            .collect::<Vec<_>>();
        let caps = Capabilities::parse(&specs).unwrap();
        st.create_tool_version(name, "fixture", "{}", "{}", "", &caps, 64, "user")
            .unwrap()
            .0
            .id
    }

    #[test]
    fn metadata_pages_are_bounded_stable_and_audited_without_data() -> Result<()> {
        let st = Store::open_in_memory()?;
        let id = register(&st, "sample", &["team"]);
        let other = register(&st, "other", &["team"]);
        let own = format!("tool:{id}");
        let value = json!("ข้อมูล");
        for i in 0..PAGE - 1 {
            st.kv_set(&own, &format!("a{i:03}"), &value)?;
        }
        let edge = format!("b\0{}", "ก".repeat(84)) + "12";
        assert_eq!(edge.len(), 256);
        st.kv_set(&own, &edge, &value)?;
        st.kv_set(&own, "c", &value)?;
        let usage = st.tool_store_usage()?;
        let first = st.tool_data_page(&id, None, None)?;
        assert_eq!(first.entries.len(), PAGE);
        let last = first.entries.last().unwrap();
        assert_eq!((&last.key, last.key_bytes), (&edge, edge.len()));
        assert_eq!(last.value_bytes, value.to_string().len());
        assert!(!last.updated_at.is_empty());
        assert!(!serde_json::to_string(&first)?.contains("ข้อมูล"));
        let cursor = first.next_cursor.as_deref().unwrap();
        assert!(cursor.is_ascii() && cursor.len() <= 388);
        assert!(st.tool_data_page(&id, Some("team"), Some(cursor)).is_err());
        assert!(st.tool_data_page(&other, None, Some(cursor)).is_err());
        assert!(st
            .tool_data_page(&id, None, Some(&"x".repeat(400)))
            .is_err());
        assert_eq!(st.tool_store_usage()?, usage);
        // Changing earlier rows between pages must not move the boundary.
        st.kv_delete(&own, &edge)?;
        st.kv_set(&own, "aa", &value)?;
        st.kv_set(&own, "ab", &value)?;
        let second = st.tool_data_page(&id, None, Some(cursor))?;
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].key, "c");
        assert!(second.next_cursor.is_none());
        let audit = st.list_audit(Some("tool.data.list"), None, 10)?;
        assert_eq!(audit.len(), 2);
        for entry in audit {
            assert_eq!(entry.actor, "user");
            let detail: Value = serde_json::from_str(&entry.detail)?;
            assert_eq!(detail.as_object().unwrap().len(), 3);
            assert_eq!(detail["tool_id"], id);
            assert_eq!(detail["shared"], false);
            assert!(matches!(detail["count"].as_u64(), Some(1 | 100)));
        }
        Ok(())
    }

    #[test]
    fn exact_current_scope_only_and_no_page_when_audit_fails() -> Result<()> {
        let st = Store::open_in_memory()?;
        let id = register(&st, "reader", &["common"]);
        st.kv_set("shared:common", "item", &json!(42))?;
        st.kv_set("harness:common", "unrelated", &json!(42))?;
        assert!(st.tool_data_page("reader", None, None).is_err());
        assert!(st.tool_data_page(&id, None, None)?.entries.is_empty());
        assert!(st.tool_data_page(&id, Some("other"), None).is_err());
        let page = st.tool_data_page(&id, Some("common"), None)?;
        assert_eq!(page.namespace, "shared:common");
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].key, "item");
        assert_eq!(id, register(&st, "reader", &[]));
        assert!(st.tool_data_page(&id, Some("common"), None).is_err());
        st.conn.execute_batch(
            "CREATE TEMP TRIGGER paused BEFORE INSERT ON audit
            BEGIN SELECT RAISE(ABORT, 'audit paused'); END;",
        )?;
        let audit_error = st.tool_data_page(&id, None, None).unwrap_err();
        assert!(!audit_error.is::<ToolDataInputError>());
        assert_eq!(st.kv_get("shared:common", "item")?, Some(json!(42)));
        Ok(())
    }
}
