//! Artifact retention (SPEC §9.6, §15).

use formless_core::artifacts::{gc, reconcile, remove_for_session, usage, Collected};
use formless_core::config::ArtifactsCfg;
use formless_core::daemon::Daemon;
use formless_core::{Config, Paths, Store};
use formless_runtime::Capabilities;
use serde_json::json;
use std::sync::Arc;

#[path = "support/env.rs"]
mod credential_env;

fn file(dir: &std::path::Path, name: &str, bytes: usize) -> String {
    let p = dir.join(name);
    std::fs::write(&p, vec![b'x'; bytes]).unwrap();
    p.to_string_lossy().into_owned()
}

struct EmitGateCleanup(std::path::PathBuf);

impl Drop for EmitGateCleanup {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, "continue");
    }
}

#[test]
fn retention_removes_old_then_oldest_over_the_cap_and_session_deletes_its_own() {
    let dir = std::env::temp_dir().join(format!("fl-art-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("db.sqlite")).unwrap();
    let s = store.create_session(None).unwrap();
    let owned = dir.join("artifacts");
    std::fs::create_dir_all(&owned).unwrap();

    let a = file(&owned, "a", 600_000);
    let b = file(&owned, "b", 600_000);
    let c = file(&owned, "c", 600_000);
    let mine = file(&owned, "mine", 10);
    for p in [&a, &b, &c] {
        store.save_artifact(None, p, "", 600_000).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    store.save_artifact(Some(&s.id), &mine, "", 10).unwrap();

    // Nothing is old; 1.8 MB over a 1 MB cap: the two oldest go.
    let cfg = ArtifactsCfg {
        max_total_mb: 1,
        max_age_days: 30,
    };
    assert_eq!(
        gc(&store, &cfg).unwrap(),
        Collected {
            files: 2,
            bytes: 1_200_000
        }
    );
    assert!(!std::path::Path::new(&a).exists() && !std::path::Path::new(&b).exists());
    assert!(std::path::Path::new(&c).exists());
    assert_eq!(usage(&store).unwrap(), (2, 600_010));
    assert_eq!(
        gc(&store, &cfg).unwrap(),
        Collected::default(),
        "now within caps"
    );

    // Deleting a Session takes its artifacts with it.
    remove_for_session(&store, &s.id).unwrap();
    assert!(!std::path::Path::new(&mine).exists());
    assert_eq!(usage(&store).unwrap(), (1, 600_000));

    // An artifact past max_age_days goes even when under the size cap.
    rusqlite::Connection::open(dir.join("db.sqlite"))
        .unwrap()
        .execute(
            "UPDATE artifacts SET created_at='2000-01-01T00:00:00+00:00' WHERE path=?1",
            [&c],
        )
        .unwrap();
    let roomy = ArtifactsCfg {
        max_total_mb: 1024,
        max_age_days: 30,
    };
    assert_eq!(gc(&store, &roomy).unwrap().files, 1);
    assert!(!std::path::Path::new(&c).exists());

    // max_age_days = 0 and max_total_mb = 0 disable the limits.
    let off = ArtifactsCfg {
        max_total_mb: 0,
        max_age_days: 0,
    };
    assert_eq!(gc(&store, &off).unwrap(), Collected::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_emit_survives_aged_reconcile_and_registers_complete_output() {
    let _env = credential_env::EnvGuard::isolated();
    let base = std::env::temp_dir().join(format!("fl-emit-daemon-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(base.join("data"), base.join("config")).unwrap();
    Config::default().save(&paths).unwrap();
    let store = Store::open(&paths.db_file()).unwrap();
    let session_id = store.create_session(None).unwrap().id;
    let gate = base.join("continue");
    let gate_cleanup = EmitGateCleanup(gate.clone());
    let gate_js = serde_json::to_string(gate.to_str().unwrap()).unwrap();
    let code = format!(
        "async function run() {{ emit('early '); let attempts = 0; while (!fs.exists({gate_js}) && attempts < 3000) {{ await sleep(10); attempts++; }} if (!fs.exists({gate_js})) throw new Error('test gate timeout'); emit('late'); return {{done:true}}; }}"
    );
    let capabilities = Capabilities::parse(&[format!("fs:read:{}", base.display())]).unwrap();
    store
        .create_tool_version(
            "emit_lifecycle",
            "emits while an invocation is active",
            r#"{"type":"object"}"#,
            r#"{"type":"object"}"#,
            &code,
            &capabilities,
            64,
            "test",
        )
        .unwrap();
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let invocation = {
        let daemon = daemon.clone();
        let session_id = session_id.clone();
        tokio::spawn(async move {
            daemon
                .call_tool_direct_outcome(&session_id, "emit_lifecycle", json!({}))
                .await
        })
    };
    let artifact_dir = paths.data_dir.join("artifacts");
    let emitting_dir = formless_core::artifacts::emitting_dir(&artifact_dir);
    let emitted_path = match tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if let Ok(entries) = std::fs::read_dir(&emitting_dir) {
                if let Some(path) = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .find(|path| path.is_file())
                {
                    break path;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    {
        Ok(path) => path,
        Err(_) => {
            invocation.abort();
            panic!("the invocation did not create its emitting file");
        }
    };
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&emitted_path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(
            std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 3600),
        ))
        .unwrap();

    let reconciled = reconcile(&store, &artifact_dir, std::time::Duration::ZERO).unwrap();

    assert_eq!(reconciled.orphan_files, 0);
    assert!(
        emitted_path.exists(),
        "active output survives regardless of age"
    );
    std::fs::write(&gate, "continue").unwrap();
    let (output, ok) = invocation.await.unwrap();
    assert!(ok, "{output}");
    assert!(output.contains("emitted_artifact"), "{output}");
    let rows = store.list_artifacts().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(std::fs::read_to_string(&rows[0].1).unwrap(), "early late");
    assert_eq!(rows[0].2, 10);

    drop(gate_cleanup);
    drop(daemon);
    drop(store);
    let _ = std::fs::remove_dir_all(base);
}
