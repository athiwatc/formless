//! User memory (SPEC §7.11): notes written by the agent, deduplicated,
//! scoped, and snapshotted into new Sessions' system prompts.

use formless_core::{Paths, Store};
use std::sync::Arc;

fn temp_paths(tag: &str) -> Paths {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let base = std::env::temp_dir().join(format!("fl-{tag}-{short}"));
    let paths = Paths {
        data_dir: base.join("d"),
        config_dir: base.join("c"),
        profile: format!("test-{tag}-{short}"),
    };
    std::fs::create_dir_all(&paths.data_dir).unwrap();
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    paths
}

// A missing path within the platform's native absolute-path syntax.
fn project_scope(name: &str) -> String {
    #[cfg(windows)]
    let root = r"C:\";
    #[cfg(not(windows))]
    let root = "/";
    format!(
        "project:{}",
        std::path::Path::new(root).join(name).display()
    )
}

#[test]
fn memories_are_validated_deduplicated_and_scoped() {
    let store = Store::open_in_memory().unwrap();
    let (a, new) = store
        .add_memory("Uses  pnpm, not npm", "global", "agent", Some("s1"))
        .unwrap();
    assert!(new);
    assert_eq!(a.text, "Uses pnpm, not npm");
    let (b, new) = store
        .add_memory("uses pnpm, NOT npm ", "global", "agent", None)
        .unwrap();
    assert!(
        !new && b.id == a.id,
        "duplicate refreshes the existing note"
    );
    store
        .add_memory(
            "Tests run with make check",
            &project_scope("formless-memory-test-project"),
            "agent",
            None,
        )
        .unwrap();
    assert!(store.add_memory("", "global", "agent", None).is_err());
    assert!(store
        .add_memory(&"x".repeat(301), "global", "agent", None)
        .is_err());
    assert!(store
        .add_memory("ok", "project:relative", "agent", None)
        .is_err());

    let block = formless_core::memory::prompt_block(&store.list_memories().unwrap());
    assert!(block.contains(&format!("- Uses pnpm, not npm [{}]", a.id)));
    assert!(block.contains(&format!(
        "When working in {}:\n- Tests run with make check",
        &project_scope("formless-memory-test-project")["project:".len()..]
    )));

    store.update_memory(&a.id, None, None, Some(false)).unwrap();
    let (duplicate, new) = store
        .add_memory("uses pnpm, NOT npm", "global", "agent", None)
        .unwrap();
    assert!(!new);
    assert_eq!(duplicate.id, a.id);
    assert!(
        !duplicate.enabled,
        "a duplicate must preserve the user's choice"
    );
    let enabled = store
        .update_memory(&a.id, None, None, Some(true))
        .unwrap()
        .unwrap();
    assert!(
        enabled.enabled,
        "the user can explicitly turn a note back on"
    );
    store.update_memory(&a.id, None, None, Some(false)).unwrap();
    let block = formless_core::memory::prompt_block(&store.list_memories().unwrap());
    assert!(!block.contains("pnpm"), "disabled notes are left out");
    assert!(store.delete_memory(&a.id).unwrap());
    assert!(!store.delete_memory(&a.id).unwrap());
}

#[test]
fn spelling_variants_refresh_existing_memory_and_group_legacy_notes_safely() {
    let paths = temp_paths("memory-scopes");
    let store = Store::open(&paths.db_file()).unwrap();
    let root = paths.data_dir.join("project");
    std::fs::create_dir(&root).unwrap();
    let plain = format!("project:{}", root.display());
    let expected = format!("project:{}", root.canonicalize().unwrap().display());
    let variant = format!("{plain}//./");
    let (first, _) = store
        .add_memory("a local convention", &variant, "user", None)
        .unwrap();
    assert_eq!(first.scope, expected);
    let (legacy, _) = store
        .add_memory("another convention", "global", "user", None)
        .unwrap();
    let (unsafe_note, _) = store
        .add_memory("omitted legacy note", "global", "user", None)
        .unwrap();
    let db = rusqlite::Connection::open(paths.db_file()).unwrap();
    db.execute(
        "UPDATE memories SET scope=?1 WHERE id=?2",
        rusqlite::params![variant, legacy.id],
    )
    .unwrap();
    db.execute(
        "UPDATE memories SET scope=?1 WHERE id=?2",
        rusqlite::params![format!("{plain}\nlegacy heading"), unsafe_note.id],
    )
    .unwrap();
    let prompt = formless_core::memory::prompt_block(&store.list_memories().unwrap());
    assert_eq!(prompt.matches("When working in ").count(), 1);
    assert!(prompt.contains("a local convention") && prompt.contains("another convention"));
    assert!(!prompt.contains("omitted legacy note") && !prompt.contains("legacy heading"));
    let (duplicate, created) = store
        .add_memory("another convention", &plain, "user", None)
        .unwrap();
    assert!(!created);
    assert_eq!(duplicate.id, legacy.id);
    assert_eq!(duplicate.scope, expected);
    #[cfg(unix)]
    {
        let link = paths.data_dir.join("alias");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let (duplicate, created) = store
            .add_memory(
                "a local convention",
                &format!("project:{}", link.display()),
                "user",
                None,
            )
            .unwrap();
        assert!(!created);
        assert_eq!(duplicate.id, first.id);
    }
}

