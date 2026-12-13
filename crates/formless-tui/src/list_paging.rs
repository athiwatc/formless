//! Per-view selectable capacity from the most recent rendered list body.
use super::*;

fn slot(view: View) -> Option<usize> {
    Some(match view {
        View::Sessions => 0,
        View::Tools => 1,
        View::Metrics => 2,
        View::Proposals => 3,
        View::Search => 4,
        _ => return None,
    })
}
impl App {
    pub(super) fn record_list_capacity(&self, view: View, count: usize) {
        if let Some(slot) = slot(view) {
            let mut rows = self.list_page_rows.get();
            rows[slot] = Some(count);
            self.list_page_rows.set(rows);
        }
    }
    pub(super) fn list_capacity(&self, view: View) -> usize {
        slot(view)
            .and_then(|slot| self.list_page_rows.get()[slot])
            .unwrap_or(20)
            .max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    const VIEWS: [View; 5] = [
        View::Sessions,
        View::Tools,
        View::Metrics,
        View::Proposals,
        View::Search,
    ];
    fn app() -> App {
        let mut app = crate::tests::test_app();
        app.sessions=(0..100).map(|i|serde_json::from_value(serde_json::json!({"id":format!("s{i:03}"),"name":format!("Session {i:03}"),"created_at":"","updated_at":""})).unwrap()).collect();
        app.tools = (0..100)
            .map(|i| {
                let mut tool = crate::tests::description_fixture_detail().tool;
                tool.id = format!("t{i:03}");
                tool.name = tool.id.clone();
                tool.title = String::new();
                tool.invocations = 100 - i;
                tool
            })
            .collect();
        app.proposals=(0..100).map(|i|serde_json::from_value(serde_json::json!({"id":format!("p{i:03}"),"kind":"prompt","content":format!("Proposal {i:03}"),"rationale":"","status":"proposed","baseline_score":null,"candidate_score":null,"eval_total":0,"est_tokens":0,"created_at":"","applied_at":null})).unwrap()).collect();
        app.search_hits = (0..100)
            .map(|i| SearchHit {
                session_id: "s000".into(),
                session_name: "Session".into(),
                message_id: format!("m{i}"),
                seq: i,
                role: "user".into(),
                snippet: format!("hit {i}"),
                created_at: String::new(),
            })
            .collect();
        app
    }
    fn index(app: &App, view: View) -> usize {
        match view {
            View::Sessions => app.session_idx,
            View::Tools => app.tool_idx,
            View::Metrics => app.metrics_tools.borrow().index,
            View::Proposals => app.proposal_idx,
            View::Search => app.search_idx,
            _ => unreachable!(),
        }
    }
    fn key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.key(KeyEvent::new(code, modifiers));
    }
    fn render(app: &App, view: View, height: u16) {
        app.click_targets.borrow_mut().clear();
        let mut terminal = Terminal::new(TestBackend::new(120, height)).unwrap();
        terminal
            .draw(|frame| match view {
                View::Sessions => draw_sessions(frame, frame.area(), app),
                View::Tools => draw_tools(frame, frame.area(), app),
                View::Metrics => draw_metrics(frame, frame.area(), app),
                View::Proposals => draw_proposals(frame, frame.area(), app),
                View::Search => draw_search(frame, frame.area(), app),
                _ => unreachable!(),
            })
            .unwrap();
    }

