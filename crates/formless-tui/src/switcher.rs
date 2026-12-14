//! Ctrl+K owns a bounded active-only catalog. The server's text filter is a
//! substring search, so use unfiltered pages and keep the TUI's fuzzy ranking.
use super::{App, Pending, View};
use formless_protocol::{Request, SessionInfo, SessionListPage};
use std::collections::HashSet;

const PAGE: usize = 100;
const PAGES: usize = 4;
const MAX_LIVE_IDS: usize = PAGE * PAGES;

/// Retain only what the picker displays or needs for a deliberate selection.
/// In particular, no Session instructions, workspace, or model configuration.
struct Saved {
    id: String,
    name: String,
    tags: Vec<String>,
    preview: Option<String>,
    updated_at: String,
}

impl From<&SessionInfo> for Saved {
    fn from(s: &SessionInfo) -> Self {
        Self {
            id: s.id.clone(),
            name: s.name.clone(),
            tags: s.tags.clone(),
            preview: s.preview.clone(),
            updated_at: s.updated_at.clone(),
        }
    }
}

/// The same scorer and renderer also serve the ordinary complete sidebar.
pub(super) struct Row<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub tags: &'a [String],
    pub preview: Option<&'a str>,
    pub updated_at: &'a str,
}

impl<'a> From<&'a SessionInfo> for Row<'a> {
    fn from(s: &'a SessionInfo) -> Self {
        Self {
            id: &s.id,
            name: &s.name,
            tags: &s.tags,
            preview: s.preview.as_deref(),
            updated_at: &s.updated_at,
        }
    }
}

#[derive(PartialEq)]
enum Status {
    Loading,
    Complete,
    Capped,
    Unavailable,
}

pub(super) struct Catalog {
    view: View,
    session: Option<String>,
    rows: Vec<Saved>,
    selected: Option<String>,
    status: Status,
    total: Option<i64>,
    cursors: Vec<String>,
    seen: HashSet<String>,
    changed: HashSet<String>,
}

impl Catalog {
    fn current(&self, app: &App) -> bool {
        self.view == app.view && self.session == app.current && app.switcher.is_some()
    }

    fn update(&mut self, id: &str, active: Option<&SessionInfo>) {
        let index = self.rows.iter().position(|r| r.id == id);
        match (index, active) {
            (Some(i), Some(s)) => self.rows[i] = s.into(),
            (Some(i), None) => {
                self.rows.remove(i);
            }
            (None, Some(s)) => self.rows.push(s.into()),
            (None, None) => {}
        }
    }

    fn accept(&mut self, page: SessionListPage) -> Option<Status> {
        let more = page.next_cursor.is_some();
        if page.sessions.len() > PAGE
            || self
                .total
                .replace(page.total)
                .is_some_and(|n| n != page.total)
            || (page.sessions.is_empty() && more)
            || page
                .sessions
                .iter()
                .any(|s| s.archived || s.id.is_empty() || !self.seen.insert(s.id.clone()))
        {
            return None;
        }
        let seen = self.seen.len() as i64;
        if let Some(cursor) = page.next_cursor {
            if seen >= page.total || cursor.is_empty() || self.cursors.contains(&cursor) {
                return None;
            }
            self.cursors.push(cursor);
        } else if seen != page.total {
            return None;
        }
        // An update, archive or deletion seen while this read was outstanding
        // outranks the corresponding row in the older snapshot.
        for row in page.sessions {
            if !self.changed.contains(&row.id) {
                self.update(&row.id, Some(&row));
            }
        }
        if !more {
            self.rows
                .retain(|r| self.seen.contains(&r.id) || self.changed.contains(&r.id));
            Some(Status::Complete)
        } else if self.cursors.len() == PAGES {
            Some(Status::Capped)
        } else {
            Some(Status::Loading)
        }
    }
}

