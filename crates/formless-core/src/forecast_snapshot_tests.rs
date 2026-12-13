use super::*;
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> (Self, Paths) {
        let root = std::env::temp_dir().join(format!(
            "fl-forecast-snapshot-test-{}",
            uuid::Uuid::new_v4()
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&root).unwrap();
        let paths = Paths {
            data_dir: root.join("data"),
            config_dir: root.join("config"),
            profile: "snapshot-proof".into(),
        };
        (Self(root), paths)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// A sibling test can fork while MaintenanceGate holds its short-lived Shared
// descriptor. CLOEXEC releases that inherited descriptor at exec, not fork;
// its temporary lifetime can make the immediate Shared -> Exclusive freeze
// fail for an otherwise private profile. Match profile_lock's after-exec
// fixture pattern: create this profile only inside a single-test child. The
// only processes it spawns are the controlled External SQLite peers below.
#[derive(Clone, Copy)]
enum SnapshotCase {
    ClosedWal,
    Historical,
    HotRollback,
    ExternalWal,
    Owner,
    NativeExclusive,
    #[cfg(target_os = "macos")]
    AppleDefault,
}
impl SnapshotCase {
    fn name(self) -> &'static str {
        match self {
            Self::ClosedWal => "ClosedWal",
            Self::Historical => "Historical",
            Self::HotRollback => "HotRollback",
            Self::ExternalWal => "ExternalWal",
            Self::Owner => "Owner",
            Self::NativeExclusive => "NativeExclusive",
            #[cfg(target_os = "macos")]
            Self::AppleDefault => "AppleDefault",
        }
    }
}

struct IsolatedSnapshot {
    child: Child,
    output: Option<std::thread::JoinHandle<()>>,
}
impl Drop for IsolatedSnapshot {
    fn drop(&mut self) {
        // On any assertion failure, stop and reap the owned process before
        // joining its reader, so a failed containment deadline cannot hang.
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(output) = self.output.take() {
            let _ = output.join();
        }
    }
}

fn isolated_snapshot(case: SnapshotCase) {
    let marker = format!("FORECAST_SNAPSHOT_CASE_PASSED:{}", case.name());
    let passed = Arc::new(AtomicBool::new(false));
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "storage::forecast_snapshot::tests::isolated_snapshot_child_fixture",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("FORMLESS_PRIVATE_SNAPSHOT_CASE", case.name())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    // Own teardown before output extraction or thread creation can fail.
    let mut isolated = IsolatedSnapshot {
        child,
        output: None,
    };
    let stdout = isolated.child.stdout.take().unwrap();
    let seen = passed.clone();
    let output = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let line = line.expect("read isolated snapshot fixture output");
            if line.contains(&marker) {
                seen.store(true, Ordering::SeqCst);
            }
            eprintln!("{line}");
        }
    });
    isolated.output = Some(output);
    // Harness containment only. Keep every original External readiness,
    // release and exit deadline (10 seconds each) unchanged; do not preempt
    // their combined bound. No lock acquisition or immediate assertion retries.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = isolated.child.try_wait().unwrap() {
            assert!(
                status.success(),
                "isolated {} failed: {status}",
                case.name()
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "isolated {} exceeded its containment deadline",
            case.name()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    isolated.output.take().unwrap().join().unwrap();
    assert!(
        passed.load(Ordering::SeqCst),
        "the exact isolated snapshot case did not execute; a zero-test filter is not success"
    );
}

#[test]
#[ignore = "private after-exec fixture for exact snapshot freeze and release assertions"]
fn isolated_snapshot_child_fixture() {
    let case = std::env::var("FORMLESS_PRIVATE_SNAPSHOT_CASE")
        .expect("invoke through an isolated snapshot parent test");
    match case.as_str() {
        "ClosedWal" => closed_wal_assertions(),
        "Historical" => historical_assertions(),
        "HotRollback" => hot_rollback_assertions(),
        "ExternalWal" => external_wal_assertions(),
        "Owner" => owner_assertions(),
        "NativeExclusive" => native_exclusive_assertions(),
        #[cfg(target_os = "macos")]
        "AppleDefault" => apple_default_assertions(),
        _ => panic!("unknown private snapshot case: {case}"),
    }
    println!("FORECAST_SNAPSHOT_CASE_PASSED:{case}");
    std::io::stdout().flush().unwrap();
}

fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, path: &Path, result: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        let Ok(entries) = std::fs::read_dir(path) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                result.insert(path.strip_prefix(root).unwrap().to_path_buf(), None);
                walk(root, &path, result);
            } else {
                result.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    Some(std::fs::read(path).unwrap()),
                );
            }
        }
    }
    let mut result = BTreeMap::new();
    walk(root, root, &mut result);
    result
}

fn closed_wal(paths: &Paths) -> String {
    let store = Store::open(&paths.db_file()).unwrap();
    let id = store
        .create_session(Some("committed only in WAL".into()))
        .unwrap()
        .id;
    // This is genuine closed-WAL state, not a main-DB copy with a lost WAL.
    // Fixture-only SQLite setting leaves its committed WAL on final close.
    // SAFETY: store owns the live, exclusively accessed connection. This
    // db_config opcode takes an int followed by a writable int pointer.
    unsafe {
        let mut effective = 0;
        check(
            ffi::sqlite3_db_config(
                store.conn.handle(),
                ffi::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                1,
                &mut effective,
            ),
            "retain fixture WAL",
        )
        .unwrap();
        assert_eq!(effective, 1);
    }
    drop(store);
    assert!(
        std::fs::metadata(format!("{}-wal", paths.db_file().display()))
            .unwrap()
            .len()
            > 0
    );
    id
}

#[test]
fn missing_profile_stays_absent_without_a_reader_or_temporary_directory() {
    let (fixture, paths) = Fixture::new();
    let before = tree(&fixture.0);
    assert!(open(&paths).unwrap().is_none());
    assert_eq!(tree(&fixture.0), before);
    assert!(!paths.data_dir.exists() && !paths.config_dir.exists());
}

#[test]
fn closed_wal_is_included_and_every_source_byte_and_path_survives_reader_drop() {
    isolated_snapshot(SnapshotCase::ClosedWal);
}

fn closed_wal_assertions() {
    let (fixture, paths) = Fixture::new();
    let expected = closed_wal(&paths);
    let before = tree(&fixture.0);
    let reader = open(&paths).unwrap().unwrap();
    assert!(reader
        .list_sessions()
        .unwrap()
        .iter()
        .any(|s| s.id == expected));
    let private = reader._forecast_snapshot.as_ref().unwrap().0.clone();
    assert!(private.exists());
    assert_eq!(tree(&fixture.0), before);
    assert!(reader.conn.execute("DELETE FROM sessions", []).is_err());
    drop(reader);
    assert!(!private.exists());
    assert_eq!(tree(&fixture.0), before);
}

#[test]
fn old_schema_migrates_only_in_private_copy_without_creating_source_sidecars() {
    isolated_snapshot(SnapshotCase::Historical);
}

fn historical_assertions() {
    let (fixture, paths) = Fixture::new();
    std::fs::create_dir(&paths.data_dir).unwrap();
    let conn = crate::storage::schema_at(23).unwrap();
    conn.pragma_update(None, "user_version", 23).unwrap();
    conn.execute(
        "INSERT INTO sessions(id,name,created_at,updated_at) VALUES('old','Historical','','')",
        [],
    )
    .unwrap();
    conn.execute("VACUUM INTO ?1", [paths.db_file().to_str().unwrap()])
        .unwrap();
    drop(conn);
    let before = tree(&fixture.0);
    let reader = open(&paths).unwrap().unwrap();
    let version: i64 = reader
        .conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, crate::storage::SCHEMA_VERSION);
    assert_eq!(reader.list_sessions().unwrap()[0].id, "old");
    drop(reader);
    assert_eq!(tree(&fixture.0), before);
}

#[test]
fn possibly_hot_rollback_journal_refuses_without_recovery_or_source_changes() {
    isolated_snapshot(SnapshotCase::HotRollback);
}