    #[test]
    fn pages_and_half_pages_use_each_drawn_list_body_and_clamp() {
        for view in VIEWS {
            let mut app = app();
            app.view = view;
            render(&app, view, 18);
            let capacity = app.list_capacity(view);
            match view {
                View::Sessions | View::Search => assert_eq!(capacity, 16),
                View::Proposals => assert_eq!(capacity, 15),
                View::Tools | View::Metrics => {
                    let visible = app
                        .click_targets
                        .borrow()
                        .iter()
                        .filter(|(_, target)| {
                            matches!(
                                (view, target),
                                (View::Tools, Click::Tool(_))
                                    | (View::Metrics, Click::MetricsTool(_))
                            )
                        })
                        .count();
                    assert_eq!(capacity, visible);
                    assert!(capacity < 15);
                }
                _ => unreachable!(),
            }
            key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
            assert_eq!(index(&app, view), capacity, "{view:?}");
            key(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
            assert_eq!(index(&app, view), capacity + (capacity / 2).max(1));
            key(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
            assert_eq!(index(&app, view), (capacity / 2).max(1));
            key(&mut app, KeyCode::End, KeyModifiers::NONE);
            assert_eq!(index(&app, view), 99);
            key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
            assert_eq!(index(&app, view), 99);
            key(&mut app, KeyCode::Home, KeyModifiers::NONE);
            assert_eq!(index(&app, view), 0);
            key(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
            assert_eq!(index(&app, view), 0);
        }
    }
    #[test]
    fn grouped_tool_headers_consume_rows_and_each_view_retains_its_own_capacity() {
        let mut app = app();
        app.view = View::Tools;
        render(&app, View::Tools, 18);
        let plain = app.list_capacity(View::Tools);
        app.tool_filter.group = 3;
        render(&app, View::Tools, 18);
        let grouped = app.list_capacity(View::Tools);
        assert_eq!(grouped, plain - 1);
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tool_idx, grouped);
        render(&app, View::Metrics, 40);
        assert_ne!(app.list_capacity(View::Metrics), grouped);
        key(&mut app, KeyCode::Home, KeyModifiers::NONE);
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tool_idx, grouped);
        render(&app, View::Tools, 10);
        let smaller = app.list_capacity(View::Tools);
        assert!(smaller < grouped);
        key(&mut app, KeyCode::Home, KeyModifiers::NONE);
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.tool_idx, smaller);
    }
    #[test]
    fn pre_draw_fallback_empty_lists_and_search_keys_are_safe() {
        let mut app = app();
        app.view = View::Search;
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.search_idx, 20);
        key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert_eq!(app.search_idx, 10);
        key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
        key(&mut app, KeyCode::Char('k'), KeyModifiers::NONE);
        assert_eq!(app.search_idx, 10);
        key(&mut app, KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(app.search_idx, 99);
        key(&mut app, KeyCode::Char('g'), KeyModifiers::NONE);
        assert_eq!(app.search_idx, 0);
        key(&mut app, KeyCode::PageDown, KeyModifiers::ALT);
        assert_eq!(app.search_idx, 0);
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.view, View::Chat);
        app.sessions.clear();
        app.tools.clear();
        app.proposals.clear();
        app.search_hits.clear();
        for view in VIEWS {
            app.view = view;
            render(&app, view, 4);
            for code in [
                KeyCode::PageDown,
                KeyCode::PageUp,
                KeyCode::End,
                KeyCode::Home,
            ] {
                key(&mut app, code, KeyModifiers::NONE);
                assert_eq!(index(&app, view), 0);
            }
        }
    }
    fn filter(app: &mut App, view: View) -> &mut lists::ListFilter {
        match view {
            View::Sessions => &mut app.session_filter,
            View::Tools => &mut app.tool_filter,
            View::Proposals => &mut app.proposal_filter,
            _ => unreachable!(),
        }
    }
    #[test]
    fn filter_editing_consumes_pages_and_control_letters_keep_query_ownership() {
        for view in [View::Sessions, View::Tools, View::Proposals] {
            let mut app = app();
            app.view = view;
            app.session_idx = 7;
            app.tool_idx = 7;
            app.proposal_idx = 7;
            filter(&mut app, view).editing = true;
            filter(&mut app, view).query = "alpha beta".into();
            for code in [KeyCode::PageDown, KeyCode::PageUp] {
                key(&mut app, code, KeyModifiers::NONE);
                assert_eq!(index(&app, view), 7);
                assert_eq!(filter(&mut app, view).query, "alpha beta");
            }
            key(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
            assert_eq!(index(&app, view), 7);
            assert_eq!(filter(&mut app, view).query, "alpha beta");
            key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
            assert_eq!(index(&app, view), 0);
            assert!(filter(&mut app, view).query.is_empty());
            key(&mut app, KeyCode::Char('j'), KeyModifiers::NONE);
            assert_eq!(filter(&mut app, view).query, "j");
            assert_eq!(index(&app, view), 0);
        }
    }
    #[test]
    fn visible_pager_and_model_overlay_keep_page_key_ownership() {
        let mut app = app();
        app.view = View::Tools;
        app.tool_idx = 7;
        app.pager = Some(Pager {
            title: "Fixture".into(),
            lines: (0..200).map(|i| i.to_string()).collect(),
            top: 0,
            left: 0,
            viewport: Default::default(),
            styled: Vec::new(),
        });
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &mut app)).unwrap();
        assert_eq!(app.pager.as_ref().unwrap().top, 10);
        assert_eq!(app.tool_idx, 7);
        app.pager = None;
        app.model_overlay = Some(ModelOverlay {
            picker: picker::ModelPicker::new(
                (0..100)
                    .map(|i| picker::ModelItem {
                        id: format!("model{i}"),
                        source: None,
                        recent: false,
                        detail: None,
                    })
                    .collect(),
            ),
            meta: serde_json::json!({}),
            selected_effort: None,
            default_only: false,
        });
        key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(app.model_overlay.as_ref().unwrap().picker.sel, 10);
        assert_eq!(app.tool_idx, 7);
    }
}

