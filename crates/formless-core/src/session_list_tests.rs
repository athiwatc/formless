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
    let instructions = format!("{}end of instructions", "ตอบเป็นภาษาไทย\n".repeat(256));
    let ids = daemon
        .with_store(|store| {
            let alpha = store.create_session(Some("alpha fixture Équipe".into()))?;
            store.set_session_instructions(&alpha.id, Some(&instructions))?;
            let beta = store.create_session(Some("beta fixture".into()))?;
            let archived = store.create_session(Some("beta archived".into()))?;
            store.set_session_archived(&archived.id, true)?;
            store.set_session_tags(&alpha.id, &["catalog-test".into(), "Číslo".into()])?;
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

    for query in [&ids.0[..], "#catalog-test", "Équipe", "équipe", "#ČÍSLO"] {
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
        assert_eq!(result["sessions"][0]["instructions"], instructions);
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

#[tokio::test]
async fn session_catalog_10k_first_page_over_ndjson() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let _env = crate::credential_env::EnvGuard::isolated();
    let directory = TempDirectory(
        std::env::temp_dir().join(format!("formless-catalog-{}", uuid::Uuid::new_v4())),
    );
    let paths = Paths::from_dirs(directory.0.join("data"), directory.0.join("config")).unwrap();
    Config::default().save(&paths).unwrap();
    let db = paths.db_file();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (
             SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 10000
         )
         INSERT INTO sessions(id, name, created_at, updated_at)
         SELECT 'session-' || n, 'fixture', '2026-01-01', '2026-01-01' FROM seq;",
        )
        .unwrap();

    let request = Request::ListSessionsPage {
        limit: None,
        cursor: None,
        query: None,
        archived: None,
    };
    assert!(needs_restart_notes(&request));
    let mut frame = serde_json::to_vec(&RequestEnvelope {
        id: 1,
        protocol: PROTOCOL_VERSION,
        request,
    })
    .unwrap();
    frame.push(b'\n');
    let (client, server) = tokio::io::duplex(64 * 1024);
    let connection = tokio::spawn(daemon.clone().handle_conn(server));
    let mut client = BufReader::new(client);
    let mut response = String::new();
    let started = std::time::Instant::now();
    client.get_mut().write_all(&frame).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.read_line(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    let elapsed = started.elapsed();
    let ServerMessage::Response {
        id: 1,
        ok: true,
        result: Some(result),
        ..
    } = serde_json::from_str(&response).unwrap()
    else {
        panic!("expected a successful page response");
    };
    let page: SessionListPage = serde_json::from_value(result).unwrap();
    assert_eq!(page.total, 10_000);
    assert_eq!(page.resume_id.as_deref(), Some("session-9999"));
    assert_eq!(page.sessions.len(), 200);
    assert!(page.next_cursor.is_some());
    assert!(response.len() < 1_000_000, "{} bytes", response.len());
    println!(
        "10k Sessions: first NDJSON page {elapsed:?}, {} bytes",
        response.len()
    );
    if !cfg!(debug_assertions) {
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "page took {elapsed:?}"
        );
    }
    drop(client);
    tokio::time::timeout(std::time::Duration::from_secs(10), connection)
        .await
        .unwrap()
        .unwrap();
}
