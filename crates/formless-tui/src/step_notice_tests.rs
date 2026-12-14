fn step_notice_snapshot() -> serde_json::Value {
    let mut value = reconnect_snapshot(true, vec![]);
    value["session"] = call_jump_result("notice")["session"].clone();
    value["step_mode"] = true.into();
    value["latest_run"] = serde_json::json!({"session_id":"s1","run_id":"r1","status":"running"});
    let args = r#"{"value":"inert fixture"}"#;
    value["pending_steps"] = serde_json::json!({"more":false, "prompts":[{
        "session_id":"s1","run_id":"r1","step_id":"p1","tool_name":"fixture-tool",
        "arguments_preview":args,"arguments_bytes":args.len(),"index":0,"count":1
    }]});
    value
}

fn step_notice_read(app: &mut App, sent: &mpsc::Receiver<String>) -> u64 {
    app.request_session_page("s1".into());
    sent.try_iter()
        .find_map(|line| {
            let req: RequestEnvelope = serde_json::from_str(&line).unwrap();
            matches!(
                req.request,
                Request::GetSessionPage {
                    limit: Some(100),
                    ..
                }
            )
            .then_some(req.id)
        })
        .unwrap()
}

fn step_notice_connection() -> (App, mpsc::Sender<ServerMessage>, mpsc::Receiver<String>) {
    let mut app = test_app();
    let (tx, sent) = lifecycle_test_transport(&mut app);
    app.set_session_running("s1", true);
    (app, tx, sent)
}

fn step_notice_resolved(id: &str) -> Event {
    Event::StepResolved {
        session_id: "s1".into(),
        step_id: id.into(),
        outcome: "skip".into(),
    }
}

#[test]
fn step_notice_on_attach_is_read_only_and_does_not_capture_the_composer() {
    let (mut app, tx, sent) = step_notice_connection();
    let read = step_notice_read(&mut app, &sent);
    call_jump_reply(&mut app, &tx, read, Some(step_notice_snapshot()));
    assert!(app.step.is_none() && !app.editing_step);
    for render in [
        chat_lines(&mut app, 80, 15),
        chat_lines_uncached(&app, 80, 15),
    ] {
        let text = render
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text.matches("Pending Step review detected").count(), 1);
        assert!(text.contains("live prompt") && text.contains("/stop"));
        for hidden in ["fixture-tool", "inert fixture", "Enter run it"] {
            assert!(!text.contains(hidden));
        }
    }
    for c in "sea".chars() {
        app.input_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.input.expanded(), "sea");
    assert!(sent.try_recv().is_err());
    app.on_event(step_notice_resolved("other"));
    assert!(app.step_notice_line().is_some());
    app.on_event(step_notice_resolved("p1"));
    assert!(app.step_notice_line().is_none());
    assert_eq!(app.input.expanded(), "sea");
}

#[test]
fn step_notice_requires_an_exact_current_sole_inventory() {
    use serde_json::json;
    for (field, replacement) in [
        ("/pending_steps", json!(null)),
        ("/pending_steps/more", json!(true)),
        ("/pending_steps/more", json!(null)),
        ("/pending_steps/prompts", json!([])),
        ("/session/id", json!("other")),
        ("/step_mode", json!(false)),
        ("/running", json!(false)),
        ("/latest_run/session_id", json!("other")),
        ("/latest_run/run_id", json!("different")),
        ("/latest_run/status", json!("completed")),
        ("/pending_steps/prompts/0/step_id", json!("")),
        ("/pending_steps/prompts/0/run_id", json!("different")),
        ("/pending_steps/prompts/0/session_id", json!("other")),
        ("/pending_steps/prompts/0/arguments_bytes", json!(6000)),
        ("/pending_steps/prompts/0/count", json!(0)),
    ] {
        let (mut app, tx, sent) = step_notice_connection();
        let read = step_notice_read(&mut app, &sent);
        let mut value = step_notice_snapshot();
        *value.pointer_mut(field).unwrap() = replacement;
        call_jump_reply(&mut app, &tx, read, Some(value));
        assert!(
            app.step_notice_line().is_none() && app.step.is_none(),
            "{field}"
        );
    }
    let (mut app, tx, sent) = step_notice_connection();
    let mut multi = step_notice_snapshot();
    let rows = multi["pending_steps"]["prompts"].as_array_mut().unwrap();
    rows.push(rows[0].clone());
    let read = step_notice_read(&mut app, &sent);
    call_jump_reply(&mut app, &tx, read, Some(multi));
    assert!(app.step_notice_line().is_none());
}