#[cfg(test)]
mod session_list_page_tests {
    use super::*;
    use std::sync::mpsc;

    fn session(n: usize) -> SessionInfo {
        serde_json::from_value(serde_json::json!({
            "id": format!("session-{n:03}"),
            "name": format!("Session {n:03}"),
            "created_at": "2026-01-01",
            "updated_at": "2026-01-01",
            "pinned": false,
            "archived": false,
            "tags": []
        }))
        .unwrap()
    }

    fn reply(
        tx: &mpsc::Sender<ServerMessage>,
        id: u64,
        sessions: Vec<SessionInfo>,
        total: i64,
        next_cursor: Option<&str>,
    ) {
        tx.send(ServerMessage::Response {
            id,
            ok: true,
            result: Some(
                serde_json::to_value(SessionListPage {
                    sessions,
                    total,
                    next_cursor: next_cursor.map(str::to_owned),
                    resume_id: None,
                })
                .unwrap(),
            ),
            error: None,
        })
        .unwrap();
    }

    #[test]
    fn latest_outside_a_pinned_first_page_is_opened_without_scanning_more_pages() {
        for (mode, reconnect) in [
            ("last", false),
            ("last", true),
            ("picker", false),
            ("new", false),
        ] {
            let mut app = crate::tests::test_app();
            app.current = None;
            app.on_start = mode.into();
            if reconnect {
                app.offline = Some((Instant::now(), Instant::now()));
            }
            let (client, sent) = DaemonClient::recording();
            let (tx, rx) = mpsc::channel();
            app.client = Some(client);
            app.inbox = Some(rx);
            app.refresh_session_list();
            let req: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
            let mut pinned = session(0);
            pinned.pinned = true;
            tx.send(ServerMessage::ok(
                req.id,
                serde_json::json!({
                    "sessions": [pinned], "total": 2, "next_cursor": "opaque", "resume_id": "latest"
                }),
            ))
            .unwrap();
            app.drain_daemon();
            let requests: Vec<_> = sent
                .try_iter()
                .map(|s| serde_json::from_str::<RequestEnvelope>(&s).unwrap().request)
                .collect();
            assert!(!requests
                .iter()
                .any(|r| matches!(r, Request::ListSessionsPage { .. } | Request::ListSessions)));
            if mode == "new" {
                assert!(app.current.is_none());
                assert!(requests
                    .iter()
                    .any(|r| matches!(r, Request::CreateSession { .. })));
            } else {
                assert_eq!(app.current.as_deref(), Some("latest"));
                assert!(requests
                    .iter()
                    .any(|r| matches!(r, Request::GetSessionPage { id, limit: Some(100), .. } if id == "latest")));
                assert_eq!(app.reconnect_request.is_some(), reconnect);
                if mode == "picker" {
                    assert!(app.view == View::Sessions);
                }
            }
            assert_eq!(app.sessions.len(), 1);
            assert_eq!(app.session_page_cursor.as_deref(), Some("opaque"));
        }
    }

