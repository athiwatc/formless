use super::*;

#[test]
fn module_recovery_rechecks_absence_and_version_in_the_writer() {
    let store = Store::open_in_memory().unwrap();
    let create = |code| {
        store
            .create_module_version("helper", "fixture", code, "user")
            .unwrap()
            .0
    };
    create("module.exports = 1;");
    let m = create("module.exports = 2;");
    let detail = |selector| store.module_detail_for(&m.id, selector).unwrap().unwrap();
    let summaries = detail(RegistryVersions::Summaries);
    assert!(summaries.versions.is_empty());
    assert!(!summaries.current_source_missing);
    assert!(serde_json::to_value(summaries)
        .unwrap()
        .get("current_source_missing")
        .is_none());

    store
        .conn
        .execute(
            "DELETE FROM module_versions WHERE module_id=?1 AND version=2",
            [&m.id],
        )
        .unwrap();
    let before = store.module_versions(&m.id).unwrap();
    for selection in [
        RegistryVersions::Current,
        RegistryVersions::Summaries,
        RegistryVersions::History,
        RegistryVersions::All,
    ] {
        let view = detail(selection);
        assert!(view.current_source_missing);
        assert_eq!(view.module.current_version, 2);
    }
    let historical = detail(RegistryVersions::Version(1));
    assert_eq!(historical.versions[0].code, "module.exports = 1;");
    assert!(!historical.current_source_missing);
    let expected = store.module_for_recovery(&m.id, 2).unwrap();
    let recover = |code| store.update_module_code(UserModuleEdit::Recover(&expected), code);
    let replacement = "module.exports = 3;";
    assert!(store
        .update_module_code(UserModuleEdit::Save(&m), replacement)
        .is_err());
    assert!(recover("  ").is_err());
    // A different absent current version is not the one the user reviewed.
    store
        .conn
        .execute("UPDATE modules SET current_version=3 WHERE id=?1", [&m.id])
        .unwrap();
    assert!(recover(replacement).is_err());
    store
        .conn
        .execute("UPDATE modules SET current_version=2 WHERE id=?1", [&m.id])
        .unwrap();
    assert_eq!(store.module_versions(&m.id).unwrap(), before);
    // The same version may also have reappeared during validation.
    store
        .conn
        .execute(
            "INSERT INTO module_versions(id,module_id,version,code,author,created_at)
         VALUES('restored',?1,2,'module.exports = 2;','user','fixture')",
            [&m.id],
        )
        .unwrap();
    assert!(recover(replacement).is_err());
    assert!(store
        .recent_audit(Some("module.recover"), 1)
        .unwrap()
        .is_empty());
    store
        .conn
        .execute(
            "DELETE FROM module_versions WHERE module_id=?1 AND version=2",
            [&m.id],
        )
        .unwrap();
    let (updated, version) = recover(replacement).unwrap();
    assert_eq!(version, 3);
    assert_eq!(updated.id, m.id);
    assert!(recover(replacement).is_err());
    let current = detail(RegistryVersions::History);
    assert!(!current.current_source_missing);
    assert_eq!(current.versions[0].code, replacement);
    assert_eq!(current.versions[0].author, "user");
    assert_eq!(
        current
            .version_summaries
            .iter()
            .map(|v| v.version)
            .collect::<Vec<_>>(),
        [1, 3]
    );
}

#[test]
fn module_recovery_refuses_a_reused_name_even_when_both_sources_are_missing() {
    let store = Store::open_in_memory().unwrap();
    let create = || {
        let (m, _) = store
            .create_module_version("helper", "fixture", "module.exports = 1;", "user")
            .unwrap();
        store
            .conn
            .execute("DELETE FROM module_versions WHERE module_id=?1", [&m.id])
            .unwrap();
        m
    };
    let first = create();
    let expected = store.module_for_recovery(&first.id, 1).unwrap();
    store
        .conn
        .execute(
            "UPDATE modules SET name='renamed', name_lower='renamed' WHERE id=?1",
            [&first.id],
        )
        .unwrap();
    let second = create();
    assert_ne!(first.id, second.id);
    assert!(store
        .update_module_code(UserModuleEdit::Recover(&expected), "module.exports = 2;")
        .is_err());
    assert!(store.module_versions(&first.id).unwrap().is_empty());
    assert!(store.module_versions(&second.id).unwrap().is_empty());
}

fn old_snapshot(store: &Store) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for info in store.list_modules()? {
        if !info.retired {
            if let Some((_, code)) = store.get_module_by_name(&info.name)? {
                out.push((info.name, code));
            }
        }
    }
    Ok(out)
}

