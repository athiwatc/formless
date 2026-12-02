//! Private cross-process lock fixture. No token contents or keychain access.
use super::*;
use std::process::{Child, Command, Stdio};
struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
struct Fixture(std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
#[ignore = "only spawned by the private refresh-lock cancellation test"]
fn held_lock_child() {
    let path =
        std::env::var_os("FORMLESS_PRIVATE_REFRESH_LOCK_FIXTURE").expect("private fixture path");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    file.lock().unwrap();
    println!("PRIVATE_REFRESH_LOCK_HELD");
    std::io::stdout().flush().unwrap();
    let mut byte = [0];
    std::io::stdin().read_exact(&mut byte).unwrap();
    drop(file);
}

#[test]
fn cancelled_refresh_lock_wait_has_no_detached_blocker_or_runtime_shutdown_wait() {
    use std::io::BufRead;
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-refresh-cancel-{}", uuid::Uuid::new_v4()));
    let fixture = Fixture(root.clone());
    let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let path = paths.config_dir.join(".refresh-private.lock");
    let mut child = OwnedChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "auth::refresh_lock_tests::held_lock_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FORMLESS_PRIVATE_REFRESH_LOCK_FIXTURE", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            if line.unwrap().contains("PRIVATE_REFRESH_LOCK_HELD") {
                let _ = ready_tx.send(());
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let worker_paths = paths.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(tokio::time::timeout(
                Duration::from_millis(60),
                refresh_file_lock(&worker_paths, "private")
            )
            .await
            .is_err())
        });
        // A detached spawn_blocking(File::lock) would make this drop wait
        // until the still-held external lock was released.
        drop(runtime);
        done_tx.send(()).unwrap();
    });
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("cancelled lock wait retained a blocking worker at runtime drop");
    worker.join().unwrap();
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "the fixture still holds the actual kernel lock"
    );
    child.0.stdin.take().unwrap().write_all(b"x").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    reader.join().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let owned = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(1), refresh_file_lock(&paths, "private"))
            .await
            .unwrap()
            .unwrap()
    });
    drop(owned);
    drop(runtime);
    drop(child);
    drop(fixture);
}

#[test]
fn named_secret_compare_and_save_share_stable_lock() {
    use std::io::BufRead;

    let env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-named-secret-lock-{}", uuid::Uuid::new_v4()));
    let fixture = Fixture(root.clone());
    #[cfg(target_os = "linux")]
    env.set("XDG_CACHE_HOME", root.join("os-cache"));
    let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let name = format!("mcp-oauth-test-{}", uuid::Uuid::new_v4());
    let current = serde_json::json!({"token": "current"});
    let rotated = serde_json::json!({"token": "rotated"});
    let replacement = serde_json::json!({"token": "replacement"});
    save_named_secret(&paths, &name, &current).unwrap();

    let lock_path = named_secret_lock_path(&paths, &name).unwrap();
    let cache_dir = directories::ProjectDirs::from("", "", "formless")
        .unwrap()
        .cache_dir()
        .to_path_buf();
    assert!(lock_path.starts_with(cache_dir));
    assert!(!lock_path.starts_with(&paths.data_dir));
    assert!(!lock_path.starts_with(&paths.config_dir));
    let other_paths = Paths {
        data_dir: root.join("other-data"),
        config_dir: root.join("other-config"),
        profile: paths.profile.clone(),
    };
    assert_eq!(
        named_secret_lock_path(&other_paths, &name).unwrap(),
        lock_path
    );
    let colliding_profile = paths.named("Credential-Locks").unwrap();
    assert_ne!(
        named_secret_lock_path(&colliding_profile, &name).unwrap(),
        lock_path
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let config_permissions = std::fs::metadata(&paths.config_dir).unwrap().permissions();
        let mut read_only = config_permissions.clone();
        read_only.set_mode(read_only.mode() & !0o222);
        std::fs::set_permissions(&paths.config_dir, read_only).unwrap();
        let lock = named_secret_lock(&paths, &name);
        std::fs::set_permissions(&paths.config_dir, config_permissions).unwrap();
        drop(lock.unwrap());
    }

    drop(named_secret_lock(&paths, &name).unwrap());
    assert!(paths.named("Credential-Locks").is_ok());
    assert!(!paths.data_dir.join("credential-locks").exists());
    let mut child = OwnedChild(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "auth::refresh_lock_tests::held_lock_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("FORMLESS_PRIVATE_REFRESH_LOCK_FIXTURE", &lock_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            if line.unwrap().contains("PRIVATE_REFRESH_LOCK_HELD") {
                let _ = ready_tx.send(());
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let compare_paths = paths.clone();
    let compare_name = name.clone();
    let compare_current = current.clone();
    let compare_rotated = rotated.clone();
    let (compare_started_tx, compare_started_rx) = std::sync::mpsc::channel();
    let (compare_done_tx, compare_done_rx) = std::sync::mpsc::channel();
    let compare = std::thread::spawn(move || {
        compare_started_tx.send(()).unwrap();
        compare_done_tx
            .send(compare_and_update_named_secret(
                &compare_paths,
                &compare_name,
                &compare_current,
                &compare_rotated,
            ))
            .unwrap();
    });
    compare_started_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(compare_done_rx
        .recv_timeout(Duration::from_millis(100))
        .is_err());

    let save_paths = paths.clone();
    let save_name = name.clone();
    let save_replacement = replacement.clone();
    let (save_started_tx, save_started_rx) = std::sync::mpsc::channel();
    let (save_done_tx, save_done_rx) = std::sync::mpsc::channel();
    let save = std::thread::spawn(move || {
        save_started_tx.send(()).unwrap();
        save_done_tx
            .send(save_named_secret(
                &save_paths,
                &save_name,
                &save_replacement,
            ))
            .unwrap();
    });
    save_started_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    assert!(save_done_rx
        .recv_timeout(Duration::from_millis(100))
        .is_err());

    child.0.stdin.take().unwrap().write_all(b"x").unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    reader.join().unwrap();
    compare_done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    save_done_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    compare.join().unwrap();
    save.join().unwrap();
    assert_eq!(load_named_secret(&paths, &name), Some(replacement));
    assert!(delete_named_secret(&paths, &name).is_empty());
    drop(child);
    drop(fixture);
}
