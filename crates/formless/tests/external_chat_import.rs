use formless_core::{profile_lock::ProfileLock, Paths, Store};
use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const CHATGPT: &str = include_str!("fixtures/chatgpt-import.json");
const CLAUDE: &str = include_str!("fixtures/claude-chat-import.json");
const JSONL: &str = include_str!("fixtures/generic-chat-import.jsonl");

fn import(root: &Path, source: &str, file: &Path, dry_run: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_formless"));
    command
        .env_clear()
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("LOCALAPPDATA", root)
        .env("FORMLESS_DATA_DIR", root.join("data"))
        .env("FORMLESS_CONFIG_DIR", root.join("config"))
        .args([
            "--profile",
            "fixture",
            "sessions",
            "import",
            "--from",
            source,
        ]);
    #[cfg(windows)]
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    if dry_run {
        command.arg("--dry-run");
    }
    command.arg(file).output().unwrap()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn failed(output: Output) -> String {
    assert!(!output.status.success());
    String::from_utf8(output.stderr).unwrap()
}

fn no_profile(root: &Path) {
    assert!(!root.join("data").exists());
    assert!(!root.join("config").exists());
}

#[test]
fn chatgpt_dry_run_and_import_follow_only_the_current_path() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let file = root.join("conversations.json");
    fs::write(&file, CHATGPT).unwrap();
    let summary = "1 conversation(s), 4 message(s); skipped 1 conversation(s), 3 message(s)";
    let preview = success(import(root, "chatgpt", &file, true));
    assert!(preview.contains(&format!("would import {summary}")));
    assert!(preview.contains("2 abandoned branch(es) with 3 message(s)"));
    no_profile(root);

    let output = success(import(root, "chatgpt", &file, false));
    assert!(output.contains(&format!("imported {summary}")));
    let db = root.join("data/fixture/formless.db");
    assert!(db.is_file());
    assert!(!root.join("data/fixture/daemon.lock").exists());
    let before = fs::read(&db).unwrap();
    success(import(root, "chatgpt", &file, true));
    assert_eq!(fs::read(&db).unwrap(), before);

    let store = Store::open(&db).unwrap();
    let sessions = store.list_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert!(output.contains(&session.id));
    assert_eq!(session.name, "Invented Moon Garden");
    assert_eq!(session.tags, ["import:chatgpt"]);
    let rows = store.list_messages(&session.id).unwrap();
    assert_eq!(
        rows.iter().map(|row| row.role.as_str()).collect::<Vec<_>>(),
        ["system-note", "user", "assistant", "system-note"]
    );
    assert_eq!(
        rows[0].content,
        "[Imported system message] A synthetic transcript note."
    );
    assert_eq!(rows[1].content, "Can moon basil grow?\n[Unsupported image]");
    assert!(rows[3].content.contains("[Unsupported canvas artifact]"));
    let meta: Value = serde_json::from_str(rows[1].meta.as_deref().unwrap()).unwrap();
    assert_eq!(meta["import"]["title"], session.name);
    assert_eq!(meta["import"]["source"], "chatgpt");
    assert_eq!(meta["import"]["message_created_at"], 1704067201.25);
    assert_eq!(meta["import"]["conversation_created_at"], 1704067200);
    assert_eq!(meta["import"]["conversation_updated_at"], 1704067299);
    assert_eq!(
        store.search_sessions("moonbasil", 10).unwrap()[0].session_id,
        session.id
    );
    for discarded in [
        "abandonedkestrel",
        "abandonedotter",
        "abandonedibis",
        "unsupportedcanvaspayload",
    ] {
        assert!(store.search_sessions(discarded, 10).unwrap().is_empty());
    }
}

#[test]
fn claude_directory_and_jsonl_import_store_only_transcript_data() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let claude = root.join("claude");
    fs::create_dir(&claude).unwrap();
    fs::write(claude.join("conversations-1.json"), CLAUDE).unwrap();
    fs::write(claude.join("projects.json"), "not a conversation").unwrap();
    let jsonl = root.join("jsonl");
    fs::create_dir(&jsonl).unwrap();
    fs::write(jsonl.join("sample.jsonl"), JSONL).unwrap();
    let claude_summary = "1 conversation(s), 2 message(s); skipped 0 conversation(s), 1 message(s)";
    let jsonl_summary = "1 conversation(s), 4 message(s); skipped 1 conversation(s), 0 message(s)";
    assert!(success(import(root, "claude", &claude, true)).contains(claude_summary));
    assert!(success(import(root, "jsonl", &jsonl, true)).contains(jsonl_summary));
    no_profile(root);
    assert!(success(import(root, "claude", &claude, false)).contains(claude_summary));
    assert!(success(import(root, "jsonl", &jsonl, false)).contains(jsonl_summary));

    let store = Store::open(&root.join("data/fixture/formless.db")).unwrap();
    let sessions = store.list_sessions().unwrap();
    assert_eq!(sessions.len(), 2);
    let claude = sessions
        .iter()
        .find(|s| s.name == "Invented Cloud Observatory")
        .unwrap();
    assert_eq!(claude.tags, ["import:claude"]);
    let rows = store.list_messages(&claude.id).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].role, "user");
    assert_eq!(
        rows[0].content,
        "Let's count clouds.\n[Unsupported attachment]\n[Unsupported file]"
    );
    assert_eq!(rows[1].role, "assistant");
    assert_eq!(rows[1].content, "Cirrusfox is the code word.\n[Unsupported canvas artifact]\n[Unsupported image]\n[Unsupported content]");
    let meta: Value = serde_json::from_str(rows[0].meta.as_deref().unwrap()).unwrap();
    assert_eq!(meta["import"]["title"], claude.name);
    assert_eq!(meta["import"]["role"], "human");
    assert_eq!(meta["import"]["message_created_at"], "2026-01-01T13:01:00Z");
    assert_eq!(
        meta["import"]["conversation_updated_at"],
        "2026-01-01T13:10:00Z"
    );
    assert_eq!(
        store.search_sessions("cirrusfox", 10).unwrap()[0].session_id,
        claude.id
    );

    let jsonl = sessions
        .iter()
        .find(|s| s.name == "Invented Trail")
        .unwrap();
    assert_eq!(jsonl.tags, ["import:jsonl"]);
    let rows = store.list_messages(&jsonl.id).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].role, "system-note");
    assert_eq!(
        rows[2].content,
        "Follow the Starloam trail.\n[Unsupported file]\n[Unsupported tool call]"
    );
    assert_eq!(rows[3].role, "system-note");
    assert_eq!(
        rows[3].content,
        "[Imported tool message] Offline trail marker."
    );
    let meta: Value = serde_json::from_str(rows[3].meta.as_deref().unwrap()).unwrap();
    assert_eq!(meta["import"]["message_created_at"], "2026-01-02T01:03:00Z");
    assert_eq!(meta["import"]["role"], "tool");
    assert!(meta.get("tool_call_id").is_none());
    assert_eq!(
        store.search_sessions("starloam", 10).unwrap()[0].session_id,
        jsonl.id
    );
}

