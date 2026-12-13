use super::*;

struct Fixture(std::path::PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn branch_rpc_is_local_write_free_and_preserves_typed_failures() {
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "private-comparison-fixture");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    let root =
        Fixture(std::env::temp_dir().join(format!("fl-branch-rpc-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut cfg = Config::default();
    cfg.provider.base_url = format!("http://{}", listener.local_addr().unwrap());
    cfg.naming.enabled = false;
    cfg.skills.auto_create = false;
    cfg.tools.approval_summaries = false;
    cfg.save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let parent = daemon
        .with_store(|st| {
            let parent = st.create_session(Some("Parent".into()))?;
            st.append_message(&parent.id, "user", "copied prompt")?;
            st.append_message(&parent.id, "assistant", "original answer")?;
            Ok(parent)
        })
        .unwrap();
    let fork = daemon
        .handle(Request::ForkSession {
            id: parent.id.clone(),
            name: Some("Child".into()),
            up_to_seq: Some(1),
        })
        .await
        .unwrap();
    let child: SessionInfo = serde_json::from_value(fork).unwrap();
    assert_eq!(child.forked_from.as_deref(), Some(parent.id.as_str()));
    assert_eq!(child.fork_point_seq, Some(1));
    let before = daemon
        .with_reader(|st| {
            Ok((
                st.list_sessions()?,
                st.list_messages(&parent.id)?,
                st.list_messages(&child.id)?,
                st.usage_rows(None, None)?,
            ))
        })
        .unwrap();
    let value = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        daemon.handle(Request::CompareSessions {
            left: parent.id.clone(),
            right: child.id.clone(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let comparison: formless_protocol::SessionComparison = serde_json::from_value(value).unwrap();
    assert_eq!(
        comparison.common_ancestor.as_deref(),
        Some(parent.id.as_str())
    );
    let after = daemon
        .with_reader(|st| {
            Ok((
                st.list_sessions()?,
                st.list_messages(&parent.id)?,
                st.list_messages(&child.id)?,
                st.usage_rows(None, None)?,
            ))
        })
        .unwrap();
    assert_eq!(
        before, after,
        "pure comparison cannot create Runs, charges, notes or Sessions"
    );
    assert!(
        matches!(listener.accept(),Err(error) if error.kind()==std::io::ErrorKind::WouldBlock),
        "no provider connection is permitted"
    );
    let error = daemon
        .handle(Request::CompareSessions {
            left: "missing-session".into(),
            right: child.id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<RequestFailure>().unwrap().code,
        codes::NOT_FOUND
    );
    daemon
        .with_store(|st| st.append_message(&parent.id, "assistant", &"x".repeat(2 * 1024 * 1024)))
        .unwrap();
    let error = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        daemon.handle(Request::CompareSessions {
            left: parent.id,
            right: child.id,
        }),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(
        error.downcast_ref::<RequestFailure>().unwrap().code,
        codes::INVALID
    );
    assert!(error.to_string().contains("No partial diff was sent"));
}

#[test]
fn comparison_attribution_tracks_the_displayed_answer_after_the_fork_prompt() {
    let message = |seq, role: &str, content: &str, model: &str| formless_protocol::MessageInfo {
        id: format!("m{seq}"),
        session_id: "fork".into(),
        seq,
        role: role.into(),
        generated_by: None,
        content: content.into(),
        created_at: String::new(),
        meta: Some(
            serde_json::json!({"model":{"name":model,"via":"fallback","requested":"auto"}})
                .to_string(),
        ),
    };
    let messages = vec![
        message(1, "assistant", "ancestor answer", "ancestor-model"),
        message(3, "assistant", "displayed answer", "answer-model"),
        message(4, "assistant", "", "later-tool-call-model"),
    ];
    let (answer, served_model, _) = Daemon::comparison_answer(&messages, 2);
    assert_eq!(answer, "displayed answer");
    assert_eq!(served_model.unwrap().name, "answer-model");

    let (answer, served_model, _) = Daemon::comparison_answer(&messages[..1], 2);
    assert!(answer.is_empty());
    assert!(served_model.is_none());
}

#[tokio::test]
async fn compare_models_refuses_an_active_origin_run_without_creating_forks() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root =
        Fixture(std::env::temp_dir().join(format!("fl-active-compare-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    Config::default().save(&paths).unwrap();
    let daemon = Arc::new(Daemon::new(paths).unwrap());
    let session = daemon
        .with_store(|st| {
            let session = st.create_session(Some("Active".into()))?;
            st.append_message(&session.id, "user", "in-progress task")?;
            Ok(session)
        })
        .unwrap();
    let (steer_tx, _steer_rx) = mpsc::unbounded_channel();
    daemon.runs.locked().insert(
        session.id.clone(),
        RunCtl {
            run_id: "in-flight".into(),
            cancel: CancellationToken::new(),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            steer_tx,
            steering: Arc::new(Default::default()),
            retry: Arc::new(provider_retry_daemon::ProviderRetry::default()),
        },
    );

    let before = daemon
        .with_reader(|st| Ok((st.list_sessions()?, st.list_messages(&session.id)?)))
        .unwrap();
    let error = daemon
        .handle(Request::CompareModels {
            ack_notice: false,
            session_id: session.id.clone(),
            models: vec!["alpha".into(), "beta".into()],
            prompt: Some("compare now".into()),
        })
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<RequestFailure>().unwrap().code,
        codes::BUSY
    );
    assert!(error.to_string().contains("active Run"));
    let after = daemon
        .with_reader(|st| Ok((st.list_sessions()?, st.list_messages(&session.id)?)))
        .unwrap();
    assert_eq!(
        before, after,
        "a refused comparison creates no forks or messages"
    );
}

#[test]
fn comparison_context_stops_before_an_earlier_incomplete_turn() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(Some("Comparison".into())).unwrap();
    store
        .append_message(&session.id, "user", "completed prompt")
        .unwrap();
    let completed_answer = store
        .append_message(&session.id, "assistant", "completed answer")
        .unwrap();
    store
        .append_message(&session.id, "user", "unfinished prompt")
        .unwrap();
    store
        .append_message_meta(
            &session.id,
            "assistant",
            "unfinished tool-call batch",
            Some(
                serde_json::json!({"tool_calls":[
                    {"id":"earlier-missing","type":"function","function":{"name":"reader","arguments":"{}"}}
                ]})
                .to_string(),
            ),
        )
        .unwrap();
    store
        .append_message_meta(
            &session.id,
            "assistant",
            "later completed tool-call batch",
            Some(
                serde_json::json!({"tool_calls":[
                    {"id":"later-completed","type":"function","function":{"name":"reader","arguments":"{}"}}
                ]})
                .to_string(),
            ),
        )
        .unwrap();
    store
        .append_message_meta(
            &session.id,
            "tool",
            "later result",
            Some(serde_json::json!({"tool_call_id":"later-completed"}).to_string()),
        )
        .unwrap();
    store
        .append_message(&session.id, "assistant", "later answer")
        .unwrap();
    let latest_user = store
        .append_message(&session.id, "user", "latest user")
        .unwrap();

    let (snapshot_up_to, prompt) = store.model_comparison_context(&session.id).unwrap();
    assert_eq!(snapshot_up_to, completed_answer.seq);
    assert_eq!(prompt, Some((latest_user.seq, "latest user".to_owned())));
    assert!(latest_user.seq - 1 > snapshot_up_to);
}

#[test]
fn comparison_context_stops_before_an_output_truncated_assistant() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(Some("Comparison".into())).unwrap();
    store
        .append_message(&session.id, "user", "completed prompt")
        .unwrap();
    let completed_answer = store
        .append_message(&session.id, "assistant", "completed answer")
        .unwrap();
    store
        .append_message(&session.id, "user", "cut-off prompt")
        .unwrap();
    store
        .append_message_meta(
            &session.id,
            "assistant",
            "partial answer",
            Some(serde_json::json!({"truncated":true,"stop_reason":"max_tokens"}).to_string()),
        )
        .unwrap();
    let followup = store
        .append_message(&session.id, "user", "follow-up prompt")
        .unwrap();
    store
        .append_message(&session.id, "assistant", "follow-up answer")
        .unwrap();

    let (snapshot_up_to, prompt) = store.model_comparison_context(&session.id).unwrap();
    assert_eq!(snapshot_up_to, completed_answer.seq);
    assert_eq!(prompt, Some((followup.seq, "follow-up prompt".to_owned())));
}

#[test]
fn comparison_context_treats_generated_topic_kickoff_as_an_incomplete_turn() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(Some("Comparison".into())).unwrap();
    let kickoff = store
        .append_message_generated(
            &session.id,
            "user",
            "generated Topic kickoff",
            None,
            Some("topic_kickoff"),
        )
        .unwrap();
    let followup = store
        .append_message(&session.id, "user", "follow-up prompt")
        .unwrap();
    store
        .append_message(&session.id, "assistant", "follow-up answer")
        .unwrap();

    let (snapshot_up_to, prompt) = store.model_comparison_context(&session.id).unwrap();
    assert_eq!(snapshot_up_to, 0);
    assert!(snapshot_up_to < kickoff.seq);
    assert_eq!(prompt, Some((followup.seq, "follow-up prompt".to_owned())));
}

#[test]
fn comparison_context_preserves_confirmed_branch_summary_notes() {
    let store = Store::open_in_memory().unwrap();
    let session = store.create_session(Some("Comparison".into())).unwrap();
    store
        .append_message(&session.id, "user", "completed prompt")
        .unwrap();
    let completed_answer = store
        .append_message(&session.id, "assistant", "completed answer")
        .unwrap();
    let summary = store
        .append_message_meta(
            &session.id,
            "system-note",
            "confirmed branch summary",
            Some(
                serde_json::json!({
                    "tool_data":true,
                    "branch_summary":{"preview_id":"confirmed-preview"}
                })
                .to_string(),
            ),
        )
        .unwrap();
    let latest_user = store
        .append_message(&session.id, "user", "next prompt")
        .unwrap();

    let (snapshot_up_to, prompt) = store.model_comparison_context(&session.id).unwrap();
    assert_eq!(snapshot_up_to, summary.seq);
    assert!(snapshot_up_to > completed_answer.seq);
    assert_eq!(prompt, Some((latest_user.seq, "next prompt".to_owned())));
}

fn comparison_subscriber(tx: mpsc::Sender<ServerMessage>) -> Subscriber {
    Subscriber {
        conn: 1,
        tx: tx.into(),
        filter: Arc::new(StdMutex::new(EventFilter::default())),
        kick: CancellationToken::new(),
        gaps: BTreeMap::new(),
    }
}

fn admitted_comparison(store: &Store, ack_required: bool) -> (String, PendingComparison) {
    let origin = store.create_session(Some("Origin".into())).unwrap();
    let fork = || {
        let session = store.fork_session(&origin.id, None, None).unwrap().unwrap();
        let prompt = store
            .append_message(&session.id, "user", "adoptedprompt")
            .unwrap();
        let run = store.create_run(&session.id).unwrap();
        (session, prompt, run)
    };
    let (first, mut prompt1, run1) = fork();
    let (second, mut prompt2, run2) = fork();
    let id = format!("cmp1:{run1}.{run2}");
    let members = json!([
        {"session_id":first.id,"run_id":run1,"model":"alpha"},
        {"session_id":second.id,"run_id":run2,"model":"beta"}
    ]);
    for (session, prompt, run) in [
        (&first, &mut prompt1, &run1),
        (&second, &mut prompt2, &run2),
    ] {
        store.mark_comparison_fork(&session.id, &id).unwrap();
        let mut receipt = json!({
            "comparison_id":id, "origin":origin.id, "run_id":run,"forks":members,
            "result":null,"notice_pending":true
        });
        if ack_required {
            receipt["notice_ack"] = json!(true);
        }
        store.record_comparison_prompt(prompt, &receipt).unwrap();
    }
    let forks = [
        (first, prompt1, run1, "alpha"),
        (second, prompt2, run2, "beta"),
    ]
    .into_iter()
    .map(|(session, prompt, run, model)| ComparedRun {
        run_id: run,
        session_id: session.id,
        model: model.into(),
        prompt_seq: prompt.seq,
        settled: false,
        retry: None,
    })
    .collect();
    (
        id,
        PendingComparison {
            origin: origin.id,
            forks,
            ack_required,
        },
    )
}

#[test]
fn comparison_recovery_adopts_surviving_fork_and_claims_one_notice() {
    let store = Store::open_in_memory().unwrap();
    let (id, comparison) = admitted_comparison(&store, false);
    let first = &comparison.forks[0];
    let second = &comparison.forks[1];

    store
        .set_session_tags(&first.session_id, &["edited".into()])
        .unwrap();
    assert!(store.is_comparison_fork(&first.session_id).unwrap());
    let ordinary = store
        .fork_session(&comparison.origin, None, None)
        .unwrap()
        .unwrap();
    store
        .set_session_tags(&ordinary.id, &[format!("comparison:{id}")])
        .unwrap();
    assert!(!store.is_comparison_fork(&ordinary.id).unwrap());
    assert!(store
        .search_sessions("adoptedprompt", 5)
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .search_sessions("in:comparisons adoptedprompt", 5)
            .unwrap()
            .len(),
        2
    );

    // A crash between Run completion and publication must recover only the
    // comparison answer, not follow-up messages in that same fork.
    store
        .append_message(&first.session_id, "assistant", "first answer")
        .unwrap();
    store.set_run_status(&first.run_id, "completed").unwrap();
    store
        .append_message(&first.session_id, "assistant", "later answer")
        .unwrap();
    assert!(store.delete_session(&comparison.origin).unwrap());
    assert_eq!(store.mark_orphan_runs_interrupted().unwrap(), 1);
    let pending = store.recover_comparison_notices().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.get(&id), Some(&(first.session_id.clone(), false)));
    let group = store.comparison_group(&id).unwrap().unwrap();
    let Event::ComparisonReady {
        session_id,
        comparison_id,
        results,
        ack_required: false,
        error: None,
    } = Daemon::comparison_event(&first.session_id, &id, group, false).unwrap()
    else {
        panic!("missing recovered comparison")
    };
    assert_eq!(session_id, first.session_id);
    assert_eq!(comparison_id, id);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].answer, "first answer");
    assert_eq!(results[0].status, "completed");
    assert_eq!(results[1].status, "interrupted");
    assert!(results[1].answer.is_empty());

    // Pending notices remain recoverable until consumed, even if the
    // initially elected successor has been deleted in the meantime.
    assert!(store.delete_session(&first.session_id).unwrap());
    assert_eq!(
        store.recover_comparison_notices().unwrap().get(&id),
        Some(&(second.session_id.clone(), false))
    );
    let group = store.comparison_group(&id).unwrap().unwrap();
    assert_eq!(group["forks"][0]["run_status"], "unavailable");
    let event = Daemon::comparison_event(&second.session_id, &id, group, false).unwrap();
    let (tx, rx) = mpsc::channel::<ServerMessage>(1);
    let subs: Subs = Arc::new(StdMutex::new(vec![comparison_subscriber(tx)]));
    drop(rx); // disconnect between selecting the subscriber and trying to enqueue
    assert!(!store
        .dispatch_comparison_notice(&id, || try_send_all(&subs, event.clone()))
        .unwrap());
    assert_eq!(
        store.recover_comparison_notices().unwrap().get(&id),
        Some(&(second.session_id.clone(), false))
    );
    let (tx, mut rx) = mpsc::channel(1);
    subs.locked().push(comparison_subscriber(tx));
    assert!(store
        .dispatch_comparison_notice(&id, || try_send_all(&subs, event))
        .unwrap());
    assert!(
        matches!(rx.try_recv(), Ok(ServerMessage::Event(Event::ComparisonReady {comparison_id, ..})) if comparison_id==id)
    );
    assert!(store
        .dispatch_comparison_notice(&id, || panic!("duplicate announcement"))
        .unwrap());
    assert!(store.recover_comparison_notices().unwrap().is_empty());
}

#[tokio::test]
async fn comparison_recovery_retries_failed_receipt_and_rejected_handoff_before_notifying() {
    let _env = crate::credential_env::EnvGuard::isolated();
    let root =
        Fixture(std::env::temp_dir().join(format!("fl-compare-retry-{}", uuid::Uuid::new_v4())));
    let paths = Paths::from_dirs(root.0.join("data"), root.0.join("config")).unwrap();
    Config::default().save(&paths).unwrap();
    let db = paths.db_file();
    let daemon = Daemon::new(paths).unwrap();
    let (id, comparison) = daemon
        .with_store(|st| Ok(admitted_comparison(st, false)))
        .unwrap();
    let first = &comparison.forks[0];
    let run1 = first.run_id.clone();
    let first_id = first.session_id.clone();
    let run2 = comparison.forks[1].run_id.clone();
    daemon
        .with_store(|st| {
            st.append_message(&first_id, "assistant", "frozen answer")?;
            st.set_run_status(&run1, "completed")?;
            st.set_run_status(&run2, "paused")
        })
        .unwrap();
    daemon.comparisons.locked().insert(id.clone(), comparison);
    let (tx, mut rx) = mpsc::channel(1);
    daemon.subs.locked().push(comparison_subscriber(tx.clone()));

    // Keep just the first fork's receipt unavailable through both finishes.
    let db = rusqlite::Connection::open(db).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER block_receipt BEFORE UPDATE OF meta ON messages
         WHEN json_extract(NEW.meta,'$.comparison.run_id')='{run1}'
         BEGIN SELECT RAISE(ABORT, 'receipt unavailable'); END;"
    ))
    .unwrap();
    daemon.comparison_run_ended(&run1, "completed");
    daemon
        .with_store(|st| {
            st.append_message(&first_id, "assistant", "a later turn")?;
            Ok(())
        })
        .unwrap();
    daemon.comparison_run_ended(&run2, "paused");
    let group = daemon
        .with_reader(|st| st.comparison_group(&id))
        .unwrap()
        .unwrap();
    assert!(group["forks"][0]["result"].is_null());
    assert!(Daemon::comparison_event(&first_id, &id, group, false).is_err());
    assert!(daemon.comparison_notices.locked()[&id].retries[0]
        .result
        .answer
        .is_empty());
    assert!(
        rx.try_recv().is_err(),
        "do not announce a completed, empty answer"
    );

    // The receipt can now be saved, but this client stopped reading.
    db.execute_batch("DROP TRIGGER block_receipt").unwrap();
    tx.try_send(ServerMessage::Event(Event::Note {
        session_id: None,
        text: "queued".into(),
    }))
    .unwrap();
    daemon.deliver_comparison_notices();
    assert!(daemon.subs.locked().is_empty());
    assert!(daemon.comparison_notices.locked().contains_key(&id));
    let group = daemon
        .with_reader(|st| st.comparison_group(&id))
        .unwrap()
        .unwrap();
    assert_eq!(group["forks"][0]["result"]["answer"], "frozen answer");

    let (tx, mut receiver) = mpsc::channel(2);
    daemon.subs.locked().push(comparison_subscriber(tx));
    daemon.deliver_comparison_notices();
    daemon.deliver_comparison_notices();
    let ServerMessage::Event(Event::ComparisonReady {
        comparison_id,
        results,
        ..
    }) = receiver.try_recv().unwrap()
    else {
        panic!("missing comparison result")
    };
    assert_eq!(comparison_id, id);
    assert_eq!(results[0].answer, "frozen answer");
    assert_eq!(results[0].status, "completed");
    assert_eq!(results[1].status, "paused");
    assert!(
        receiver.try_recv().is_err(),
        "one notice per accepted group"
    );
    assert!(daemon.comparison_notices.locked().is_empty());
    assert!(daemon
        .with_store(|st| st.recover_comparison_notices())
        .unwrap()
        .is_empty());
}

