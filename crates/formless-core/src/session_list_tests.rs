use super::*;

struct TempDirectory(std::path::PathBuf);

impl Drop for TempDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn paged_session_lists_keep_legacy_response_and_apply_filters() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let directory = TempDirectory(
        std::env::temp_dir().join(format!("formless-session-list-{}", uuid::Uuid::new_v4())),
    );
    let paths = Paths::from_dirs(directory.0.join("data"), directory.0.join("config")).unwrap();
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let ids = daemon
        .with_store(|store| {
            let alpha = store.create_session(Some("alpha fixture".into()))?;
            let beta = store.create_session(Some("beta fixture".into()))?;
            let archived = store.create_session(Some("beta archived".into()))?;
            store.set_session_archived(&archived.id, true)?;
            store.set_session_tags(&alpha.id, &["catalog-test".into()])?;
            Ok((alpha.id, beta.id, archived.id))
        })
        .unwrap();

    let legacy = daemon.handle(Request::ListSessions).await.unwrap();
    assert!(legacy.is_array(), "{legacy}");
    assert_eq!(legacy.as_array().unwrap().len(), 3);

    let first = daemon
        .handle(Request::ListSessionsPage {
            limit: Some(1),
            cursor: None,
            query: Some("fixture".into()),
            archived: Some(false),
        })
        .await
        .unwrap();
    let first: SessionListPage = serde_json::from_value(first).unwrap();
    assert_eq!(first.total, 2);
    assert_eq!(first.sessions.len(), 1);
    let cursor = first.next_cursor.clone().expect("second matching row");

    let second = daemon
        .handle(Request::ListSessionsPage {
            limit: Some(1),
            cursor: Some(cursor),
            query: Some("fixture".into()),
            archived: Some(false),
        })
        .await
        .unwrap();
    let second: SessionListPage = serde_json::from_value(second).unwrap();
    assert_eq!(second.total, 2);
    assert_eq!(second.sessions.len(), 1);
    assert!(first.sessions[0].id != second.sessions[0].id);
    assert!([&first.sessions[0].id, &second.sessions[0].id].contains(&&ids.0));
    assert!([&first.sessions[0].id, &second.sessions[0].id].contains(&&ids.1));

    for query in [&ids.0[..], "#catalog-test"] {
        let result = daemon
            .handle(Request::ListSessionsPage {
                limit: Some(1),
                cursor: None,
                query: Some(query.into()),
                archived: None,
            })
            .await
            .unwrap();
        assert_eq!(result["total"], 1);
        assert_eq!(result["sessions"][0]["id"], ids.0);
    }

    let archived = daemon
        .handle(Request::ListSessionsPage {
            limit: None,
            cursor: None,
            query: Some("beta".into()),
            archived: Some(true),
        })
        .await
        .unwrap();
    let archived: SessionListPage = serde_json::from_value(archived).unwrap();
    assert_eq!(archived.total, 1);
    assert_eq!(archived.sessions[0].id, ids.2);

    let status = daemon.handle(Request::Status).await.unwrap();
    assert_eq!(status["sessions"], 3);
}