#[test]
fn step_notice_reconnect_never_overwrites_live_events_or_revives_a_resolved_prompt() {
    for event in [
        None,
        Some(step_notice_resolved("p1")),
        Some(Event::StepPending {
            session_id: "s1".into(),
            run_id: "r1".into(),
            step_id: "live".into(),
            tool_name: "live-tool".into(),
            arguments: "{}".into(),
            index: 0,
            count: 1,
        }),
    ] {
        let mut app = test_app();
        app.daemon_lost();
        let (client, sent) = DaemonClient::recording();
        let (tx, inbox) = mpsc::channel();
        app.attach_daemon(client, inbox);
        assert!(sent.try_iter().any(|line| {
            let req: RequestEnvelope = serde_json::from_str(&line).unwrap();
            matches!(req.request, Request::Subscribe {
                step_review_session: Some(id), ..
            } if id == "s1")
        }));
        let request = app.reconnect_request.as_ref().unwrap().0;
        let live = matches!(&event, Some(Event::StepPending { .. }));
        let show = event.is_none();
        if let Some(event) = event {
            app.on_event(event);
        }
        call_jump_reply(&mut app, &tx, request, Some(step_notice_snapshot()));
        assert_eq!(app.step_notice_line().is_some(), show);
        assert_eq!(
            app.step.as_ref().map(|s| s.step_id.as_str()),
            live.then_some("live")
        );
        app.daemon_lost();
        assert!(app.step_notice_line().is_none());
    }
}

#[test]
fn step_notice_ignores_late_reads_navigation_and_old_connection_ids() {
    let (mut app, tx, sent) = step_notice_connection();
    let old = step_notice_read(&mut app, &sent);
    let newer = step_notice_read(&mut app, &sent);
    let mut clear = step_notice_snapshot();
    clear["pending_steps"]["prompts"] = serde_json::json!([]);
    call_jump_reply(&mut app, &tx, newer, Some(clear));
    call_jump_reply(&mut app, &tx, old, Some(step_notice_snapshot()));
    assert!(app.step_notice_line().is_none());
    let read = step_notice_read(&mut app, &sent);
    app.switch_session("s2".into());
    app.switch_session("s1".into());
    call_jump_reply(&mut app, &tx, read, Some(step_notice_snapshot()));
    assert!(app.step_notice_line().is_none());
    let read = step_notice_read(&mut app, &sent);
    call_jump_reply(&mut app, &tx, read, Some(step_notice_snapshot()));
    assert!(app.step_notice_line().is_some());
    let (client, _) = DaemonClient::recording();
    let (_new_tx, inbox) = mpsc::channel();
    app.attach_daemon(client, inbox);
    assert!(app.step_notice_line().is_none());
    assert!(tx
        .send(ServerMessage::Event(step_notice_resolved("p1")))
        .is_err());
}

#[test]
fn step_notice_retires_on_terminal_transition_deletion_or_switch() {
    for event in [
        Some(Event::RunStarted {
            session_id: "s1".into(),
            run_id: "r2".into(),
        }),
        Some(Event::RunFinished {
            session_id: "s1".into(),
            run_id: "r1".into(),
            status: "completed".into(),
        }),
        Some(Event::RunPaused {
            session_id: "s1".into(),
            run_id: "r1".into(),
            error: "paused".into(),
            explained: None,
        }),
        Some(Event::SessionDeleted { id: "s1".into() }),
        None,
    ] {
        let (mut app, tx, sent) = step_notice_connection();
        let read = step_notice_read(&mut app, &sent);
        call_jump_reply(&mut app, &tx, read, Some(step_notice_snapshot()));
        assert!(app.step_notice_line().is_some());
        if let Some(event) = event {
            app.on_event(event);
        } else {
            app.switch_session("s2".into());
        }
        assert!(app.step_notice_line().is_none());
    }
}

