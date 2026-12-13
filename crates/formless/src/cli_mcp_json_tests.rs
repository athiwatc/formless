use super::*;
use serde_json::json;

fn parse_mcp(args: &[&str]) -> McpAction {
    match Cli::try_parse_from(args).unwrap().cmd {
        Some(Cmd::Mcp { action }) => action,
        _ => panic!("expected mcp command"),
    }
}

#[test]
fn json_flags_parse_for_mcp_projections() {
    assert!(matches!(
        parse_mcp(&["formless", "mcp", "catalog", "--json"]),
        McpAction::Catalog { json: true }
    ));
    assert!(matches!(
        parse_mcp(&["formless", "mcp", "import", "--json"]),
        McpAction::Import { json: true, .. }
    ));
    assert!(matches!(
        parse_mcp(&["formless", "mcp", "log", "fixture", "--json"]),
        McpAction::Log { json: true, .. }
    ));
    assert!(matches!(
        parse_mcp(&["formless", "mcp", "tools", "fixture", "--json"]),
        McpAction::Tools { json: true, .. }
    ));
    assert!(matches!(
        parse_mcp(&["formless", "mcp", "tool", "fixture", "example", "--on", "--json"]),
        McpAction::Tool { json: true, .. }
    ));
}

#[test]
fn json_projection_preserves_the_daemon_value() {
    let reply = json!({"future": [null, 0, true], "tools": []});
    let output = mcp_json(&reply).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), reply);
}