fn hot_rollback_assertions() {
    let (fixture, paths) = Fixture::new();
    closed_wal(&paths);
    std::fs::write(
        format!("{}-journal", paths.db_file().display()),
        b"unproven rollback state",
    )
    .unwrap();
    let before = tree(&fixture.0);
    let error = match open(&paths) {
        Ok(_) => panic!("unproven rollback state admitted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("rollback journal"));
    assert_eq!(tree(&fixture.0), before);
}

struct External {
    child: Child,
    lines: mpsc::Receiver<String>,
}
impl External {
    fn spawn(file: &Path, mode: &str) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        if mode == "forced-proxy" {
            command.env("SQLITE_FORCE_PROXY_LOCKING", "1");
        }
        let mut child = command
            .args([
                "--ignored",
                "--exact",
                "storage::forecast_snapshot::tests::external_sqlite_fixture",
                "--nocapture",
            ])
            .env("FORMLESS_FORECAST_FIXTURE_DB", file)
            .env("FORMLESS_FORECAST_FIXTURE_MODE", mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                let _ = tx.send(line);
            }
        });
        Self { child, lines }
    }
    fn marker(&mut self, expected: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let line = self
                .lines
                .recv_timeout(remaining)
                .expect("owned SQLite fixture did not reach its gate");
            if line.contains(expected) {
                return;
            }
        }
    }
    fn release_and_finish(&mut self) {
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"release\n")
            .unwrap();
        self.marker("FORECAST_FIXTURE_DONE");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "owned fixture failed to exit"
            );
            std::thread::yield_now();
        }
    }
}
impl Drop for External {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn independently_held_wal_connection_refuses_without_touching_any_source_file() {
    isolated_snapshot(SnapshotCase::ExternalWal);
}

fn external_wal_assertions() {
    let (fixture, paths) = Fixture::new();
    closed_wal(&paths);
    let mut external = External::spawn(&paths.db_file(), "hold");
    external.marker("FORECAST_FIXTURE_READY");
    let before = tree(&fixture.0);
    let error = match open(&paths) {
        Ok(_) => panic!("active external SQLite reader was admitted"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains("cannot exclude SQLite writers"),
        "{error:#}"
    );
    assert_eq!(tree(&fixture.0), before);
    external.release_and_finish();
    assert!(
        open(&paths).unwrap().is_some(),
        "a refused acquisition releases all locks"
    );
}

#[test]
fn cooperating_owner_is_refused_without_a_profile_marker_or_source_write() {
    isolated_snapshot(SnapshotCase::Owner);
}

fn owner_assertions() {
    let (fixture, paths) = Fixture::new();
    closed_wal(&paths);
    let owner = ProfileLock::owner(&paths).unwrap();
    let before = tree(&fixture.0);
    assert!(open(&paths).is_err());
    assert_eq!(tree(&fixture.0), before);
    drop(owner);
    assert!(open(&paths).unwrap().is_some());
}

#[test]
fn an_unproven_default_vfs_is_refused_before_source_open() {
    let (fixture, paths) = Fixture::new();
    closed_wal(&paths);
    let before = tree(&fixture.0);
    let mut external = External::spawn(&paths.db_file(), "unproven-vfs");
    external.marker("FORECAST_FIXTURE_READY");
    external.release_and_finish();
    assert_eq!(tree(&fixture.0), before);
}

#[test]
fn native_exclusive_lock_excludes_independent_wal_append_checkpoint_and_reset() {
    isolated_snapshot(SnapshotCase::NativeExclusive);
}

fn native_exclusive_assertions() {
    let (fixture, paths) = Fixture::new();
    let expected = closed_wal(&paths);
    let before = tree(&fixture.0);
    let lock = NativeLock::acquire(&std::fs::canonicalize(paths.db_file()).unwrap()).unwrap();
    let mut external = External::spawn(&paths.db_file(), "attempt");
    external.marker("FORECAST_FIXTURE_READY");
    external.release_and_finish();
    // Do not read the main source through another descriptor while this
    // POSIX lock lives: closing that descriptor would release fcntl locks.
    let private = SnapshotDir::new().unwrap();
    lock.copy_main(&private.0.join("locked.db")).unwrap();
    drop(lock);
    assert_eq!(
        tree(&fixture.0),
        before,
        "failed checkpoint/reset/append creates no source sidecars or bytes"
    );
    let reader = open(&paths).unwrap().unwrap();
    assert!(reader
        .list_sessions()
        .unwrap()
        .iter()
        .any(|s| s.id == expected));
    drop(reader);
    assert_eq!(tree(&fixture.0), before);
}

// Used only in the unproven-VFS child process, which opens no connections
// against this registration and does not run other tests concurrently.
struct FixtureRegistration<'a> {
    custom: &'a mut ffi::sqlite3_vfs,
    original: *mut ffi::sqlite3_vfs,
}

impl Drop for FixtureRegistration<'_> {
    fn drop(&mut self) {
        // SAFETY: custom is still borrowed and the original built-in VFS is
        // still registered. Abort the child if cleanup fails rather than
        // letting SQLite retain a pointer to the expiring custom table.
        unsafe {
            if ffi::sqlite3_vfs_unregister(self.custom) != ffi::SQLITE_OK
                || ffi::sqlite3_vfs_register(self.original, 1) != ffi::SQLITE_OK
            {
                std::process::abort();
            }
        }
    }
}