#[test]
fn comparison_ack_survives_disconnect_after_enqueue_and_restart_before_commit() {
    let root =
        Fixture(std::env::temp_dir().join(format!("fl-compare-ack-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir_all(&root.0).unwrap();
    let path = root.0.join("comparison.db");
    let store = Store::open(&path).unwrap();
    let (id, comparison) = admitted_comparison(&store, true);
    let origin = comparison.origin;
    let first = &comparison.forks[0];
    store
        .append_message(&first.session_id, "assistant", "frozen answer")
        .unwrap();
    store.set_run_status(&first.run_id, "completed").unwrap();
    store
        .set_run_status(&comparison.forks[1].run_id, "paused")
        .unwrap();
    let recover = |store: &Store| {
        let mut pending = store.recover_comparison_notices().unwrap();
        let (target, ack_required) = pending.remove(&id).unwrap();
        assert_eq!(target, origin);
        assert!(ack_required && pending.is_empty());
        let group = store.comparison_group(&id).unwrap().unwrap();
        let event = Daemon::comparison_event(&target, &id, group, ack_required).unwrap();
        let notice = ComparisonNotice::recovered(target, ack_required);
        (StdMutex::new(BTreeMap::from([(id.clone(), notice)])), event)
    };
    let acknowledge = |pending: &ComparisonNotices, store: &Store, conn| {
        let Some(ack) = ComparisonAck::new(pending, &id, conn) else {
            return Ok(false);
        };
        ack.commit(store, false)
    };
    let (pending, event) = recover(&store);
    let subscribe = |conn, session: &str| {
        let (tx, rx) = mpsc::channel(2);
        let mut sub = comparison_subscriber(tx);
        sub.conn = conn;
        let mut filter = sub.filter.locked();
        assert!(
            !filter.watch_comparison_notices(session),
            "passive global feed"
        );
        filter.sessions = Some(HashSet::from([session.to_owned()]));
        assert!(!filter.watch_comparison_notices("stale"));
        filter.transcript_attempts = true;
        assert!(
            !filter.watch_comparison_notices(session),
            "transcript-only feed"
        );
        filter.transcript_attempts = false;
        assert!(filter.watch_comparison_notices(session));
        drop(filter);
        (sub, rx)
    };
    let (tx, mut legacy) = mpsc::channel(2);
    let (wrong, mut wrong_rx) = subscribe(2, "other");
    let (first_client, lost) = subscribe(3, &origin);
    let (second_client, mut second_rx) = subscribe(4, &origin);
    let subs: Subs = Arc::new(StdMutex::new(vec![
        comparison_subscriber(tx),
        wrong,
        first_client,
        second_client,
    ]));
    ComparisonNotice::offer(&pending, &subs, &id, event.clone());
    ComparisonNotice::offer(&pending, &subs, &id, event.clone());
    assert_eq!(
        lost.len(),
        1,
        "a reconnect race cannot duplicate an outstanding offer"
    );
    assert!(
        wrong_rx.try_recv().is_err() && legacy.try_recv().is_err() && second_rx.try_recv().is_err()
    );
    assert!(!acknowledge(&pending, &store, 4).unwrap());
    assert!(ComparisonNotice::ready(&pending, &subs).is_empty());
    // The writer accepted the frame, but the client never read it.
    // Leave the reader registered: a half-closed connection cannot starve
    // a fresh subscriber. Its delayed teardown cannot revoke the new lease.
    drop(lost);
    assert!(ComparisonNotice::ready(&pending, &subs).contains_key(&id));
    ComparisonNotice::offer(&pending, &subs, &id, event.clone());
    assert!(!ComparisonNotice::release(&pending, 3));
    assert!(!acknowledge(&pending, &store, 3).unwrap());
    let received = second_rx.try_recv().unwrap();
    assert!(
        matches!(&received, ServerMessage::Event(Event::ComparisonReady {
        comparison_id, results, ack_required: true, error: None, ..
    }) if comparison_id == &id && results[0].answer == "frozen answer" && results[1].status == "paused")
    );

    // Force failure at COMMIT, not before enqueue or during a receipt write.
    // Both sibling updates have run when the deferred constraint is checked.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE missing_parent(id INTEGER PRIMARY KEY);
         CREATE TABLE defer_ack(id INTEGER REFERENCES missing_parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER block_ack AFTER UPDATE OF meta ON messages
         WHEN json_extract(OLD.meta,'$.comparison.notice_pending')=1
            AND json_extract(NEW.meta,'$.comparison.notice_pending') IS NULL
         BEGIN INSERT INTO defer_ack VALUES (1); END;").unwrap();
    let failure = acknowledge(&pending, &store, 4).unwrap_err();
    assert!(failure.to_string().contains("FOREIGN KEY"), "{failure:#}");
    assert!(ComparisonAck::new(&pending, &id, 4).is_some());
    let still_pending: i64 = db.query_row(
        "SELECT count(*) FROM messages WHERE json_extract(meta,'$.comparison.notice_pending')=1",
        [],
        |r| r.get(0),
    ).unwrap();
    assert_eq!(still_pending, 2);
    db.execute_batch("DROP TRIGGER block_ack").unwrap();
    drop((store, db, pending, subs));
    let store = Store::open(&path).unwrap();
    let (pending, replay) = recover(&store);
    let (client, mut rx) = subscribe(5, &origin);
    let subs: Subs = Arc::new(StdMutex::new(vec![client]));
    ComparisonNotice::offer(&pending, &subs, &id, replay);
    assert_eq!(
        serde_json::to_value(rx.try_recv().unwrap()).unwrap(),
        serde_json::to_value(&received).unwrap()
    );
    // Changing Session before ACK releases the old lease even while the
    // queue stays open. A new Watch on the same connection may re-offer it.
    assert!(ComparisonNotice::release(&pending, 5));
    assert!(!acknowledge(&pending, &store, 5).unwrap());
    ComparisonNotice::offer(&pending, &subs, &id, event.clone());
    assert_eq!(
        serde_json::to_value(rx.try_recv().unwrap()).unwrap(),
        serde_json::to_value(&received).unwrap()
    );
    assert!(acknowledge(&pending, &store, 5).unwrap());
    assert!(!acknowledge(&pending, &store, 5).unwrap());
    ComparisonNotice::offer(&pending, &subs, &id, event);
    assert!(
        rx.try_recv().is_err(),
        "a stale snapshot cannot resurrect an ACKed notice"
    );
    drop(store);
    let store = Store::open(&path).unwrap();
    assert!(store.recover_comparison_notices().unwrap().is_empty());
    let group = store.comparison_group(&id).unwrap().unwrap();
    assert_eq!(group["forks"][0]["result"]["answer"], "frozen answer");
    let receipt = store.comparison_fork(&first.run_id).unwrap().unwrap();
    assert!(receipt.get("notice_ack").is_none() && receipt.get("notice_pending").is_none());
}

#[test]
fn comparison_selections_name_an_invalid_role_and_local_alternatives() {
    let store = Store::open_in_memory().unwrap();
    let mut config = Config::default();
    config.provider.model = "beta".into();
    let models = ["alpha".to_owned(), "role:missing".to_owned()];
    let error = Daemon::comparison_selections(&store, &config, &models)
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("role:missing") && error.contains("alpha") && error.contains("beta"),
        "{error}"
    );
    assert!(store.list_sessions().unwrap().is_empty());
}

#[test]
fn comparison_selections_reject_duplicate_targets_before_provider_contact() {
    let store = Store::open_in_memory().unwrap();
    let mut config = Config::default();
    config
        .provider
        .aliases
        .insert("fast".into(), "alpha".into());
    config
        .provider
        .aliases
        .insert("quick".into(), "fast".into());
    config
        .providers
        .insert("other".into(), config.provider.clone());
    for (role, provider) in [("local", ""), ("remote", "other")] {
        config.roles.insert(
            role.into(),
            crate::config::RoleCfg {
                provider: Some(provider.into()),
                model: "fast".into(),
                ..Default::default()
            },
        );
    }
    for (left, right) in [
        ("fast", "alpha"),
        ("alpha", "alpha"),
        ("QUICK", "fast"),
        ("role:local", "alpha"),
    ] {
        let error = Daemon::comparison_selections(
            &store,
            &config,
            &["beta".into(), left.into(), right.into()],
        )
        .err()
        .expect("identical provider and model");
        assert_eq!(
            error.downcast_ref::<RequestFailure>().unwrap().code,
            codes::INVALID
        );
        let detail = error.to_string();
        assert!(
            detail.contains(left)
                && detail.contains(right)
                && detail.contains("alpha")
                && detail.contains("default"),
            "{detail}"
        );
    }
    // A different configured provider is a different comparison target.
    // An auto route has no concrete model until atomic admission.
    let targets = Daemon::comparison_selections(
        &store,
        &config,
        &["alpha".into(), "role:remote".into(), "auto".into()],
    )
    .unwrap();
    assert_eq!(targets[0].model, targets[1].model);
    assert_ne!(targets[0].provider, targets[1].provider);
    assert_eq!(targets[2].model, "auto");
}

struct AckFixture {
    store: StdMutex<Store>,
    writes: std::cell::Cell<u32>,
    db: rusqlite::Connection,
    id: String,
    origin: String,
    pending: ComparisonNotices,
    subs: Subs,
    event: Event,
    root: Fixture,
}

impl AckFixture {
    fn new() -> Self {
        let root =
            Fixture(std::env::temp_dir().join(format!("fl-ack-busy-{}", uuid::Uuid::new_v4())));
        std::fs::create_dir_all(&root.0).unwrap();
        let path = root.0.join("comparison.db");
        let store = Store::open(&path).unwrap();
        store.set_busy_timeout_millis(12).unwrap();
        let (id, comparison) = admitted_comparison(&store, true);
        let first = &comparison.forks[0];
        store
            .append_message(&first.session_id, "assistant", "frozen answer")
            .unwrap();
        store.set_run_status(&first.run_id, "completed").unwrap();
        store
            .set_run_status(&comparison.forks[1].run_id, "paused")
            .unwrap();
        let origin = comparison.origin;
        assert_eq!(
            store.recover_comparison_notices().unwrap().get(&id),
            Some(&(origin.clone(), true))
        );
        let group = store.comparison_group(&id).unwrap().unwrap();
        let event = Daemon::comparison_event(&origin, &id, group, true).unwrap();
        let notice = ComparisonNotice::recovered(origin.clone(), true);
        Self {
            store: StdMutex::new(store),
            writes: std::cell::Cell::new(0),
            db: rusqlite::Connection::open(path).unwrap(),
            pending: StdMutex::new(BTreeMap::from([(id.clone(), notice)])),
            subs: Arc::default(),
            id,
            origin,
            event,
            root,
        }
    }

    fn offer(&self) {
        if ComparisonNotice::ready(&self.pending, &self.subs).contains_key(&self.id) {
            ComparisonNotice::offer(&self.pending, &self.subs, &self.id, self.event.clone());
        }
    }

    fn watch(&self, conn: u64) -> mpsc::Receiver<ServerMessage> {
        let (tx, mut rx) = mpsc::channel(4);
        let mut sub = comparison_subscriber(tx);
        sub.conn = conn;
        sub.filter.locked().sessions = Some(HashSet::from([self.origin.clone()]));
        assert!(sub.filter.locked().watch_comparison_notices(&self.origin));
        self.subs.locked().push(sub);
        self.offer();
        assert!(
            matches!(rx.try_recv(), Ok(ServerMessage::Event(Event::ComparisonReady {
                comparison_id, ack_required: true, ..
            })) if comparison_id == self.id)
        );
        rx
    }

    async fn ack(&self, conn: u64) -> Result<bool> {
        ComparisonAck::persist(&self.pending, &self.id, conn, |ack, retry| {
            self.writes.set(self.writes.get() + 1);
            ack.commit(&self.store.locked(), retry)
        })
        .await
    }

    fn check_pending(&self, expected: u32) {
        let count: u32 = self.db.query_row(
            "SELECT COUNT(*) FROM messages WHERE json_extract(meta,'$.comparison.notice_pending')=1",
            [],
            |r| r.get(0),
        ).unwrap();
        assert_eq!(count, expected);
        assert_eq!(
            self.store
                .try_lock()
                .unwrap()
                .busy_timeout_millis()
                .unwrap(),
            12
        );
    }
}

#[tokio::test]
async fn comparison_ack_retries_busy_writer_without_reoffering_or_restarting() {
    let f = AckFixture::new();
    let mut rx = f.watch(1);
    f.db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut ack = Box::pin(f.ack(1));
    // The first attempt is synchronous until the bounded retry delay.
    assert!(futures_util::poll!(&mut ack).is_pending());
    f.check_pending(2);
    assert!(f.pending.try_lock().is_ok());
    assert!(f.subs.try_lock().is_ok());
    f.db.execute_batch("ROLLBACK").unwrap();
    assert!(ack.await.unwrap());
    assert!(!f.ack(1).await.unwrap());
    assert_eq!(f.writes.get(), 2, "one busy writer, one durable ACK");
    f.check_pending(0);
    f.offer();
    assert!(rx.try_recv().is_err());
    let reopened = Store::open(&f.root.0.join("comparison.db")).unwrap();
    assert!(reopened.recover_comparison_notices().unwrap().is_empty());
    assert_eq!(
        reopened.comparison_group(&f.id).unwrap().unwrap()["forks"][0]["result"]["answer"],
        "frozen answer"
    );
}

#[tokio::test]
async fn comparison_ack_busy_retry_cannot_consume_a_replacement_lease() {
    for new_owner in [1, 2] {
        let f = AckFixture::new();
        let mut rx = f.watch(1);
        f.db.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut old = Box::pin(f.ack(1));
        assert!(futures_util::poll!(&mut old).is_pending());
        assert!(ComparisonNotice::release(&f.pending, 1));
        f.db.execute_batch("ROLLBACK").unwrap();
        if new_owner == 1 {
            // A new Watch after leaving and rejoining on the very same socket.
            f.offer();
            assert!(
                matches!(rx.try_recv(), Ok(ServerMessage::Event(Event::ComparisonReady {
                    comparison_id, ..
                })) if comparison_id == f.id)
            );
        } else {
            f.subs.locked().clear();
            rx = f.watch(new_owner);
        }
        assert!(!old.await.unwrap());
        f.check_pending(2);
        assert!(f.ack(new_owner).await.unwrap());
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn comparison_ack_busy_retries_stop_and_constraint_failure_is_immediate() {
    let f = AckFixture::new();
    let mut rx = f.watch(1);
    f.db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), f.ack(1))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(f.writes.get(), 3, "first attempt and two bounded retries");
    assert!(error
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(crate::storage::is_sqlite_busy_or_locked));
    f.check_pending(2);
    f.db.execute_batch(
        "ROLLBACK; CREATE TRIGGER reject_ack BEFORE UPDATE OF meta ON messages
          BEGIN SELECT RAISE(ABORT,'permanent receipt failure'); END;",
    )
    .unwrap();
    let mut denied = Box::pin(f.ack(1));
    assert!(
        matches!(futures_util::poll!(&mut denied), std::task::Poll::Ready(Err(error))
            if error.to_string().contains("permanent receipt failure"))
    );
    f.check_pending(2);
    assert_eq!(f.writes.get(), 4, "constraint failures must not be retried");
    f.db.execute_batch("DROP TRIGGER reject_ack").unwrap();
    assert!(f.ack(1).await.unwrap());
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn comparison_ack_rechecks_the_writer_after_waiting_for_store() {
    let f = AckFixture::new();
    let owner = std::cell::Cell::new(Some(f.watch(1)));
    f.db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut old = Box::pin(ComparisonAck::persist(
        &f.pending,
        &f.id,
        1,
        |ack, retry| {
            if retry {
                // A competing Store owner outlasts the writer. Close the queue
                // after the retry delay but before the ACK can acquire Store.
                let _holder = f.store.locked();
                drop(owner.take().unwrap());
            }
            ack.commit(&f.store.locked(), retry)
        },
    ));
    assert!(futures_util::poll!(&mut old).is_pending());
    f.db.execute_batch("ROLLBACK").unwrap();
    assert!(!old.await.unwrap());
    assert!(owner.into_inner().is_none());
    f.check_pending(2);
    let mut fresh = f.watch(2);
    assert!(f.ack(2).await.unwrap());
    assert!(fresh.try_recv().is_err());
    f.check_pending(0);
}

#[test]
fn comparison_ack_lease_observes_relay_closure_without_owning_the_writer() {
    use crate::relay_buffers::{ConnectionSender, Pool, RelayOutput};
    let f = AckFixture::new();
    let pool = Arc::new(Pool::default());
    let kick = CancellationToken::new();
    let memory = pool.client(kick.clone()).unwrap();
    let (tx, mut rx) = mpsc::channel(2);
    let mut filter = EventFilter {
        sessions: Some(HashSet::from([f.origin.clone()])),
        ..EventFilter::default()
    };
    assert!(filter.watch_comparison_notices(&f.origin));
    f.subs.locked().push(Subscriber {
        conn: 1,
        tx: ConnectionSender::Relay(RelayOutput { tx, memory }),
        filter: Arc::new(StdMutex::new(filter)),
        kick,
        gaps: BTreeMap::new(),
    });
    f.offer();
    drop(rx.try_recv().unwrap());
    let ack = ComparisonAck::new(&f.pending, &f.id, 1).unwrap();
    assert!(!ack.lease.writer.is_closed());
    assert_eq!(rx.sender_strong_count(), 1);
    drop(rx);
    assert!(!ack.commit(&f.store.locked(), true).unwrap());
    f.check_pending(2);
    f.subs.locked().clear();
    assert_eq!(pool.usage(), (0, 0, 0));
}

#[tokio::test]
async fn comparison_ack_received_before_writer_closure_still_gets_its_first_attempt() {
    let f = AckFixture::new();
    let owner = f.watch(1);
    let ack = ComparisonAck::new(&f.pending, &f.id, 1).unwrap();
    drop(owner);
    assert!(ack.commit(&f.store.locked(), false).unwrap());
    f.check_pending(0);
}

#[tokio::test]
async fn comparison_ack_dead_writer_and_cancelled_request_leave_the_new_owner_intact() {
    let f = AckFixture::new();
    let first = f.watch(1);
    f.db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut old = Box::pin(f.ack(1));
    assert!(futures_util::poll!(&mut old).is_pending());
    drop(first); // Half-closed writer, reader still registered.
    f.db.execute_batch("ROLLBACK").unwrap();
    assert!(!old.await.unwrap());
    f.check_pending(2);

    let _second = f.watch(2);
    f.db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut abandoned = Box::pin(f.ack(2));
    assert!(futures_util::poll!(&mut abandoned).is_pending());
    f.subs
        .locked()
        .iter()
        .find(|sub| sub.conn == 2)
        .unwrap()
        .kick
        .cancel();
    f.db.execute_batch("ROLLBACK").unwrap();
    let mut third = f.watch(3);
    drop(abandoned); // A kicked connection's worker is aborted during teardown.
    f.check_pending(2);
    assert!(f.ack(3).await.unwrap());
    assert!(third.try_recv().is_err());
}
