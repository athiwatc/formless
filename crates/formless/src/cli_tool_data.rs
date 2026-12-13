//! Explicit metadata pages, separate from ordinary Tool detail and bundles.
use super::*;
use formless_protocol::{ToolDataPage, TOOL_DATA_METADATA_FEATURE};

#[derive(Subcommand)]
pub(super) enum Action {
    /// List up to 100 keys, their UTF-8 sizes and last-write times.
    ///
    /// Key names can be sensitive. The cursor encodes the last key, not
    /// permission to read it. Shell history can retain a supplied cursor.
    List {
        /// Exact Tool name or full ID
        name: String,
        /// Select one current store:NAME declaration instead of the private namespace
        #[arg(long, value_name = "NS")]
        shared: Option<String>,
        /// Continue from the previous page for this Tool and namespace
        #[arg(long)]
        cursor: Option<String>,
        /// Print the metadata page as JSON
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn run(paths: &Paths, action: Action) -> Result<()> {
    use formless_tui::client::request_once;
    let Action::List {
        name,
        shared,
        cursor,
        json,
    } = action;
    let ping = request_once(paths, Request::Ping)?;
    anyhow::ensure!(
        ping["features"].as_array().is_some_and(|features| features.iter().any(|f| f == TOOL_DATA_METADATA_FEATURE)),
        "the running daemon does not support Tool data inspection; update and restart the selected profile's daemon"
    );
    let id = find_tool(paths, &name)?.id;
    let namespace = match &shared {
        Some(ns) => format!("shared:{ns}"),
        None => format!("tool:{id}"),
    };
    let page: ToolDataPage = serde_json::from_value(request_once(
        paths,
        Request::ListToolData {
            id: id.clone(),
            shared,
            cursor,
        },
    )?)?;
    anyhow::ensure!(
        page.tool_id == id && page.namespace == namespace,
        "unexpected Tool data scope"
    );
    render(&page, json, &mut std::io::stdout().lock())
}

fn render(page: &ToolDataPage, json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(page)?)?;
        return Ok(());
    }
    writeln!(
        out,
        "Namespace: {:?} (Tool {:?})",
        page.namespace, page.tool_id
    )?;
    if page.entries.is_empty() {
        writeln!(out, "No keys on this page.")?;
    }
    for entry in &page.entries {
        writeln!(
            out,
            "{:?}  key: {} B  JSON: {} B  last written: {:?}",
            entry.key, entry.key_bytes, entry.value_bytes, entry.updated_at
        )?;
    }
    if let Some(cursor) = &page.next_cursor {
        writeln!(out, "Next page: repeat with --cursor {cursor:?}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_data_list_accepts_explicit_scope_and_page() {
        assert!(Cli::try_parse_from(["formless", "tools", "data", "list", "sample"]).is_ok());
        assert!(Cli::try_parse_from([
            "formless",
            "tools",
            "data",
            "list",
            "sample",
            "--shared",
            "team",
            "--cursor",
            "td1.example",
            "--json"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["formless", "tools", "data", "list"]).is_err());
    }

    #[test]
    fn tool_data_argument_codes_exit_two_but_operational_failures_exit_one() {
        use formless_protocol::codes;
        for (code, expected) in [
            (Some(codes::INVALID), 2),
            (Some(codes::NOT_FOUND), 2),
            (Some(codes::INTERNAL), 1),
            (None, 1),
        ] {
            let error = formless_tui::client::DaemonError {
                code: code.map(str::to_owned),
                message: "Tool data request failed".into(),
            };
            assert_eq!(exit_code(&error.into()), expected);
        }
    }

    #[test]
    fn tool_data_renders_only_typed_metadata_and_escapes_keys() {
        let page: ToolDataPage = serde_json::from_value(serde_json::json!({
            "tool_id":"t", "namespace":"shared:team", "next_cursor":"td1.next",
            "entries":[{"key":"a\nb","key_bytes":3,"value_bytes":7,"updated_at":"today","value":"omitted"}]
        })).unwrap();
        let mut out = Vec::new();
        render(&page, false, &mut out).unwrap();
        let human = String::from_utf8(out).unwrap();
        assert!(human.contains("a\\nb") && !human.contains("omitted"));
        assert!(human.contains("JSON: 7 B") && human.contains("--cursor"));
        let mut out = Vec::new();
        render(&page, true, &mut out).unwrap();
        let report: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(report["entries"][0]["key"], "a\nb");
        assert!(report["entries"][0].get("value").is_none());
        assert_eq!(report["next_cursor"], "td1.next");
    }
}