#[test]
fn module_snapshot_matches_ordered_current_versions_and_retirement() {
    let store = Store::open_in_memory().unwrap();
    assert!(store.list_module_code().unwrap().is_empty());
    let before = store.modules_fingerprint().unwrap();
    let (z, _) = store
        .create_module_version("Zulu", "description", "old z", "agent")
        .unwrap();
    store
        .create_module_version("Zulu", "updated", "new z", "agent")
        .unwrap();
    let (retired, _) = store
        .create_module_version("retired", "description", "ignored", "agent")
        .unwrap();
    store
        .conn
        .execute("UPDATE modules SET retired=1 WHERE id=?1", [&retired.id])
        .unwrap();
    store
        .create_module_version("Alpha", "description", "alpha", "agent")
        .unwrap();
    store
        .create_module_version("ไทย", "คำอธิบาย", "日本語\nไทย", "agent")
        .unwrap();
    store
        .create_module_version("Éclair", "description", "unicode fold", "agent")
        .unwrap();
    let fingerprint = store.modules_fingerprint().unwrap();
    assert_ne!(before, fingerprint);
    let expected = old_snapshot(&store).unwrap();
    assert_eq!(
        expected,
        vec![
            ("Alpha".into(), "alpha".into()),
            ("Zulu".into(), "new z".into()),
            ("Éclair".into(), "unicode fold".into()),
            ("ไทย".into(), "日本語\nไทย".into())
        ]
    );
    assert_eq!(store.list_module_code().unwrap(), expected);
    assert_eq!(store.modules_fingerprint().unwrap(), fingerprint);
    store
        .conn
        .execute("UPDATE modules SET current_version=1 WHERE id=?1", [&z.id])
        .unwrap();
    assert_eq!(
        store.list_module_code().unwrap(),
        old_snapshot(&store).unwrap()
    );
    assert_eq!(store.list_module_code().unwrap()[1].1, "old z");
}

#[test]
fn module_snapshot_keeps_metadata_skip_and_id_conversion_errors() {
    for field in [
        "name",
        "description",
        "current_version",
        "retired",
        "created_at",
        "updated_at",
    ] {
        let store = Store::open_in_memory().unwrap();
        store
            .create_module_version("valid", "description", "valid code", "agent")
            .unwrap();
        let (bad, _) = store
            .create_module_version("bad", "description", "unused", "agent")
            .unwrap();
        store
            .conn
            .execute(
                &format!("UPDATE modules SET {field}=x'FF' WHERE id=?1"),
                [&bad.id],
            )
            .unwrap();
        // Even a missing version for skipped metadata must not become an error.
        store
            .conn
            .execute("DELETE FROM module_versions WHERE module_id=?1", [&bad.id])
            .unwrap();
        assert_eq!(
            store.list_module_code().unwrap(),
            old_snapshot(&store).unwrap(),
            "{field}"
        );
        assert_eq!(
            store.list_module_code().unwrap(),
            vec![("valid".into(), "valid code".into())]
        );
    }
    let store = Store::open_in_memory().unwrap();
    store.conn.execute("INSERT INTO modules(id,name,name_lower,created_at,updated_at) VALUES(x'FF','bad','bad','fixture','fixture')", []).unwrap();
    assert!(old_snapshot(&store).is_err());
    assert!(store.list_module_code().is_err());
}

#[test]
fn module_snapshot_keeps_missing_and_unreadable_current_code_as_errors() {
    let store = Store::open_in_memory().unwrap();
    let (m, _) = store
        .create_module_version("current", "description", "code", "agent")
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE module_versions SET code=x'FF' WHERE module_id=?1",
            [&m.id],
        )
        .unwrap();
    assert!(old_snapshot(&store).is_err());
    assert!(store.list_module_code().is_err());
    store
        .conn
        .execute("UPDATE modules SET retired=1 WHERE id=?1", [&m.id])
        .unwrap();
    assert!(store.list_module_code().unwrap().is_empty());
    store
        .conn
        .execute("DELETE FROM module_versions WHERE module_id=?1", [&m.id])
        .unwrap();
    assert!(store.list_module_code().unwrap().is_empty());
    store
        .conn
        .execute("UPDATE modules SET retired=0 WHERE id=?1", [&m.id])
        .unwrap();
    assert!(old_snapshot(&store)
        .unwrap_err()
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(|e| matches!(e, rusqlite::Error::QueryReturnedNoRows)));
    assert!(store
        .list_module_code()
        .unwrap_err()
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(|e| matches!(e, rusqlite::Error::QueryReturnedNoRows)));
}