impl App {
    pub(super) fn open_switcher(&mut self) {
        self.close_switcher();
        self.switcher = Some((String::new(), 0));
        let partial = self.session_page_loading
            || self.session_page_cursor.is_some()
            || self.session_page_archived.is_some()
            || (self.session_page_generation != 0
                && self.session_page_total != self.sessions.len() as i64);
        if !partial {
            return;
        }
        let online = self.client.is_some() && self.offline.is_none();
        self.switcher_catalog = Some(Catalog {
            view: self.view,
            session: self.current.clone(),
            rows: self
                .sessions
                .iter()
                .filter(|s| !s.archived)
                .map(Saved::from)
                .collect(),
            selected: None,
            status: if online {
                Status::Loading
            } else {
                Status::Unavailable
            },
            total: None,
            cursors: Vec::new(),
            seen: HashSet::new(),
            changed: HashSet::new(),
        });
        if online {
            self.read_switcher_page(None);
        }
    }

    pub(super) fn retire_switcher_catalog(&mut self) {
        if self.switcher_catalog.is_some() {
            self.close_switcher();
        }
    }

    pub(super) fn check_switcher_context(&mut self) {
        if self
            .switcher_catalog
            .as_ref()
            .is_some_and(|c| !c.current(self))
        {
            self.close_switcher();
        }
    }

    pub(super) fn close_switcher(&mut self) {
        self.switcher = None;
        if self.switcher_catalog.take().is_some() {
            self.retire_switcher_page();
        }
    }

    fn retire_switcher_page(&mut self) {
        self.pending.retain(|id, kind| {
            if matches!(kind, Pending::SwitcherPage) {
                self.pending_since.remove(id);
                return false;
            }
            true
        });
    }

    fn read_switcher_page(&mut self, cursor: Option<String>) {
        self.request(
            Pending::SwitcherPage,
            Request::ListSessionsPage {
                archived: Some(false),
                query: None,
                cursor,
                limit: Some(PAGE),
            },
        );
    }

    pub(super) fn switcher_page(&mut self, result: Option<serde_json::Value>) {
        self.check_switcher_context();
        let Some(catalog) = &mut self.switcher_catalog else {
            return;
        };
        if self.client.is_none() || self.offline.is_some() {
            self.close_switcher();
            return;
        }
        catalog.status = result
            .and_then(|value| serde_json::from_value(value).ok())
            .and_then(|page| catalog.accept(page))
            .unwrap_or(Status::Unavailable);
        if catalog.status == Status::Loading {
            let cursor = catalog.cursors.last().cloned();
            self.read_switcher_page(cursor);
        } else {
            catalog.seen.clear();
            catalog.cursors.clear();
        }
    }

    pub(super) fn switcher_change(&mut self, id: &str, active: Option<&SessionInfo>) {
        let Some(c) = &mut self.switcher_catalog else {
            return;
        };
        // Keep one bounded live-ID set for the whole opening. Dropping the
        // oldest tombstone could let a late page restore a deleted Session.
        if c.changed.len() < MAX_LIVE_IDS || c.changed.contains(id) {
            c.changed.insert(id.into());
            c.update(id, active);
            return;
        }
        // Preserve known choices without admitting unbounded live rows.
        let known = c.rows.iter().any(|r| r.id == id);
        if known {
            c.update(id, active);
        }
        if c.status == Status::Loading {
            c.status = Status::Unavailable;
            c.seen.clear();
            c.cursors.clear();
            self.retire_switcher_page();
        } else if c.status == Status::Complete && !known && active.is_some() {
            c.status = Status::Unavailable;
        }
    }

    pub(super) fn switcher_count(&self) -> usize {
        self.switcher_catalog
            .as_ref()
            .map_or(self.sessions.len(), |c| c.rows.len())
    }

