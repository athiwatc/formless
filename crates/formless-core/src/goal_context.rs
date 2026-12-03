use super::Store;
use anyhow::{Context, Result};
use serde_json::json;

pub(super) fn append(
    store: &Store,
    session_id: &str,
    context: &mut [serde_json::Value],
) -> Result<bool> {
    let goals = store.list_goals(Some(session_id), false)?;
    if goals.is_empty() {
        return Ok(false);
    }
    let data = serde_json::to_string(&goals)?;
    let frame = crate::provenance::frame("shared_goals", &[], &data);
    let first = context
        .first_mut()
        .context("Session context has no leading system message")?;
    if first["role"] != "system" {
        anyhow::bail!("Session context must have one leading system message");
    }
    let base = first["content"]
        .as_str()
        .context("Session system message must contain text")?;
    first["content"] = json!(format!(
        "{base}\n\nPersistent shared Goals (exact stored data; resume without rewriting):\n{frame}"
    ));
    Ok(true)
}
