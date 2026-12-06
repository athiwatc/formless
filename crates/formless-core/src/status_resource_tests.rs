use super::*;

#[tokio::test]
async fn status_keeps_resources_and_uses_aggregate_counts() {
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

    let status = daemon.handle(Request::Status).await.unwrap();
    assert_eq!(status["sessions"], 1);
    assert_eq!(status["attachment_limits"], json!(daemon.attachment_limits));
    assert_eq!(status["resources"]["artifacts_bytes"], 13);
    assert!(status["resources"]["uptime_secs"].is_u64());
    assert!(status["resources"]["client_queues"].is_array());

    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "current_thread")]
async fn cached_status_samples_are_shared_and_do_not_block_other_requests() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-status-cache-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let daemon = std::sync::Arc::new(Daemon::new(paths).unwrap());
    let samples = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let first = {
        let daemon = std::sync::Arc::clone(&daemon);
        let samples = std::sync::Arc::clone(&samples);
        tokio::spawn(async move {
            daemon
                .cached_resources_with(move || {
                    samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = started_tx.send(());
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    serde_json::json!({"sample": 1})
                })
                .await
        })
    };
    started_rx.await.unwrap();

    let ping = tokio::time::timeout(
        std::time::Duration::from_millis(75),
        daemon.handle(Request::Ping),
    )
    .await
    .expect("unrelated control requests must not wait for resource sampling")
    .unwrap();
    assert_eq!(ping["pong"], true);

    let (a, b, c, d) = tokio::join!(
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            }
        }),
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            }
        }),
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            }
        }),
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            }
        }),
    );
    let first = first.await.unwrap();
    for result in [&first, &a, &b, &c, &d] {
        assert_eq!(result["sample"], 1);
    }

    for _ in 0..4 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let samples = std::sync::Arc::clone(&samples);
        let result = daemon
            .cached_resources_with(move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            })
            .await;
        assert_eq!(result["sample"], 1);
    }
    assert_eq!(samples.load(std::sync::atomic::Ordering::SeqCst), 1);

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let (a, b, c, d) = tokio::join!(
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(250));
                serde_json::json!({"sample": 2})
            }
        }),
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            }
        }),
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            }
        }),
        daemon.cached_resources_with({
            let samples = std::sync::Arc::clone(&samples);
            move || {
                samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                serde_json::json!({"sample": 99})
            }
        }),
    );
    for result in [&a, &b, &c, &d] {
        assert_eq!(result["sample"], 2);
    }
    assert_eq!(samples.load(std::sync::atomic::Ordering::SeqCst), 2);

    let refreshed = daemon
        .cached_resources_with(|| panic!("fresh resource sample should be reused"))
        .await;
    assert_eq!(refreshed["sample"], 2);
    assert_eq!(samples.load(std::sync::atomic::Ordering::SeqCst), 2);

    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "current_thread")]
async fn expired_resource_waiter_does_not_reuse_its_sampler() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("fl-status-expired-{}", uuid::Uuid::new_v4()));
    let paths = Paths::from_dirs(root.join("d"), root.join("c")).unwrap();
    let daemon = std::sync::Arc::new(Daemon::new(paths).unwrap());
    let samples = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refresh_samples = std::sync::Arc::clone(&samples);
    let result = daemon
        .cached_resources_with_interval(std::time::Duration::ZERO, move || {
            refresh_samples.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(50));
            serde_json::json!({"sample": 1})
        })
        .await;

    assert_eq!(result["sample"], 1);
    assert_eq!(samples.load(std::sync::atomic::Ordering::SeqCst), 1);

    drop(daemon);
    let _ = std::fs::remove_dir_all(root);
}