#[test]
#[ignore = "private owned subprocess fixture; parent tests supply exact path and gates"]
fn external_sqlite_fixture() {
    let file = std::env::var_os("FORMLESS_FORECAST_FIXTURE_DB").expect("private fixture path");
    let mode = std::env::var("FORMLESS_FORECAST_FIXTURE_MODE").unwrap();
    #[cfg(target_os = "macos")]
    if mode == "forced-proxy" {
        let error = match NativeLock::acquire(Path::new(&file)) {
            Ok(_) => panic!("forced proxy admitted"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("proxy locking"), "{error}");
        println!("FORECAST_FIXTURE_READY");
        std::io::stdout().flush().unwrap();
        let mut command = String::new();
        BufReader::new(std::io::stdin())
            .read_line(&mut command)
            .unwrap();
        assert_eq!(command, "release\n");
        println!("FORECAST_FIXTURE_DONE");
        std::io::stdout().flush().unwrap();
        return;
    }
    if mode == "unproven-vfs" {
        // The marker distinguishes our intentional unwind from an assertion failure.
        struct TestUnwind;
        let original = {
            // SAFETY: initialization needs no arguments; a null name looks up
            // the registered default, which this private process keeps alive.
            unsafe {
                assert_eq!(ffi::sqlite3_initialize(), ffi::SQLITE_OK);
                ffi::sqlite3_vfs_find(std::ptr::null())
            }
        };
        assert!(!original.is_null());
        let unwind = std::panic::catch_unwind(|| {
            // SAFETY: original is this process's live default. Its callbacks
            // and app data stay valid; only the copy's name and link change.
            let mut custom = unsafe { *original };
            custom.zName = c"forecast-test-unproven".as_ptr();
            custom.pNext = std::ptr::null_mut();
            let registration = FixtureRegistration {
                custom: &mut custom,
                original,
            };
            // SAFETY: the guard borrows the stable table and unregisters it
            // before the table goes out of scope, including during unwinding.
            assert_eq!(
                unsafe { ffi::sqlite3_vfs_register(registration.custom, 1) },
                ffi::SQLITE_OK
            );
            let error = match NativeLock::acquire(Path::new(&file)) {
                Ok(_) => panic!("unproven VFS admitted"),
                Err(error) => error,
            };
            assert!(error.to_string().contains("unsupported/custom SQLite VFS"));
            std::panic::resume_unwind(Box::new(TestUnwind));
        })
        .unwrap_err();
        if !unwind.is::<TestUnwind>() {
            std::panic::resume_unwind(unwind);
        }
        // SAFETY: SQLite is initialized and both lookup names are null or
        // static C strings. Only compare the returned pointers.
        unsafe {
            assert!(ffi::sqlite3_vfs_find(c"forecast-test-unproven".as_ptr()).is_null());
            assert_eq!(ffi::sqlite3_vfs_find(std::ptr::null()), original);
        }
        println!("FORECAST_FIXTURE_READY");
        std::io::stdout().flush().unwrap();
        let mut command = String::new();
        BufReader::new(std::io::stdin())
            .read_line(&mut command)
            .unwrap();
        assert_eq!(command, "release\n");
        println!("FORECAST_FIXTURE_DONE");
        std::io::stdout().flush().unwrap();
        return;
    }
    let conn = rusqlite::Connection::open(PathBuf::from(file)).unwrap();
    conn.busy_timeout(Duration::ZERO).unwrap();
    if mode == "hold" {
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .unwrap();
        assert!(count > 0);
    } else {
        for sql in ["PRAGMA wal_checkpoint(TRUNCATE)","INSERT INTO sessions(id,name,created_at,updated_at) VALUES('not-admitted','Must not commit','','')"] {
                let error=conn.execute_batch(sql).unwrap_err();
                assert!(matches!(error,rusqlite::Error::SqliteFailure(ref inner,_) if matches!(inner.code,rusqlite::ErrorCode::DatabaseBusy|rusqlite::ErrorCode::DatabaseLocked)),"{error}");
            }
    }
    println!("FORECAST_FIXTURE_READY");
    std::io::stdout().flush().unwrap();
    let mut command = String::new();
    BufReader::new(std::io::stdin())
        .read_line(&mut command)
        .unwrap();
    assert_eq!(command, "release\n");
    drop(conn);
    println!("FORECAST_FIXTURE_DONE");
    std::io::stdout().flush().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn apple_default_vfs_uses_explicit_posix_without_source_or_global_changes() {
    isolated_snapshot(SnapshotCase::AppleDefault);
}

#[cfg(target_os = "macos")]
fn apple_default_assertions() {
    let (fixture, paths) = Fixture::new();
    let expected = closed_wal(&paths);
    let before = tree(&fixture.0);
    // SQLite emits its diagnostic compile-option array before Apple's implicit
    // locking-style default. Do not infer the actual finder from that report:
    // exercise the real default VFS and the explicit POSIX sibling instead.
    // SAFETY: closed_wal initialized SQLite; the built-in default and POSIX
    // sibling remain registered with valid C names through this private test.
    let default_before = unsafe {
        let default = ffi::sqlite3_vfs_find(std::ptr::null());
        assert!(!default.is_null());
        assert_eq!(CStr::from_ptr((*default).zName).to_bytes(), b"unix");
        let source = CString::new(
            std::fs::canonicalize(paths.db_file())
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
        let selected = macos::source_vfs(default, source.as_c_str()).unwrap();
        assert_eq!(CStr::from_ptr((*selected).zName).to_bytes(), b"unix-posix");
        assert_ne!(
            default, selected,
            "the source uses the explicit sibling, not the auto-selecting VFS"
        );
        // The bundled Apple registry binds these to different finder objects;
        // comparing public VFS metadata does not open the automatic source VFS.
        assert_ne!(
            (*default).pAppData,
            (*selected).pAppData,
            "actual finder objects differ"
        );
        assert_eq!(
            ffi::sqlite3_vfs_find(std::ptr::null()),
            default,
            "selection never changes the process default"
        );
        default
    };
    let reader = open(&paths).unwrap().unwrap();
    assert!(reader
        .list_sessions()
        .unwrap()
        .iter()
        .any(|s| s.id == expected));
    drop(reader);
    // SAFETY: a null name asks initialized SQLite for its current default;
    // comparison does not dereference either pointer.
    unsafe {
        assert_eq!(
            ffi::sqlite3_vfs_find(std::ptr::null()),
            default_before,
            "snapshot never changes the process default"
        );
    }
    assert_eq!(tree(&fixture.0), before);
}

#[cfg(target_os = "macos")]
#[test]
fn forced_proxy_preference_refuses_before_source_open_in_an_owned_process() {
    let (fixture, paths) = Fixture::new();
    closed_wal(&paths);
    let before = tree(&fixture.0);
    let mut external = External::spawn(&paths.db_file(), "forced-proxy");
    external.marker("FORECAST_FIXTURE_READY");
    external.release_and_finish();
    assert_eq!(tree(&fixture.0), before);
}