    pub(super) fn switcher_row(&self, i: usize) -> Row<'_> {
        if let Some(c) = &self.switcher_catalog {
            let s = &c.rows[i];
            Row {
                id: &s.id,
                name: &s.name,
                tags: &s.tags,
                preview: s.preview.as_deref(),
                updated_at: &s.updated_at,
            }
        } else {
            (&self.sessions[i]).into()
        }
    }

    pub(super) fn switcher_status(&self) -> Option<&'static str> {
        match self.switcher_catalog.as_ref()?.status {
            Status::Complete => None,
            Status::Loading => Some("Loading active Sessions…"),
            Status::Capped => Some("Partial results · 400-row lookup limit"),
            Status::Unavailable => Some("Partial results · active lookup unavailable"),
        }
    }

    pub(super) fn pin_switcher_row(&mut self, row: Option<usize>) {
        if let Some(c) = &mut self.switcher_catalog {
            c.selected = row.map(|i| c.rows[i].id.clone());
        }
    }

    /// A refresh may reorder the results. Never silently redirect an explicit
    /// choice to a different Session at the same index.
    pub(super) fn switcher_position(&self, matches: &[usize], sel: usize) -> Option<usize> {
        if let Some(id) = self
            .switcher_catalog
            .as_ref()
            .and_then(|c| c.selected.as_ref())
        {
            return matches.iter().position(|&i| self.switcher_row(i).id == id);
        }
        Some(sel.min(matches.len().saturating_sub(1)))
    }
}

#[cfg(test)]
mod tests {
    use crate::{tests::test_app, App, DaemonClient, View, REQUEST_DEADLINE};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use formless_protocol::{Event, Request, RequestEnvelope, ServerMessage, SessionInfo};
    use serde_json::{json, Value};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    fn row(i: usize) -> SessionInfo {
        serde_json::from_value(json!({
            "id":format!("chat{i}"), "name":format!("Session {i}"), "created_at":"",
            "updated_at":format!("{i:05}"), "instructions":"not a searchable label"
        }))
        .unwrap()
    }