#[test]
fn step_notice_uses_stored_run_and_protocol_inventory_and_stop_is_explicit() {
    // GetSession samples the last Run via Store::inspect_run and serializes PendingSteps.
    let store = formless_core::Store::open_in_memory().unwrap();
    let session = store.create_session(None).unwrap();
    let run = store.create_run(&session.id).unwrap();
    let (latest, _) = store.last_run(&session.id).unwrap().unwrap();
    assert_eq!(latest, run);
    let args = r#"{"city":"東京"}"#;
    let snapshot = formless_protocol::PendingSteps {
        more: false,
        prompts: vec![formless_protocol::PendingStep {
            session_id: session.id.clone(),
            run_id: run,
            step_id: "p1".into(),
            tool_name: "fixture".into(),
            arguments_preview: args.into(),
            arguments_bytes: args.len(),
            index: 0,
            count: 1,
        }],
    };
    let mut value = reconnect_snapshot(true, vec![]);
    value["session"] = serde_json::to_value(&session).unwrap();
    value["latest_run"] = store.inspect_run(&latest).unwrap().unwrap();
    value["step_mode"] = true.into();
    value["pending_steps"] = serde_json::to_value(snapshot).unwrap();

    let mut app = test_app();
    let (tx, sent) = lifecycle_test_transport(&mut app);
    app.switch_session(session.id.clone());
    app.request(
        Pending::SwitcherSession {
            session_id: session.id.clone(),
            run_event_seen: false,
            paged: true,
        },
        Request::GetSessionPage {
            id: session.id.clone(),
            after_seq: None,
            known_revision: None,
            before_seq: None,
            limit: Some(CHAT_HISTORY_PAGE_SIZE),
        },
    );
    let read = sent
        .try_iter()
        .map(|line| serde_json::from_str::<RequestEnvelope>(&line).unwrap())
        .find(|request| matches!(&request.request, Request::GetSessionPage { id, .. } if id == &session.id))
        .unwrap();
    call_jump_reply(&mut app, &tx, read.id, Some(value));
    assert!(app.step_notice_line().is_some() && app.step.is_none());
    assert!(sent.try_recv().is_err());
    app.input.set("/stop");
    app.key(key(KeyCode::Enter));
    let request: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
    assert!(
        matches!(request.request, Request::InterruptRun { session_id } if session_id == session.id)
    );
    assert!(sent.try_recv().is_err());
}

fn check_unprimed_step_notice(listed_switch: bool) {
    for resolved_before_reply in [true, false] {
        let mut app = test_app();
        let (tx, sent) = lifecycle_test_transport(&mut app);
        let snapshot = step_notice_snapshot();
        let row = serde_json::from_value(snapshot["session"].clone()).unwrap();
        app.current = listed_switch.then(|| "s2".into());
        assert!(app.running_sessions.is_empty());
        app.apply_session_list(vec![row], false, None);
        if listed_switch {
            app.key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
            app.key(key(KeyCode::Enter));
        }
        assert_eq!(app.current.as_deref(), Some("s1"));
        let read = sent.try_iter()
            .map(|line| serde_json::from_str::<RequestEnvelope>(&line).unwrap())
            .find(|request| matches!(&request.request, Request::GetSessionPage { id, limit: Some(100), .. } if id == "s1"))
            .unwrap().id;
        assert!(matches!(
            app.pending.get(&read),
            Some(Pending::GetSessionPage { .. })
        ));
        if resolved_before_reply {
            app.on_event(step_notice_resolved("p1"));
        }
        call_jump_reply(&mut app, &tx, read, Some(snapshot));
        assert!(app.running_sessions.is_empty() && !app.running());
        assert!(app.step.is_none() && !app.editing_step);
        assert_eq!(app.step_notice_line().is_some(), !resolved_before_reply);
        assert!(sent.try_recv().is_err());
        if !resolved_before_reply {
            app.input.set("/stop");
            app.key(key(KeyCode::Enter));
            let request: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
            assert!(
                matches!(request.request, Request::InterruptRun { session_id } if session_id == "s1")
            );
            assert!(sent.try_recv().is_err());
        }
    }
}

