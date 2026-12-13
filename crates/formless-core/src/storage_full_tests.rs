use super::*;
use crate::Paths;
use std::path::PathBuf;

impl Store {
    /// Simulate SQLITE_FULL on a single class of inserts using only this
    /// disposable writer connection. No disk pressure or profile-wide quotas.
    pub(crate) fn fail_job_insert_for_test(&self, target: &str) -> Result<()> {
        use rusqlite::{ffi, functions::FunctionFlags};
        let on = match target {
            "sessions" | "routing_tasks" => target,
            "messages" => "messages WHEN NEW.role='user'",
            "audit" => "audit WHEN NEW.action='job.run_now'",
            _ => unreachable!(),
        };
        self.conn.create_scalar_function(
            "job_fixture_full",
            0,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
            |_| {
                Err::<i64, _>(rusqlite::Error::SqliteFailure(
                    ffi::Error::new(ffi::SQLITE_FULL),
                    None,
                ))
            },
        )?;
        self.conn.execute_batch(&format!(
            "CREATE TEMP TRIGGER job_fixture_insert BEFORE INSERT ON {on}
             BEGIN SELECT job_fixture_full(); END;"
        ))?;
        Ok(())
    }
}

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

#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[test]
fn sqlite_wal_quota_is_typed_before_rollback() {
    use rusqlite::ffi;
    use std::sync::atomic::{AtomicI32, Ordering};

    const CHILD: &str = "SQLITE_WAL_QUOTA_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        // SQLite's syscall table is process-wide. Keep other tests off the faulting VFS.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::storage_full_tests::sqlite_wal_quota_is_typed_before_rollback",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    static WAL_ERRNO: AtomicI32 = AtomicI32::new(0);
    unsafe extern "C" fn pwrite(
        fd: libc::c_int,
        buf: *const libc::c_void,
        count: libc::size_t,
        offset: libc::off_t,
    ) -> libc::ssize_t {
        let code = WAL_ERRNO.load(Ordering::Relaxed);
        if code != 0
            && std::fs::read_link(format!("/proc/self/fd/{fd}"))
                .is_ok_and(|path| path.as_os_str().as_encoded_bytes().ends_with(b"-wal"))
        {
            // SAFETY: errno is thread local and this callback is running on the SQLite caller.
            unsafe { *libc::__errno_location() = code };
            return -1;
        }
        // SAFETY: Forward SQLite's original syscall arguments unchanged.
        unsafe { libc::pwrite(fd, buf, count, offset) }
    }

    let directory = TestDirectory::new();
    let paths = Paths::from_dirs(directory.0.join("data"), directory.0.join("config")).unwrap();
    let file = paths.db_file();
    let daemon = crate::daemon::Daemon::new(paths).unwrap();

    // SAFETY: This test is isolated in a subprocess, and both syscall slots
    // have the signature of pwrite on 64-bit Linux.
    unsafe {
        let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
        assert!(!vfs.is_null());
        let set_syscall = (*vfs).xSetSystemCall.unwrap();
        let hook = std::mem::transmute::<
            unsafe extern "C" fn(
                libc::c_int,
                *const libc::c_void,
                libc::size_t,
                libc::off_t,
            ) -> libc::ssize_t,
            unsafe extern "C" fn(),
        >(pwrite);
        assert_eq!(
            set_syscall(vfs, c"pwrite".as_ptr(), Some(hook)),
            ffi::SQLITE_OK
        );
        assert_eq!(
            set_syscall(vfs, c"pwrite64".as_ptr(), Some(hook)),
            ffi::SQLITE_OK
        );
    }

    for (code, storage_full) in [(libc::EDQUOT, true), (libc::EIO, false)] {
        WAL_ERRNO.store(code, Ordering::Relaxed);
        for transaction in [true, false] {
            let error = daemon
                .with_store(|store| {
                    let write = |store: &Store| -> Result<()> {
                        store.conn.execute(
                            "INSERT INTO profile_metadata(key,value) VALUES('quota-test','uncommitted')",
                            [],
                        )?;
                        Ok(())
                    };
                    if transaction {
                        store.transaction(write)
                    } else {
                        write(store)
                    }
                })
                .unwrap_err();
            assert!(error.chain().any(|cause| matches!(
                cause.downcast_ref::<rusqlite::Error>(),
                Some(rusqlite::Error::SqliteFailure(failure, _))
                    if failure.extended_code == ffi::SQLITE_IOERR_WRITE
            )));
            assert_eq!(is_storage_full_error(&error), storage_full, "{error:#}");
        }
    }

    WAL_ERRNO.store(0, Ordering::Relaxed);
    drop(daemon);
    let reopened = Store::open(&file).unwrap();
    let rows: i64 = reopened
        .conn
        .query_row(
            "SELECT COUNT(*) FROM profile_metadata WHERE key='quota-test'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
    reopened.probe_write().unwrap();
    let integrity: String = reopened
        .conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
}

#[test]
fn migration_backup_preflight_refuses_insufficient_space_without_creating_a_backup() {
    let directory = TestDirectory::new();
    let file = directory.0.join("formless.db");
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA user_version=83;
         CREATE TABLE fixture (sentinel TEXT);
         INSERT INTO fixture VALUES ('before migration');",
    )
    .unwrap();
    let wal = directory.0.join("formless.db-wal");
    let original_db = std::fs::read(&file).unwrap();
    let original_wal = std::fs::read(&wal).unwrap();
    let required = migration_backup_bytes(&conn).unwrap();
    let short = required - 1;

    let error = backup_before_migration_with_probe(&conn, &file, 83, |_| Ok(short)).unwrap_err();
    assert!(error
        .to_string()
        .contains("insufficient space for a pre-migration backup"));
    assert!(error
        .to_string()
        .contains(&format!("{short} bytes available")));
    assert_eq!(std::fs::read(&file).unwrap(), original_db);
    assert_eq!(std::fs::read(&wal).unwrap(), original_wal);
    assert!(std::fs::read_dir(&directory.0).unwrap().all(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_none_or(|ext| ext != "bak")
    }));
}

#[test]
fn cleanup_and_storage_diagnostics_remain_available_after_backup_refusal() {
    let directory = TestDirectory::new();
    let paths = Paths::from_dirs(directory.0.join("data"), directory.0.join("config")).unwrap();
    let database = paths.db_file();
    let store = Store::open(&database).unwrap();

    let refusal =
        backup_before_migration_with_probe(&store.conn, &database, 83, |_| Ok(0)).unwrap_err();
    assert!(refusal.to_string().contains("insufficient space"));
    assert!(!crate::housekeeping::largest_consumers(&paths).is_empty());
    let cleanup =
        crate::housekeeping::gc(&paths, &store, &crate::config::Config::default(), true).unwrap();
    assert!(cleanup.is_object());
}