    fn fixture() -> (App, mpsc::Sender<ServerMessage>, mpsc::Receiver<String>) {
        let mut a = test_app();
        let (client, sent) = DaemonClient::recording();
        let (tx, rx) = mpsc::channel();
        a.client = Some(client);
        a.inbox = Some(rx);
        a.current = Some("origin".into());
        a.view = View::Tools;
        a.sessions = vec![row(1), row(2)];
        a.session_page_cursor = Some("sidebar".into());
        a.input.set("unsent");
        (a, tx, sent)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn key(k: KeyCode) -> KeyEvent {
        KeyEvent::new(k, KeyModifiers::NONE)
    }
    fn next(sent: &mpsc::Receiver<String>, cursor: Option<&str>) -> u64 {
        let e: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert!(matches!(e.request, Request::ListSessionsPage {
            limit: Some(100), archived: Some(false), query: None, cursor: c,
        } if c.as_deref() == cursor));
        assert!(sent.try_recv().is_err());
        e.id
    }

    fn page(a: &mut App, tx: &mpsc::Sender<ServerMessage>, id: u64, result: Value) {
        tx.send(ServerMessage::Response {
            id,
            ok: true,
            result: Some(result),
            error: None,
        })
        .unwrap();
        a.drain_daemon();
    }

    fn choice(a: &App) -> Option<&str> {
        let (query, selected) = a.switcher.as_ref()?;
        let m = a.switcher_matches(query);
        let pos = a.switcher_position(&m, *selected)?;
        Some(a.switcher_row(*m.get(pos)?).id)
    }

    fn open_off_page(
        a: &mut App,
        tx: &mpsc::Sender<ServerMessage>,
        sent: &mpsc::Receiver<String>,
    ) -> u64 {
        a.key(ctrl('k'));
        page(
            a,
            tx,
            next(sent, None),
            json!({"sessions":[row(3),row(2),row(1)],"total":3}),
        );
        assert_eq!(choice(a), Some("chat3"));
        a.key(key(KeyCode::Enter));
        assert_eq!(a.current.as_deref(), Some("chat3"));
        let requests: Vec<RequestEnvelope> = sent
            .try_iter()
            .map(|line| serde_json::from_str(&line).unwrap())
            .collect();
        assert!(
            matches!(&requests[0].request, Request::Subscribe {sessions:Some(ids),..} if ids==&["chat3"])
        );
        let (last, before) = requests.split_last().unwrap();
        assert!(
            matches!(&last.request, Request::GetSessionPage {id, limit: Some(100), ..} if id=="chat3")
        );
        assert!(before[1..].iter().all(|e| matches!(
            e.request,
            Request::ContextUsage { .. } | Request::RunMetrics { .. } | Request::PendingApprovals
        )));
        last.id
    }

    fn snapshot(running: bool) -> Value {
        json!({"session":row(3),"messages":[],"running":running,"latest_run":{"run_id":"existing"}})
    }

    #[test]
    fn ctrl_k_off_page_restores_run_controls_only_from_the_subscribed_snapshot() {
        for active in [true, false] {
            let (mut a, tx, sent) = fixture();
            a.set_session_running("chat3", !active);
            let read = open_off_page(&mut a, &tx, &sent);
            assert_ne!(a.running(), active);
            page(&mut a, &tx, read, snapshot(active));
            assert_eq!(a.running(), active);
            assert_eq!(a.live_run, Some(("existing".into(), !active)));
            assert_eq!(
                a.chat_send_mode(false),
                if active {
                    crate::SendMode::Steer
                } else {
                    crate::SendMode::Send
                }
            );
            assert!(sent.try_recv().is_err());
            assert_eq!(a.sessions, vec![row(1), row(2)]);
        }
    }

    #[test]
    fn ctrl_k_off_page_falls_back_only_for_unsupported_history() {
        for code in [formless_protocol::codes::UNSUPPORTED, "unavailable"] {
            let (mut a, tx, sent) = fixture();
            let read = open_off_page(&mut a, &tx, &sent);
            tx.send(ServerMessage::Response {
                id: read,
                ok: false,
                result: Some(json!({"code": code})),
                error: Some("history read failed".into()),
            })
            .unwrap();
            a.drain_daemon();
            if code == formless_protocol::codes::UNSUPPORTED {
                let fallback: RequestEnvelope =
                    serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
                assert!(matches!(fallback.request, Request::GetSession { id } if id == "chat3"));
                page(&mut a, &tx, fallback.id, snapshot(true));
                assert!(a.running());
            } else {
                assert!(!a.running());
            }
            assert!(sent.try_recv().is_err());
        }
    }

    #[test]
    fn ctrl_k_off_page_newer_run_events_supersede_the_snapshot_for_that_session_only() {
        for case in ["started", "paused", "finished", "foreign"] {
            let (mut a, tx, sent) = fixture();
            let read = open_off_page(&mut a, &tx, &sent);
            let event = match case {
                "started" => Event::RunStarted {
                    session_id: "chat3".into(),
                    run_id: "new".into(),
                },
                "finished" => Event::RunFinished {
                    session_id: "chat3".into(),
                    run_id: "existing".into(),
                    status: "completed".into(),
                },
                _ => Event::RunPaused {
                    session_id: if case == "foreign" { "chat1" } else { "chat3" }.into(),
                    run_id: "existing".into(),
                    error: "paused".into(),
                    explained: None,
                },
            };
            a.on_event(event);
            page(&mut a, &tx, read, snapshot(case != "started"));
            let active = matches!(case, "started" | "foreign");
            let run = if case == "started" { "new" } else { "existing" };
            assert_eq!(a.running(), active, "{case}");
            assert_eq!(a.live_run, Some((run.into(), !active)), "{case}");
            assert!(sent.try_iter().all(|line| matches!(
                serde_json::from_str::<RequestEnvelope>(&line)
                    .unwrap()
                    .request,
                Request::RunMetrics { .. } | Request::ListSessionsPage { .. }
            )));
        }
    }

    #[test]
    fn ctrl_k_off_page_missing_or_wrong_session_never_restores_run_controls() {
        for case in ["missing", "empty", "wrong", "mixed"] {
            let (mut a, tx, sent) = fixture();
            let origin = json!({"session_id":"origin","id":"previous","seq":1,"role":"user","content":"previous","created_at":""});
            a.messages
                .push(serde_json::from_value(origin.clone()).unwrap());
            let read = open_off_page(&mut a, &tx, &sent);
            assert!(a.messages.is_empty());
            let mut value = snapshot(true);
            match case {
                "empty" => value["session"] = Value::Null,
                "wrong" => value["session"] = json!(row(1)),
                "mixed" => value["messages"] = json!([origin]),
                _ => {}
            }
            let ok = case != "missing";
            tx.send(ServerMessage::Response {
                id: read,
                ok,
                result: ok.then_some(value),
                error: None,
            })
            .unwrap();
            a.drain_daemon();
            assert!(
                !a.running()
                    && a.live_run.is_none()
                    && a.current_session().is_none()
                    && a.messages.is_empty(),
                "{case}"
            );
            assert_eq!(
                a.notes.last().map(String::as_str),
                Some("selected Session is unavailable")
            );
            assert!(sent.try_recv().is_err());
        }
    }

    #[test]
    fn ctrl_k_off_page_retired_snapshot_cannot_survive_reselection_or_reconnect() {
        for case in ["reselect", "reconnect", "eof"] {
            let (mut a, tx, sent) = fixture();
            let read = open_off_page(&mut a, &tx, &sent);
            let response = ServerMessage::Response {
                id: read,
                ok: true,
                result: Some(snapshot(true)),
                error: None,
            };
            match case {
                "reselect" => {
                    a.switch_session("chat2".into());
                    a.switch_session("chat3".into());
                    assert!(
                        !a.pending_since.contains_key(&read)
                            && !a.run_state_reads.contains_key(&read)
                            && !a.retry_activity_reads.contains_key(&read)
                    );
                    tx.send(response).unwrap();
                }
                "reconnect" => {
                    let (client, _sent) = DaemonClient::recording();
                    let (_new_tx, rx) = mpsc::channel();
                    a.attach_daemon(client, rx);
                    assert!(tx.send(response).is_err());
                    assert!(a.run_state_reads.is_empty() && a.retry_activity_reads.is_empty());
                    assert!(!a.running() && a.live_run.is_none());
                    continue;
                }
                _ => {
                    tx.send(response).unwrap();
                    drop(tx);
                }
            }
            a.drain_daemon();
            assert!(
                !a.running() && a.live_run.is_none() && a.current_session().is_none(),
                "{case}"
            );
        }
    }

    #[test]
    fn ctrl_k_finds_fuzzy_active_201_beyond_normal_or_archived_sidebar() {
        for archived in [false, true] {
            let (mut a, tx, sent) = fixture();
            a.session_page_archived = archived.then_some(true);
            a.session_filter.quick = if archived { 2 } else { 0 };
            a.session_page_total = 201;
            a.sessions = (1..=200)
                .map(|i| SessionInfo { archived, ..row(i) })
                .collect();
            if archived {
                a.session_page_cursor = None;
                a.session_page_total = 200;
            }
            let sidebar = a.sessions.clone();
            let cursor = a.session_page_cursor.clone();
            a.session_idx = 7;
            a.key(ctrl('k'));
            a.paste("rfauth");
            assert_eq!(choice(&a), None);
            assert!(a.switcher_status().unwrap().contains("Loading"));
            for (start, prior, token) in [(1, None, "p2"), (101, Some("p2"), "p3")] {
                let id = next(&sent, prior);
                page(
                    &mut a,
                    &tx,
                    id,
                    json!({"sessions":(start..start+100).map(row).collect::<Vec<_>>(),"total":201,"next_cursor":token}),
                );
            }
            let last = next(&sent, Some("p3"));
            let target = SessionInfo {
                name: "Refactor auth".into(),
                tags: vec!["café".into(), "東京".into()],
                preview: Some("monthly sales csv".into()),
                ..row(201)
            };
            page(&mut a, &tx, last, json!({"sessions":[target],"total":201}));
            assert_eq!(a.switcher_status(), None);
            assert_eq!(choice(&a), Some("chat201"));
            for q in ["#caf東", "mscsv"] {
                let m = a.switcher_matches(q);
                assert_eq!(m.len(), 1);
                assert_eq!(a.switcher_row(m[0]).id, "chat201");
            }
            assert!(a.switcher_matches("searchable label").is_empty());
            assert_eq!(a.sessions, sidebar);
            assert_eq!(a.session_page_cursor, cursor);
            assert_eq!(a.session_page_archived, archived.then_some(true));
            assert_eq!(a.session_idx, 7);
            assert_eq!(a.session_filter.quick, if archived { 2 } else { 0 });
            assert_eq!(a.current.as_deref(), Some("origin"));
            assert_eq!(&a.input[..], "unsent");
            assert!(sent.try_recv().is_err());
            a.key(key(KeyCode::Enter));
            assert!(a.switcher.is_none() && a.switcher_catalog.is_none());
            assert_eq!(a.current.as_deref(), Some("chat201"));
            let requests: Vec<Request> = sent
                .try_iter()
                .map(|line| {
                    serde_json::from_str::<RequestEnvelope>(&line)
                        .unwrap()
                        .request
                })
                .collect();
            assert!(
                matches!(requests.first(),Some(Request::Subscribe{sessions:Some(ids),..}) if ids==&["chat201"])
            );
            assert!(
                matches!(requests.last(), Some(Request::GetSessionPage { id, limit: Some(100), .. }) if id == "chat201")
            );
        }
    }

    #[test]
    fn ctrl_k_new_pages_keep_explicit_identity_and_live_changes_win() {
        let (mut a, tx, sent) = fixture();
        a.key(ctrl('k'));
        let first = next(&sent, None);
        a.key(key(KeyCode::Down));
        assert_eq!(choice(&a), Some("chat1"));
        page(
            &mut a,
            &tx,
            first,
            json!({"sessions":[row(5),row(4)],"total":5,"next_cursor":"next"}),
        );
        let second = next(&sent, Some("next"));
        assert_eq!(choice(&a), Some("chat1"));
        a.on_event(Event::SessionDeleted { id: "chat1".into() });
        a.on_event(Event::SessionUpdated {
            session: SessionInfo {
                archived: true,
                ..row(2)
            },
        });
        a.on_event(Event::SessionUpdated {
            session: SessionInfo {
                name: "Renamed".into(),
                ..row(3)
            },
        });
        page(
            &mut a,
            &tx,
            second,
            json!({"sessions":[row(3),row(2),row(1)],"total":5}),
        );
        assert_eq!(a.switcher_count(), 3);
        assert_eq!(a.switcher_matches("Renamed").len(), 1);
        assert_eq!(choice(&a), None);
        a.key(key(KeyCode::Enter));
        assert!(sent.try_recv().is_err());
        assert_eq!(a.current.as_deref(), Some("origin"));
        a.key(key(KeyCode::Home));
        assert_eq!(choice(&a), Some("chat5"));
        a.paste("Renamed");
        assert_eq!(choice(&a), Some("chat3"));
        a.key(key(KeyCode::Enter));
        assert_eq!(a.current.as_deref(), Some("chat3"));
    }

    #[test]
    fn ctrl_k_bounds_each_opening_and_preserves_keyboard_actions() {
        let (mut a, tx, sent) = fixture();
        a.key(ctrl('k'));
        let mut cursor: Option<String> = None;
        for p in 0..4 {
            let id = next(&sent, cursor.as_deref());
            cursor = Some(format!("page-{}", p + 2));
            let rows: Vec<_> = (1 + p * 100..=100 + p * 100).map(row).collect();
            page(
                &mut a,
                &tx,
                id,
                json!({"sessions":rows,"total":401,"next_cursor":cursor}),
            );
        }
        assert!(a.switcher_status().unwrap().contains("400"));
        assert_eq!(a.switcher_count(), 400);
        a.key(key(KeyCode::PageDown));
        assert_eq!(choice(&a), Some("chat390"));
        a.key(key(KeyCode::End));
        assert_eq!(choice(&a), Some("chat1"));
        a.key(ctrl('s'));
        a.key(ctrl('v'));
        assert_eq!(choice(&a), Some("chat1"));
        a.paste("new\r\nchat");
        a.key(ctrl('w'));
        assert_eq!(a.switcher.as_ref().unwrap().0, "new ");
        a.key(ctrl('u'));
        a.paste("new title");
        assert!(sent.try_recv().is_err());
        a.key(ctrl('n'));
        let e: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        assert!(matches!(e.request,Request::CreateSession{name:Some(s)} if s=="new title"));
        assert!(a.switcher.is_none() && a.switcher_catalog.is_none());
        assert_eq!(&a.input[..], "unsent");
    }

    #[test]
    fn ctrl_k_retires_reads_on_reopen_escape_context_change_and_disconnect() {
        for action in ["new", "escape", "view", "session", "disconnect"] {
            let (mut a, tx, sent) = fixture();
            a.key(ctrl('k'));
            let id = next(&sent, None);
            let late = json!({"sessions":[row(42)],"total":2,"next_cursor":"late"});
            match action {
                "new" => a.key(ctrl('k')),
                "escape" => a.key(key(KeyCode::Esc)),
                "view" => a.view = View::Chat,
                "session" => a.current = Some("another".into()),
                _ => {
                    tx.send(ServerMessage::Response {
                        id,
                        ok: true,
                        result: Some(late),
                        error: None,
                    })
                    .unwrap();
                    drop(tx);
                    a.drain_daemon();
                    assert!(a.switcher.is_none() && a.switcher_catalog.is_none());
                    assert!(sent.try_recv().is_err());
                    continue;
                }
            }
            if action == "new" {
                let fresh = next(&sent, None);
                assert_ne!(fresh, id);
            }
            page(&mut a, &tx, id, late);
            assert!(!a.pending.contains_key(&id) && !a.pending_since.contains_key(&id));
            assert_eq!(a.switcher.is_some(), action == "new");
            assert!(a.switcher_matches("42").is_empty());
            assert!(sent.try_recv().is_err());
        }
    }

    #[test]
    fn ctrl_k_rejects_invalid_or_unavailable_reads_without_full_list_fallback() {
        let (mut a, tx, sent) = fixture();
        a.key(ctrl('k'));
        let first = next(&sent, None);
        page(
            &mut a,
            &tx,
            first,
            json!({"sessions":[row(3)],"total":4,"next_cursor":"same"}),
        );
        let id = next(&sent, Some("same"));
        page(
            &mut a,
            &tx,
            id,
            json!({"sessions":[row(4)],"total":4,"next_cursor":"same"}),
        );
        assert!(a.switcher_status().unwrap().contains("unavailable"));
        assert_eq!(a.switcher_count(), 3);
        for bad in [
            json!({"sessions":[row(3),row(3)],"total":2}),
            json!({"sessions":[SessionInfo{archived:true,..row(3)}],"total":1}),
            json!({"sessions":[row(3)],"total":2}),
            json!({"sessions":[],"total":6,"next_cursor":"bad"}),
            json!({"sessions":(3..104).map(row).collect::<Vec<_>>(),"total":101}),
            Value::Null,
        ] {
            a.key(ctrl('k'));
            let id = next(&sent, None);
            page(&mut a, &tx, id, bad);
            assert!(a.switcher_status().unwrap().contains("unavailable"));
            assert_eq!(a.switcher_count(), 2);
        }
        a.key(ctrl('k'));
        let id = next(&sent, None);
        tx.send(formless_protocol::unsupported(id, "list_sessions_page"))
            .unwrap();
        a.drain_daemon();
        assert!(a.switcher_status().unwrap().contains("unavailable"));
        assert!(sent.try_recv().is_err());
        a.key(ctrl('k'));
        let id = next(&sent, None);
        a.pending_since.insert(
            id,
            Instant::now() - REQUEST_DEADLINE - Duration::from_secs(1),
        );
        a.expire_pending();
        assert!(a.switcher_status().unwrap().contains("unavailable"));
        a.key(key(KeyCode::Esc));
        a.session_page_cursor = None;
        a.key(ctrl('k'));
        assert_eq!(a.switcher_status(), None);
        assert!(sent.try_recv().is_err());
        assert_eq!(choice(&a), Some("chat2"));
    }
    #[test]
    fn ctrl_k_enter_uses_the_chosen_identity_and_retires_the_next_page() {
        let (mut a, tx, sent) = fixture();
        a.session_page_loading = true;
        a.session_page_cursor = None;
        a.session_page_generation = 12;
        a.key(ctrl('k'));
        let first = next(&sent, None);
        a.key(key(KeyCode::Down));
        assert_eq!(choice(&a), Some("chat1"));
        page(
            &mut a,
            &tx,
            first,
            json!({"sessions":[row(4),row(3)],"total":4,"next_cursor":"tail"}),
        );
        let second = next(&sent, Some("tail"));
        assert_eq!(a.switcher_position(&a.switcher_matches(""), 1), Some(3));
        a.key(key(KeyCode::Enter));
        assert_eq!(a.current.as_deref(), Some("chat1"));
        assert!(
            a.pending
                .values()
                .any(|kind| matches!(kind, crate::Pending::GetSessionPage { .. })),
            "an on-page selection keeps its ordinary read"
        );
        assert!(!a.pending.contains_key(&second) && !a.pending_since.contains_key(&second));
        page(
            &mut a,
            &tx,
            second,
            json!({"sessions":[row(2),row(1)],"total":4}),
        );
        assert!(a.switcher.is_none() && a.switcher_catalog.is_none());
        assert!(a.session_page_loading);
        assert_eq!(a.session_page_generation, 12);
        assert_eq!(a.sessions, vec![row(1), row(2)]);
        assert_eq!(a.current.as_deref(), Some("chat1"));
    }
    #[test]
    fn ctrl_k_overflow_retires_only_the_lookup_and_never_revives_late_rows() {
        let (mut a, tx, sent) = fixture();
        a.refresh_session_list();
        let sidebar: RequestEnvelope = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
        a.key(ctrl('k'));
        let id = next(&sent, None);
        page(
            &mut a,
            &tx,
            id,
            json!({"sessions":[row(3)],"total":4,"next_cursor":"next"}),
        );
        let outstanding = next(&sent, Some("next"));
        a.key(key(KeyCode::Home));
        assert_eq!(choice(&a), Some("chat3"));
        // The first live ID is a tombstone. All other live IDs are new rows.
        a.switcher_change("chat4", None);
        for i in 10..409 {
            let s = row(i);
            a.switcher_change(&s.id, Some(&s));
        }
        a.switcher_change("chat4", None);
        assert!(a.pending.contains_key(&outstanding));
        let renamed = SessionInfo {
            name: "Updated".into(),
            ..row(3)
        };
        a.switcher_change(&renamed.id, Some(&renamed));
        assert!(a.switcher_status().unwrap().contains("unavailable"));
        assert!(
            !a.pending.contains_key(&outstanding) && !a.pending_since.contains_key(&outstanding)
        );
        assert!(a.pending.contains_key(&sidebar.id) && a.pending_since.contains_key(&sidebar.id));
        page(
            &mut a,
            &tx,
            outstanding,
            json!({"sessions":[row(4),row(1),row(2)],"total":4}),
        );
        for i in 410..910 {
            let s = row(i);
            a.switcher_change(&s.id, Some(&s));
        }
        let c = a.switcher_catalog.as_ref().unwrap();
        assert_eq!(c.changed.len(), 400);
        assert_eq!(c.rows.len(), 402);
        assert!(!c.rows.iter().any(|s| s.id == "chat4"));
        assert_eq!(choice(&a), Some("chat3"));
        assert_eq!(a.switcher_matches("Updated").len(), 1);
        a.switcher_change("chat1", None);
        assert_eq!(a.switcher_count(), 401);
        assert_eq!(a.sessions, vec![row(1), row(2)]);
        assert!(sent.try_recv().is_err());
        a.key(key(KeyCode::Enter));
        assert_eq!(a.current.as_deref(), Some("chat3"));
    }
}
