use super::*;

#[tokio::test]
async fn health_status_skips_resource_measurement_until_requested() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-status-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let daemon = std::sync::Arc::new(Daemon::new(paths).unwrap());
    daemon
        .with_store(|store| {
            assert_eq!(store.count_sessions()?, 0);
            assert_eq!(crate::artifacts::usage(store)?, (0, 0));
            let active = store.create_session(None)?;
            let deleted = store.create_session(None)?;
            store.save_artifact(Some(&active.id), "one", "", 4)?;
            store.save_artifact(Some(&deleted.id), "two", "", 9)?;
            assert!(store.soft_delete_session(&deleted.id)?);
            assert_eq!(store.count_sessions()?, 1);
            assert_eq!(crate::artifacts::usage(store)?, (2, 13));
            Ok(())
        })
        .unwrap();

    let sampled_process = std::cell::Cell::new(false);
    let status = daemon
        .status_response_with(false, |_| {
            sampled_process.set(true);
            serde_json::Value::Null
        })
        .unwrap();
    assert_eq!(status["sessions"], 1);
    assert!(status.get("resources").is_none());
    assert!(
        !sampled_process.get(),
        "health status must not sample process usage"
    );

    let status = daemon.handle(Request::Status).await.unwrap();
    assert_eq!(status["sessions"], 1);
    assert!(status.get("resources").is_none());

    let detailed = daemon.handle(Request::StatusResources).await.unwrap();
    assert_eq!(detailed["sessions"], 1);
    assert_eq!(detailed["resources"]["artifacts_bytes"], 13);
    assert!(detailed["resources"]["uptime_secs"].is_u64());
    assert!(detailed["resources"]["client_queues"].is_array());

    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}
