use super::*;
use crate::Paths;
use std::path::PathBuf;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("formless-storage-full-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sqlite_full_is_typed_and_tool_version_rolls_back_after_reopen() {
    let directory = TestDirectory::new();
    let file = directory.0.join("formless.db");
    let store = Store::open(&file).unwrap();
    let page_count: i64 = store
        .conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    store
        .conn
        .pragma_update(None, "max_page_count", page_count)
        .unwrap();
    let max_page_count: i64 = store
        .conn
        .query_row("PRAGMA max_page_count", [], |row| row.get(0))
        .unwrap();
    assert_eq!(max_page_count, page_count);

    let code = "x".repeat(1024 * 1024);
    let error = store
        .create_tool_version(
            "storage-full-test",
            "test",
            "{}",
            "{}",
            &code,
            &Capabilities::default(),
            256,
            "builtin",
        )
        .unwrap_err();
    assert!(
        error.downcast_ref::<StorageFullError>().is_some(),
        "{error:#}"
    );
    let tools: i64 = store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM tools WHERE name='storage-full-test'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tools, 0);
    drop(store);

    let reopened = Store::open(&file).unwrap();
    let integrity: String = reopened
        .conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let versions: i64 = reopened
        .conn
        .query_row(
            "SELECT COUNT(*) FROM tool_versions v JOIN tools t ON t.id=v.tool_id WHERE t.name='storage-full-test'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(versions, 0);
}

#[cfg(unix)]
#[test]
fn enospc_and_edquot_are_typed() {
    for code in [libc::ENOSPC, libc::EDQUOT] {
        let error = normalize_storage_error(std::io::Error::from_raw_os_error(code).into());
        assert!(
            error.downcast_ref::<StorageFullError>().is_some(),
            "{error:#}"
        );
    }
}

#[test]
fn migration_backup_preflight_refuses_insufficient_space_without_creating_a_backup() {
    let directory = TestDirectory::new();
    let file = directory.0.join("formless.db");
    std::fs::write(&file, vec![0; 8_192]).unwrap();
    let mut wal_name = file.as_os_str().to_os_string();
    wal_name.push("-wal");
    let wal = PathBuf::from(wal_name);
    std::fs::write(&wal, vec![0; 512]).unwrap();

    let error = preflight_migration_backup_space(&file, 8_703).unwrap_err();
    assert!(error.to_string().contains("migration refused"));
    assert!(error.to_string().contains("8703 bytes are free"));
    assert_eq!(
        std::fs::read_dir(&directory.0).unwrap().count(),
        2,
        "preflight must not create or skip the required backup"
    );
    assert!(preflight_migration_backup_space(&file, 8_704).is_ok());
}

#[test]
fn cleanup_and_storage_diagnostics_remain_available_after_backup_refusal() {
    let directory = TestDirectory::new();
    let paths = Paths::from_dirs(directory.0.join("data"), directory.0.join("config")).unwrap();
    let database = paths.db_file();
    let store = Store::open(&database).unwrap();

    let refusal = preflight_migration_backup_space(&database, 0).unwrap_err();
    assert!(refusal.to_string().contains("migration refused"));
    assert!(!crate::housekeeping::largest_consumers(&paths).is_empty());
    let cleanup =
        crate::housekeeping::gc(&paths, &store, &crate::config::Config::default(), true).unwrap();
    assert!(cleanup.is_object());
}