#[test]
fn imported_terminal_controls_are_visible_without_losing_source_metadata() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let file = root.join("chats.jsonl");
    let title = "Invented title\u{1b}\u{202e}";
    fs::write(
        &file,
        serde_json::json!({
            "title":title,
            "messages":[{"role":"user","content":"Line one\r\n\tLine two\u{9b}."}],
        })
        .to_string(),
    )
    .unwrap();
    success(import(root, "jsonl", &file, false));
    let store = Store::open(&root.join("data/fixture/formless.db")).unwrap();
    let session = &store.list_sessions().unwrap()[0];
    assert_eq!(session.name, r"Invented title\u{1b}\u{202e}");
    let rows = store.list_messages(&session.id).unwrap();
    assert_eq!(rows[0].content, "Line one\n\tLine two\\u{9b}.");
    let raw = rows[0].meta.as_deref().unwrap();
    assert!(!raw.chars().any(|ch| matches!(ch, '\u{1b}' | '\u{202e}')));
    let meta: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(meta["import"]["title"], title);
}

#[test]
fn malformed_input_names_the_conversation_and_does_not_write() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let chatgpt = root.join("bad-graph.json");
    fs::write(
        &chatgpt,
        r#"[{"mapping":{}},{"current_node":"a","mapping":{"a":{"parent":"a"}}}]"#,
    )
    .unwrap();
    let error = failed(import(root, "chatgpt", &chatgpt, false));
    assert!(error.contains("bad-graph.json: conversation 2") && error.contains("cycle"));
    no_profile(root);
    fs::write(
        &chatgpt,
        r#"[{"mapping":{}},{"current_node":"a","mapping":{"root":{"message":null,"parent":null},"a":{"message":{"author":{"role":"user"},"content":"Synthetic suffix"}}}}]"#,
    )
    .unwrap();
    let error = failed(import(root, "chatgpt", &chatgpt, false));
    assert!(
        error.contains("bad-graph.json: conversation 2")
            && error.contains("missing its parent field")
    );
    no_profile(root);

    let claude = root.join("bad-syntax.json");
    fs::write(&claude, r#"[{"chat_messages":[]}, {"name": ]"#).unwrap();
    assert!(
        failed(import(root, "claude", &claude, true)).contains("bad-syntax.json: conversation 2")
    );
    no_profile(root);

    let jsonl = root.join("input");
    fs::create_dir(&jsonl).unwrap();
    fs::write(jsonl.join("a.jsonl"), JSONL).unwrap();
    fs::write(jsonl.join("b.jsonl"), format!("{JSONL}\n# not JSON")).unwrap();
    let error = failed(import(root, "jsonl", &jsonl, false));
    assert!(
        error.contains("b.jsonl: conversation 3 (line 5)"),
        "{error}"
    );
    no_profile(root);
}

#[test]
fn oversize_conversation_is_rejected_in_preview_and_before_saving() {
    use std::io::Write as _;

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let file = root.join("oversize.jsonl");
    let mut input = fs::File::create(&file).unwrap();
    writeln!(
        input,
        r#"{{"messages":[{{"role":"user","content":"Invented note"}}]}}"#
    )
    .unwrap();
    let data = serde_json::json!({
        "messages":[{
            "role":"user",
            "content":"\"".repeat(formless_protocol::MAX_FRAME_BYTES / 2),
        }],
    });
    serde_json::to_writer(&mut input, &data).unwrap();
    drop(input);
    drop(data);

    for dry_run in [true, false] {
        let error = failed(import(root, "jsonl", &file, dry_run));
        assert!(error.contains("oversize.jsonl: conversation 2 (line 2)"));
        assert!(
            error.contains("conversation is too large to open"),
            "{error}"
        );
        no_profile(root);
    }
}

#[test]
fn preview_works_while_a_profile_owner_is_held_but_saving_does_not() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let file = root.join("chats.jsonl");
    fs::write(&file, JSONL).unwrap();
    let paths = Paths::from_dirs(root.join("data/fixture"), root.join("config/fixture")).unwrap();
    let _owner = ProfileLock::owner(&paths).unwrap();
    assert!(success(import(root, "jsonl", &file, true)).contains("would import 1 conversation"));
    assert!(failed(import(root, "jsonl", &file, false)).contains("profile is owned by a daemon"));
    assert!(!paths.db_file().exists());
}