#[tokio::test]
async fn all_memory_writers_refuse_multiline_project_scopes() {
    use formless_protocol::Request;
    let paths = temp_paths("memory-scope-writers");
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let session = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths).unwrap());
    let invalid = format!("{}\nsecond line", project_scope("formless-project"));
    let args = serde_json::json!({"text":"saved preference","scope":invalid});
    let (message, success) = daemon
        .call_tool_direct_outcome(&session, "remember", args)
        .await;
    assert!(!success && message.contains("memory scope"), "{message}");
    assert!(daemon
        .handle(Request::UpsertMemory {
            id: None,
            text: Some("saved preference".into()),
            scope: Some(invalid.clone()),
            enabled: None
        })
        .await
        .is_err());
    let (valid, _) = store
        .add_memory("saved preference", "global", "user", None)
        .unwrap();
    assert!(store
        .update_memory(&valid.id, None, Some(&invalid), None)
        .is_err());
    assert_eq!(
        store.get_memory(&valid.id).unwrap().unwrap().scope,
        "global"
    );
    for bad in [
        r"project:prefix:C:\x".to_owned(),
        "project:relative".into(),
        format!("{} extra", project_scope("app")),
        format!("{}\u{202e}", project_scope("app")),
        format!("{}/{}", project_scope("app"), "a".repeat(4096)),
    ] {
        assert!(
            store.add_memory("invalid", &bad, "user", None).is_err(),
            "{bad:?}"
        );
    }
    assert_eq!(store.list_memories().unwrap().len(), 1);
}