#[test]
fn step_notice_startup_uses_the_snapshot_without_a_live_run_event() {
    check_unprimed_step_notice(false);
}

#[test]
fn step_notice_listed_switch_uses_the_snapshot_without_a_live_run_event() {
    check_unprimed_step_notice(true);
}

fn step_notice_review(app: &mut App, sent: &mpsc::Receiver<String>) -> u64 {
    app.input.set("/review-step");
    app.key(key(KeyCode::Enter));
    let request: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
    assert!(matches!(request.request, Request::GetSessionPage {
        id, limit: Some(1), ..
    } if id == "s1"));
    assert!(sent.try_recv().is_err());
    request.id
}

#[test]
fn step_notice_recheck_presents_complete_prompt_before_skip_or_edit_interrupt() {
    for edit in [false, true] {
        let mut app = test_app();
        let (tx, sent) = lifecycle_test_transport(&mut app);
        let read = step_notice_read(&mut app, &sent);
        call_jump_reply(&mut app, &tx, read, Some(step_notice_snapshot()));
        assert!(!app.running() && app.step.is_none());
        assert!(app
            .step_notice_line()
            .unwrap()
            .to_string()
            .contains("/review-step"));
        let review = step_notice_review(&mut app, &sent);
        assert!(app.step.is_none());
        call_jump_reply(&mut app, &tx, review, Some(step_notice_snapshot()));
        assert!(app.running() && app.step_notice_line().is_none());
        let step = app.step.as_ref().unwrap();
        assert_eq!(step.arguments, r#"{"value":"inert fixture"}"#);
        assert_eq!(
            (step.tool_name.as_str(), step.index, step.count),
            ("fixture-tool", 0, 1)
        );
        assert!(sent.try_recv().is_err());
        if edit {
            app.key(key(KeyCode::Char('e')));
            assert!(app.editing_step && app.input.expanded().contains("inert fixture"));
            app.key(key(KeyCode::Esc));
            let req: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
            assert!(
                matches!(req.request, Request::InterruptRun { session_id } if session_id=="s1")
            );
        } else {
            app.key(key(KeyCode::Char('s')));
            let req: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
            assert!(
                matches!(req.request, Request::StepDecision { step_id, action, arguments:None } if step_id=="p1" && action=="skip")
            );
        }
        assert!(sent.try_recv().is_err());
    }
}

#[test]
fn step_notice_recheck_never_captures_drafts_or_revives_incomplete_stale_prompts() {
    for race in [
        "draft",
        "switch",
        "resolved",
        "replaced",
        "truncated",
        "superseded",
    ] {
        let (mut app, tx, sent) = step_notice_connection();
        let read = step_notice_read(&mut app, &sent);
        call_jump_reply(&mut app, &tx, read, Some(step_notice_snapshot()));
        let review = step_notice_review(&mut app, &sent);
        let mut snapshot = step_notice_snapshot();
        match race {
            "draft" => app.input.set("draft"),
            "switch" => {
                app.switch_session("s2".into());
                app.switch_session("s1".into());
                for line in sent.try_iter() {
                    let req: RequestEnvelope = serde_json::from_str(&line).unwrap();
                    assert!(!matches!(req.request, Request::StepDecision { .. }));
                }
            }
            "resolved" => app.on_event(step_notice_resolved("p1")),
            "replaced" => snapshot["pending_steps"]["prompts"][0]["step_id"] = "p2".into(),
            "truncated" => snapshot["pending_steps"]["prompts"][0]["arguments_bytes"] = 6000.into(),
            "superseded" => {
                step_notice_read(&mut app, &sent);
            }
            _ => unreachable!(),
        }
        call_jump_reply(&mut app, &tx, review, Some(snapshot));
        assert!(app.step.is_none() && !app.editing_step, "{race}");
        if race == "draft" {
            assert_eq!(app.input.expanded(), "draft");
        }
        assert!(sent.try_recv().is_err(), "{race}");
    }
}
