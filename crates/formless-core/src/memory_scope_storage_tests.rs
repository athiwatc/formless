use super::Store;
use rusqlite::params;

#[test]
fn scope_aliases_deduplicate_without_rewriting_legacy_rows() {
    let store = Store::open_in_memory().unwrap();
    let legacy_scope = "project:/formless-scope-fixture//team/./app/";
    store
        .conn
        .execute(
            "INSERT INTO memories(id,text,dedup_key,scope,author,session_id,enabled,created_at,updated_at)
             VALUES(?1,?2,?3,?4,'user',NULL,1,'t0','t0')",
            params!["legacy", "Uses pnpm", "uses pnpm", legacy_scope],
        )
        .unwrap();

    let (memory, created) = store
        .add_memory(
            "Uses pnpm",
            "project:/formless-scope-fixture/team/app",
            "user",
            None,
        )
        .unwrap();
    assert!(!created);
    assert_eq!(memory.id, "legacy");
    assert_eq!(memory.scope, "project:/formless-scope-fixture/team/app");

    let stored_scope: String = store
        .conn
        .query_row("SELECT scope FROM memories WHERE id='legacy'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(stored_scope, legacy_scope);
    assert_eq!(
        store.list_memories().unwrap()[0].scope,
        "project:/formless-scope-fixture/team/app"
    );

    let edited = store
        .update_memory("legacy", Some("Keeps examples short"), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(edited.text, "Keeps examples short");
    let stored_scope_after_edit: String = store
        .conn
        .query_row("SELECT scope FROM memories WHERE id='legacy'", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(stored_scope_after_edit, legacy_scope);

    let legacy_space_scope = "project:/formless scope fixture//team/./app/";
    store
        .conn
        .execute(
            "INSERT INTO memories(id,text,dedup_key,scope,author,session_id,enabled,created_at,updated_at)
             VALUES(?1,?2,?3,?4,'user',NULL,1,'t0','t0')",
            params![
                "legacy_space",
                "Uses stable defaults",
                "uses stable defaults",
                legacy_space_scope
            ],
        )
        .unwrap();
    let edited_legacy = store
        .update_memory("legacy_space", Some("Prefers stable defaults"), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        edited_legacy.scope,
        "project:/formless scope fixture/team/app"
    );
    let stored_legacy_scope: String = store
        .conn
        .query_row(
            "SELECT scope FROM memories WHERE id='legacy_space'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_legacy_scope, legacy_space_scope);
}

#[test]
fn memory_writes_reject_invalid_scope_labels() {
    let store = Store::open_in_memory().unwrap();
    assert!(store
        .add_memory("Uses pnpm", "project:relative/team", "user", None)
        .is_err());
    let (memory, _) = store
        .add_memory("Uses pnpm", "global", "user", None)
        .unwrap();
    assert!(store
        .update_memory(
            &memory.id,
            None,
            Some("project:/formless scope fixture/app"),
            None,
        )
        .is_err());
}