#[test]
fn optimiser_edits_allow_long_notes_and_duplicate_edits_are_named() {
    let store = Store::open_in_memory().unwrap();
    let long_text = format!("{}x", "prefers concise answers. ".repeat(32).trim_end());
    assert_eq!(
        long_text.chars().count(),
        formless_core::memory::MAX_OPTIMISER_CHARS
    );
    assert!(long_text.chars().count() > formless_core::memory::MAX_CHARS);
    let (optimiser_note, _) = store
        .add_memory("Short optimiser note", "global", "optimiser", None)
        .unwrap();
    let edited = store
        .update_memory(&optimiser_note.id, Some(&long_text), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(edited.text, long_text);

    let too_long = format!("{long_text}x");
    assert_eq!(
        too_long.chars().count(),
        formless_core::memory::MAX_OPTIMISER_CHARS + 1
    );
    let error = store
        .update_memory(&optimiser_note.id, Some(&too_long), None, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("800 characters"), "{error}");
    assert_eq!(
        store.get_memory(&optimiser_note.id).unwrap().unwrap().text,
        long_text
    );

    let moved = store
        .update_memory(
            &optimiser_note.id,
            None,
            Some(&project_scope("formless-memory-test-workspace")),
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(moved.scope, project_scope("formless-memory-test-workspace"));
    let disabled = store
        .update_memory(&optimiser_note.id, None, None, Some(false))
        .unwrap()
        .unwrap();
    assert!(!disabled.enabled);

    let (first, _) = store
        .add_memory("Use tabs in fixtures", "global", "user", None)
        .unwrap();
    store
        .add_memory("Use spaces in fixtures", "global", "user", None)
        .unwrap();
    let error = store
        .update_memory(&first.id, Some("Use   spaces in fixtures"), None, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("memory duplicate"), "{error}");
    assert!(!error.contains("UNIQUE constraint failed"), "{error}");
    assert_eq!(
        store.get_memory(&first.id).unwrap().unwrap().text,
        "Use tabs in fixtures"
    );

    store
        .add_memory(
            "Use tabs in fixtures",
            &project_scope("formless-memory-test-workspace"),
            "user",
            None,
        )
        .unwrap();
    let error = store
        .update_memory(
            &first.id,
            None,
            Some(&project_scope("formless-memory-test-workspace")),
            None,
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("memory duplicate"), "{error}");
    assert!(!error.contains("UNIQUE constraint failed"), "{error}");
    let original = store.get_memory(&first.id).unwrap().unwrap();
    assert_eq!(original.text, "Use tabs in fixtures");
    assert_eq!(original.scope, "global");
}

#[test]
fn ordinary_memory_edits_enforce_the_300_character_limit() {
    let store = Store::open_in_memory().unwrap();
    let (note, _) = store
        .add_memory("Original user note", "global", "user", None)
        .unwrap();
    let max_text = format!("{}words", "word ".repeat(59));
    assert_eq!(max_text.chars().count(), formless_core::memory::MAX_CHARS);

    let edited = store
        .update_memory(&note.id, Some(&max_text), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(edited.text, max_text);

    let too_long = format!("{max_text}x");
    assert_eq!(
        too_long.chars().count(),
        formless_core::memory::MAX_CHARS + 1
    );
    let error = store
        .update_memory(&note.id, Some(&too_long), None, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("300 characters"), "{error}");
    assert_eq!(store.get_memory(&note.id).unwrap().unwrap().text, max_text);
}

#[test]
fn metadata_only_memory_edits_preserve_legacy_optimizer_text() {
    let paths = temp_paths("legacy-memory");
    let db_path = paths.db_file();
    let store = Store::open(&db_path).unwrap();
    let (note, _) = store
        .add_memory("Temporary note", "global", "optimiser", None)
        .unwrap();
    drop(store);

    let legacy_text = "Keep this line.\n  Preserve this continuation.";
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute(
        "UPDATE memories SET text=trim(?2), dedup_key=lower(trim(?2)), proposal_id='history-proposal' WHERE id=?1",
        rusqlite::params![note.id, legacy_text],
    )
    .unwrap();
    drop(db);

    let store = Store::open(&db_path).unwrap();
    let scoped = store
        .update_memory(
            &note.id,
            None,
            Some(&project_scope("formless-memory-test-legacy")),
            None,
        )
        .unwrap()
        .unwrap();
    assert_eq!(scoped.text, legacy_text);
    let disabled = store
        .update_memory(&note.id, None, None, Some(false))
        .unwrap()
        .unwrap();
    assert_eq!(disabled.text, legacy_text);
}

#[tokio::test(flavor = "multi_thread")]
async fn remember_and_forget_built_ins_feed_the_next_session() {
    let paths = temp_paths("memory");
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let s1 = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let out: serde_json::Value = serde_json::from_str(
        &daemon
            .call_tool_direct(
                &s1,
                "remember",
                serde_json::json!({"text": "Answer in Thai"}),
            )
            .await,
    )
    .unwrap();
    let id = out["id"].as_str().unwrap().to_string();
    assert_eq!(out["saved"], "new");
    let m = store.get_memory(&id).unwrap().unwrap();
    assert_eq!(
        (m.author.as_str(), m.session_id.as_deref()),
        ("agent", Some(s1.as_str()))
    );
    assert!(daemon
        .effective_system_prompt()
        .contains("- Answer in Thai"));

    let gone = daemon
        .call_tool_direct(&s1, "forget", serde_json::json!({"id": id}))
        .await;
    assert!(gone.contains("forgotten"), "{gone}");
    let missing = daemon
        .call_tool_direct(&s1, "forget", serde_json::json!({"id": id}))
        .await;
    assert!(missing.starts_with("error:"), "{missing}");
}

#[tokio::test(flavor = "multi_thread")]
async fn users_list_add_edit_and_delete_memories() {
    use formless_protocol::Request;
    let paths = temp_paths("memreq");
    formless_core::Config::default().save(&paths).unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let added = daemon
        .handle(Request::UpsertMemory {
            id: None,
            text: Some("Projects live in ~/code".into()),
            scope: None,
            enabled: None,
        })
        .await
        .unwrap();
    let id = added["id"].as_str().unwrap().to_string();
    assert_eq!(
        (added["author"].as_str(), added["scope"].as_str()),
        (Some("user"), Some("global"))
    );
    let edited = daemon
        .handle(Request::UpsertMemory {
            id: Some(id.clone()),
            text: Some("Projects live in ~/src".into()),
            scope: None,
            enabled: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(
        (edited["text"].as_str(), edited["enabled"].as_bool()),
        (Some("Projects live in ~/src"), Some(false))
    );
    let another = daemon
        .handle(Request::UpsertMemory {
            id: None,
            text: Some("Projects live in ~/elsewhere".into()),
            scope: None,
            enabled: None,
        })
        .await
        .unwrap();
    let duplicate_error = daemon
        .handle(Request::UpsertMemory {
            id: Some(id.clone()),
            text: another["text"].as_str().map(str::to_owned),
            scope: None,
            enabled: None,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(
        duplicate_error.contains("memory duplicate"),
        "{duplicate_error}"
    );
    assert!(
        !duplicate_error.contains("UNIQUE constraint failed"),
        "{duplicate_error}"
    );
    let list = daemon.handle(Request::ListMemories).await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);
    daemon
        .handle(Request::DeleteMemory { id: id.clone() })
        .await
        .unwrap();
    assert!(daemon.handle(Request::DeleteMemory { id }).await.is_err());
    daemon
        .handle(Request::DeleteMemory {
            id: another["id"].as_str().unwrap().to_string(),
        })
        .await
        .unwrap();
    assert_eq!(
        daemon.handle(Request::ListMemories).await.unwrap(),
        serde_json::json!([])
    );
}

#[test]
fn secrets_are_refused() {
    use formless_core::memory::find_secret;
    for secret in [
        "My OpenAI key is sk-proj-abcdefghijklmnop1234567890",
        "use ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789 for GitHub",
        "OPENAI_API_KEY=sk-proj-abcdefghijklmnop1234567890",
        "MY_TOKEN=ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
        "DEPLOYMENT_KEY=fixture1234",
        "service_token_backup: shortfixture",
        "https://fixture:ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789@example.test",
        "postgres://u:p@example.test/db",
        "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        "hub:hf_abcdefghijklmnop",
        "pkg/npm_abcdefghijklmnop",
        "credential@pypi-abcdefghijklmnop",
        "SG.abcdefghijklmnop",
        "xapp-abcdefghijklmnop",
        "whsec_abcdefghijklmnop",
        "dop_v1_abcdefghijklmnop",
        "AGE-SECRET-KEY-1ABCDEFGHIJKLMNOP",
        "AWS: AKIAIOSFODNN7EXAMPLE",
        "Authorization: Bearer abcdefghijklmnopqrstuvwxyz",
        "password is hunter2!",
        "db password: correct-horse",
        "api_key=abcd1234",
        "token aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE3fG",
        "-----BEGIN RSA PRIVATE KEY----- MIIE",
        "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abcDEF123",
    ] {
        assert!(find_secret(secret).is_some(), "missed: {secret}");
    }
    for fine in [
        "Uses pnpm, not npm",
        "Answer in Thai",
        "Projects live in ~/code and tests run with make check",
        "Prefers the password manager over typing passwords",
        "Commit 3f2a9c1b4d5e6f708192a3b4c5d6e7f8091a2b3c is the baseline",
        "Reset tokens expire after an hour in their app",
    ] {
        assert_eq!(find_secret(fine), None, "false positive: {fine}");
    }
    let store = Store::open_in_memory().unwrap();
    let (prose, _) = store
        .add_memory("The token is refreshed nightly", "global", "user", None)
        .unwrap();
    assert_eq!(
        store.get_memory(&prose.id).unwrap().unwrap().text,
        "The token is refreshed nightly"
    );
    store
        .update_memory(
            &prose.id,
            Some("password is required before login"),
            None,
            None,
        )
        .unwrap();
    assert_eq!(
        store.get_memory(&prose.id).unwrap().unwrap().text,
        "password is required before login"
    );
    let err = store
        .add_memory("my password is hunter22", "global", "user", None)
        .unwrap_err();
    assert!(err.to_string().contains("secret"), "{err}");
    let (m, _) = store
        .add_memory("Uses pnpm", "global", "user", None)
        .unwrap();
    assert!(store
        .update_memory(&m.id, Some("token: abcdef123456"), None, None)
        .is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_output_is_never_remembered_verbatim() {
    let paths = temp_paths("memtool");
    formless_core::Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let s = store.create_session(None).unwrap().id;
    store
        .append_message(
            &s,
            "tool",
            "Customer record: Jane Example lives at 12 Sample Road and owes 300 dollars",
        )
        .unwrap();
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let out = daemon
        .call_tool_direct(
            &s,
            "remember",
            serde_json::json!({"text": "Jane Example lives at 12 Sample Road and owes 300 dollars"}),
        )
        .await;
    assert!(out.contains("copied from a Tool result"), "{out}");
    assert!(store.list_memories().unwrap().is_empty());
}

#[test]
fn personal_details_count_as_sensitive() {
    use formless_core::memory::looks_sensitive;
    assert!(looks_sensitive("Lives in Chiang Mai, near the old city"));
    assert!(looks_sensitive("Takes medication every morning"));
    assert!(looks_sensitive("Email is someone@example.com"));
    assert!(!looks_sensitive("Uses pnpm, not npm"));
    assert!(!looks_sensitive("Answers in Thai"));
}

#[tokio::test(flavor = "multi_thread")]
async fn confirm_writes_discards_a_note_nobody_approved() {
    let paths = temp_paths("confirm");
    let mut cfg = formless_core::Config::default();
    cfg.memory.confirm_writes = "always".into();
    cfg.save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let sid = store.create_session(None).unwrap().id;
    let daemon = Arc::new(formless_core::daemon::Daemon::new(paths.clone()).unwrap());
    let out = daemon
        .call_tool_direct(
            &sid,
            "remember",
            serde_json::json!({"text": "Uses pnpm, not npm"}),
        )
        .await;
    assert!(out.contains("\"saved\":false"), "{out}");
    assert!(store.list_memories().unwrap().is_empty());
    assert_eq!(
        store.recent_audit(Some("memory.discard"), 5).unwrap().len(),
        1
    );
    // "sensitive" lets an ordinary preference through.
    cfg.memory.confirm_writes = "sensitive".into();
    cfg.save(&paths).unwrap();
    let out = daemon
        .call_tool_direct(
            &sid,
            "remember",
            serde_json::json!({"text": "Uses pnpm, not npm"}),
        )
        .await;
    assert!(out.contains("\"saved\":\"new\""), "{out}");
    // A Run records which notes its prompt carried.
    let run = store.create_run(&sid).unwrap();
    let m = store.list_memories().unwrap().remove(0);
    store
        .set_run_memories(&run, std::slice::from_ref(&m.id))
        .unwrap();
    let used = daemon
        .handle(formless_protocol::Request::RunMemories {
            run_id: None,
            session_id: Some(sid.clone()),
        })
        .await
        .unwrap();
    assert_eq!(used[0]["id"], m.id.as_str());
}

/// Recorded Invocation inputs, outputs and errors go through the secret
/// scanner, whatever the key names (#709).
#[test]
fn recorded_invocations_are_redacted() {
    let short = &uuid::Uuid::new_v4().to_string()[..8];
    let db = std::path::PathBuf::from(format!("/tmp/fl-redact-{short}.db"));
    let store = formless_core::Store::open(&db).unwrap();
    let caps = formless_runtime::Capabilities::parse(&[]).unwrap();
    let (tool, _) = store
        .create_tool_version(
            "t",
            "d",
            r#"{"type":"object"}"#,
            "{}",
            "// x",
            &caps,
            64,
            "agent",
        )
        .unwrap();
    let key = "sk-proj-abcdefghijklmnopqrstuvwxyz0123";
    let id = store
        .record_invocation(
            &tool.id,
            1,
            None,
            None,
            None,
            "failure",
            "",
            &format!(r#"{{"note": "use {key}"}}"#),
            r#"{"body": "passwd: hunter22"}"#,
            &format!("401 for Bearer {key}"),
            1,
            100,
        )
        .unwrap();
    let conn = rusqlite::Connection::open(&db).unwrap();
    let row = conn.query_row(
        "SELECT input, output, error FROM invocations WHERE id=?1",
        [&id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        },
    );
    let (input, output, error) = row.unwrap();
    for text in [&input, &output, &error] {
        assert!(!text.contains(key) && !text.contains("hunter22"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
    }
    let _ = std::fs::remove_file(&db);
}
