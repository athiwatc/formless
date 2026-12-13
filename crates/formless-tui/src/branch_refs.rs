//! Resolve only the operands of /compare and /summarise-branch. A partially
//! loaded sidebar cannot establish that a name or ID prefix is unique.
use super::{session_ui, App, Pending, View};
use formless_protocol::{Request, SessionListPage};
use std::collections::HashMap;

const PAGE: usize = 50;
const MAX_PAGES: usize = 4;
const UNVERIFIED: &str =
    "Couldn't verify that Session; refresh /sessions or use a full Session ID.";

#[derive(Clone)]
pub(super) enum Operand {
    Left { right: String },
    Right { left: String },
    Source { target: String },
}

#[derive(Clone)]
pub(super) struct Lookup {
    operand: Operand,
    query: String,
    // Keep only identities; filtered matches can include previews and tags.
    names: HashMap<String, String>,
    total: Option<i64>,
    cursors: Vec<String>,
    current: Option<String>,
    view: View,
    serial: u64,
    catalog: u64,
    comparison: u64,
    summary: u64,
    draft: String,
}

impl Lookup {
    pub(super) fn current(&self, app: &App) -> bool {
        app.client.is_some()
            && app.offline.is_none()
            && self.current == app.current
            && self.view == app.view
            && self.serial == app.search_serial
            && self.catalog == app.session_page_generation
            && self.comparison == app.session_comparison_revision
            && self.summary == app.branch_summary.generation
            && self.draft == app.input[..]
    }

    fn send(self, app: &mut App) {
        let req = Request::ListSessionsPage {
            query: Some(self.query.clone()),
            archived: None,
            limit: Some(PAGE),
            cursor: self.cursors.last().cloned(),
        };
        app.request(Pending::SessionReference(Box::new(self)), req);
    }

    fn accept(&mut self, page: SessionListPage) -> bool {
        if page.sessions.len() > PAGE
            || self
                .total
                .replace(page.total)
                .is_some_and(|n| n != page.total)
            || (page.sessions.is_empty() && page.next_cursor.is_some())
        {
            return false;
        }
        for row in page.sessions {
            if row.id.is_empty() || self.names.insert(row.id, row.name).is_some() {
                return false;
            }
        }
        let seen = self.names.len() as i64;
        if let Some(cursor) = page.next_cursor {
            if seen >= page.total || cursor.is_empty() || self.cursors.contains(&cursor) {
                return false;
            }
            self.cursors.push(cursor);
        } else if seen != page.total {
            return false;
        }
        true
    }

    // Early paged daemons did not filter by ID, with no capability flag.
    // Reject a missing visible candidate, but we cannot detect an unseen
    // short-prefix collision on those builds. Prefer a full Session ID.
    fn accounts_for_loaded(&self, app: &App) -> bool {
        let folded = self.query.to_lowercase();
        app.sessions.iter().all(|s| {
            (!s.id.starts_with(&self.query) && s.name.to_lowercase() != folded)
                || self.names.get(&s.id) == Some(&s.name)
        })
    }

    pub(super) fn received(mut self, app: &mut App, result: serde_json::Value) {
        let Ok(page) = serde_json::from_value::<SessionListPage>(result) else {
            app.notes.push(UNVERIFIED.into());
            return;
        };
        let more = page.next_cursor.is_some();
        if !self.accept(page) {
            app.notes.push(UNVERIFIED.into());
        } else if self.names.contains_key(&self.query) {
            app.use_session_operand(self.operand, Ok(self.query));
        } else if !more {
            if !self.accounts_for_loaded(app) {
                app.notes.push(UNVERIFIED.into());
                return;
            }
            let resolved = session_ui::resolve_names(&self.names, &self.query);
            app.use_session_operand(self.operand, resolved);
        } else if self.cursors.len() >= MAX_PAGES {
            app.notes
                .push("Too many Session matches; use a full Session ID.".into());
        } else {
            self.send(app);
        }
    }
}

impl App {
    pub(super) fn retire_session_reference(&mut self) -> bool {
        let before = self.pending.len();
        self.pending.retain(|id, kind| {
            if matches!(kind, Pending::SessionReference(_)) {
                self.pending_since.remove(id);
                return false;
            }
            true
        });
        before != self.pending.len()
    }

    pub(super) fn resolve_session_operand(&mut self, query: &str, operand: Operand) {
        let partial = self.session_page_loading
            || self.session_page_cursor.is_some()
            || self.session_page_archived.is_some()
            || (self.session_page_generation != 0
                && self.session_page_total != self.sessions.len() as i64);
        if query.is_empty() || !partial || self.sessions.iter().any(|s| s.id == query) {
            self.use_session_operand(operand, session_ui::resolve(&self.sessions, query));
        } else if self.client.is_none() || self.offline.is_some() {
            self.notes.push(UNVERIFIED.into());
        } else {
            Lookup {
                operand,
                query: query.to_owned(),
                names: HashMap::new(),
                total: None,
                cursors: Vec::new(),
                current: self.current.clone(),
                view: self.view,
                serial: self.search_serial,
                catalog: self.session_page_generation,
                comparison: self.session_comparison_revision,
                summary: self.branch_summary.generation,
                draft: self.input.to_string(),
            }
            .send(self);
        }
    }

    fn use_session_operand(&mut self, operand: Operand, resolved: Result<String, String>) {
        let id = match resolved {
            Ok(id) => id,
            Err(error) => {
                self.notes.push(error);
                return;
            }
        };
        match operand {
            Operand::Left { right } => {
                self.resolve_session_operand(&right, Operand::Right { left: id })
            }
            Operand::Right { left } => self.request(
                Pending::CompareSessions {
                    revision: self.session_comparison_revision,
                    left: left.clone(),
                    right: id.clone(),
                },
                Request::CompareSessions { left, right: id },
            ),
            Operand::Source { target } => {
                if id == target {
                    self.notes
                        .push("Choose another source branch for this target Session.".into());
                    return;
                }
                if self.offline.is_some() || self.client.is_none() {
                    self.notes
                        .push("Reconnect before generating a branch summary.".into());
                    return;
                }
                self.hunk_review.clear();
                self.branch_summary.intent = Some((id.clone(), target.clone()));
                self.notes.push("Generating branch summary for review… Esc closes review. Started generation may finish and record usage.".into());
                self.request(
                    Pending::InspectBranchSummary {
                        generation: self.branch_summary.generation,
                        source_id: id.clone(),
                        target_id: target.clone(),
                    },
                    Request::InspectBranchSummary {
                        source_id: id,
                        target_id: target,
                    },
                );
            }
        }
    }
}
