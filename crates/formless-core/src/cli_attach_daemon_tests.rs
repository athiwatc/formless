use super::*;

struct Fixture(std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
#[tokio::test]
async fn applied_approval_reports_audit_failure_without_replaying_the_decision() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let fixture = Fixture(std::env::temp_dir().join(format!("cli-audit-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(fixture.0.join("d"), fixture.0.join("c")).unwrap();
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let conn = rusqlite::Connection::open(paths.db_file()).unwrap();
    conn.execute_batch("CREATE TRIGGER reject_cli_audit BEFORE INSERT ON audit WHEN NEW.action='approval.decision' BEGIN SELECT RAISE(FAIL,'private audit failure'); END").unwrap();
    let (tx, rx) = oneshot::channel();
    daemon
        .approvals
        .locked()
        .insert("private-pending".into(), tx);
    let request = || Request::ApprovalDecision {
        approval_id: "private-pending".into(),
        approved: true,
        scope: ApprovalScope::Once,
        paths: Default::default(),
        remember_denial: false,
    };
    let result = CLIENT
        .scope((42, "CLI".into()), daemon.handle(request()))
        .await
        .unwrap();
    assert_eq!(result["resolved"], true);
    assert_eq!(result["audit_recorded"], false);
    assert!(rx.await.unwrap().0);
    let repeated = CLIENT
        .scope((42, "CLI".into()), daemon.handle(request()))
        .await
        .unwrap();
    assert_eq!(repeated["resolved"], false);
    assert!(repeated["audit_recorded"].is_null());
}

#[tokio::test]
async fn run_feedback_is_durable_session_scoped_and_private_to_run_detail() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let fixture =
        Fixture(std::env::temp_dir().join(format!("fl-verdict-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(fixture.0.join("d"), fixture.0.join("c")).unwrap();
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
    let (sid, other, run) = daemon
        .with_store(|st| {
            let sid = st.create_session(None)?.id;
            let run = st.create_run(&sid)?;
            st.set_run_status(&run, "completed")?;
            Ok((sid, st.create_session(None)?.id, run))
        })
        .unwrap();
    let rate = |session: &str, rating: &str| Request::RateRun {
        session_id: session.into(),
        run_id: Some(run.clone()),
        rating: rating.into(),
        comment: Some("private verdict".into()),
    };
    assert!(daemon.handle(rate(&other, "bad")).await.is_err());
    daemon.handle(rate(&sid, "bad")).await.unwrap();
    daemon
        .handle(Request::SetStepLimit {
            session_id: sid.clone(),
            max_steps: Some(11),
        })
        .await
        .unwrap();
    let get = |id: &str| Request::GetSession { id: id.into() };
    let empty = daemon.handle(get(&other)).await.unwrap();
    assert!(empty["last_finished_run"].is_null() && empty["step_limit"].is_null());
    let rated = daemon.handle(get(&sid)).await.unwrap();
    assert_eq!(
        rated["last_finished_run"],
        json!({"run_id": run, "rating":"bad"})
    );
    assert_eq!(rated["step_limit"]["max_steps"], 11);
    assert!(rated["step_limit"]["run_id"].is_null());
    assert!(!rated.to_string().contains("private verdict"));
    drop(daemon);

    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let paused = daemon
        .with_store(|st| {
            let paused = st.create_run(&sid)?;
            st.set_run_status(&paused, "paused")?;
            Ok(paused)
        })
        .unwrap();
    let page = daemon
        .handle(Request::GetSessionPage {
            id: sid.clone(),
            after_seq: None,
            known_revision: None,
            before_seq: None,
            limit: Some(1),
        })
        .await
        .unwrap();
    assert_eq!(page["latest_run"]["run_id"], paused);
    assert_eq!(page["last_finished_run"], rated["last_finished_run"]);
    assert!(
        page["step_limit"].is_null(),
        "one-shot caps do not survive restart"
    );
    assert!(!page.to_string().contains("private verdict"));
    let detail = || Request::GetRun {
        run_id: run.clone(),
    };
    let info = daemon.handle(detail()).await.unwrap();
    assert_eq!(info["rating"], "bad");
    assert_eq!(info["rating_comment"], "private verdict");
    daemon.handle(rate(&sid, "")).await.unwrap();
    assert!(daemon.handle(detail()).await.unwrap()["rating_comment"].is_null());
    daemon.handle(rate(&sid, "good")).await.unwrap();
    daemon
        .with_store(|st| st.set_run_status(&paused, "abandoned"))
        .unwrap();
    let latest = daemon.handle(get(&sid)).await.unwrap();
    assert_eq!(
        latest["last_finished_run"],
        json!({"run_id":paused,"rating":""})
    );
    daemon
        .with_store(|st| st.soft_delete_session(&sid))
        .unwrap();
    assert!(daemon.handle(get(&sid)).await.is_err());
    assert!(daemon.handle(detail()).await.unwrap()["rating_comment"].is_null());
}