    #[test]
    fn only_the_matching_page_timeout_releases_the_loading_flag() {
        let mut app = crate::tests::test_app();
        let (client, sent) = DaemonClient::recording();
        app.client = Some(client);
        app.refresh_session_list();
        app.refresh_session_list();
        let first: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        let second: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        let late = Instant::now() - REQUEST_DEADLINE - Duration::from_secs(1);
        app.pending_since.insert(first.id, late);
        app.expire_pending();
        assert!(app.session_page_loading);
        app.pending_since.insert(second.id, late);
        app.expire_pending();
        assert!(!app.session_page_loading);
    }

    #[test]
    fn session_list_starts_with_a_bounded_page_and_loads_more_at_the_end() {
        let mut app = crate::tests::test_app();
        app.current = Some("current".into());
        app.view = View::Sessions;
        let (client, sent) = DaemonClient::recording();
        let (tx, rx) = mpsc::channel();
        app.client = Some(client);
        app.inbox = Some(rx);

        app.refresh_session_list();
        let first: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert!(matches!(
            first.request,
            Request::ListSessionsPage {
                limit: None,
                cursor: None,
                query: None,
                archived: None
            }
        ));
        reply(
            &tx,
            first.id,
            (0..200).map(session).collect(),
            250,
            Some("cursor-1"),
        );
        app.drain_daemon();
        assert_eq!(app.sessions.len(), 200);
        assert_eq!(app.session_page_total, 250);

        app.list_nav_key(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::End,
            crossterm::event::KeyModifiers::NONE,
        ));
        let next: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert!(matches!(
            next.request,
            Request::ListSessionsPage {
                cursor: Some(ref cursor),
                ..
            } if cursor == "cursor-1"
        ));
        reply(&tx, next.id, (200..250).map(session).collect(), 250, None);
        app.drain_daemon();
        assert_eq!(app.sessions.len(), 250);
        assert_eq!(app.sessions.last().unwrap().id, "session-249");
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn empty_local_search_loads_more_and_old_daemons_fall_back_to_legacy_list() {
        let mut app = crate::tests::test_app();
        app.current = Some("current".into());
        app.view = View::Sessions;
        app.sessions = (0..200).map(session).collect();
        app.session_page_cursor = Some("cursor-1".into());
        app.session_page_total = 300;
        app.session_filter.query = "not on this page".into();
        let (client, sent) = DaemonClient::recording();
        let (_tx, rx) = mpsc::channel();
        app.client = Some(client);
        app.inbox = Some(rx);
        app.list_filter_key(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('/'),
            crossterm::event::KeyModifiers::NONE,
        ));
        let next: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert!(matches!(next.request, Request::ListSessionsPage { .. }));

        let mut old = crate::tests::test_app();
        old.current = Some("current".into());
        let (old_client, old_sent) = DaemonClient::recording();
        let (old_tx, old_rx) = mpsc::channel();
        old.client = Some(old_client);
        old.inbox = Some(old_rx);
        old.refresh_session_list();
        let unsupported: RequestEnvelope =
            serde_json::from_str(&old_sent.try_recv().unwrap()).unwrap();
        old_tx
            .send(ServerMessage::err_code(
                unsupported.id,
                codes::UNSUPPORTED,
                "unsupported: request".into(),
            ))
            .unwrap();
        old.drain_daemon();
        let legacy: RequestEnvelope = serde_json::from_str(&old_sent.try_recv().unwrap()).unwrap();
        assert!(matches!(legacy.request, Request::ListSessions));
        old_tx
            .send(ServerMessage::ok(
                legacy.id,
                serde_json::json!([session(1)]),
            ))
            .unwrap();
        old.drain_daemon();
        assert_eq!(old.sessions.len(), 1);
        assert!(old.session_page_cursor.is_none());
        old.view = View::Sessions;
        old.list_nav_key(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::End,
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(old_sent.try_recv().is_err());
    }
}
