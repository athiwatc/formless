//! A mark belongs to an exact Session, not its transient position in a page.
use formless_protocol::SessionInfo;
use std::collections::{BTreeMap, HashSet};

struct Details {
    archived: bool,
    tags: Vec<String>,
    event_during_page: Option<u64>,
}

impl From<&SessionInfo> for Details {
    fn from(row: &SessionInfo) -> Self {
        Self {
            archived: row.archived,
            tags: row.tags.clone(),
            event_during_page: None,
        }
    }
}

#[derive(Default)]
pub(super) struct Marks {
    // None retains the user's selection but requires explicit reselection.
    // A later page, restore, or new connection must not reauthorize it.
    rows: BTreeMap<String, Option<Details>>,
    revision: u64,
    awaiting_catalog: bool,
    legacy_read: Option<(u64, u64)>,
}

impl Marks {
    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
    pub(super) fn contains(&self, id: &str) -> bool {
        self.rows.contains_key(id)
    }

    pub(super) fn invalidate_prompt(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn clear(&mut self) {
        self.invalidate_prompt();
        self.rows.clear();
    }

    pub(super) fn toggle(&mut self, row: &SessionInfo) -> bool {
        if self.rows.remove(&row.id).is_none() {
            if self.awaiting_catalog {
                return false;
            }
            self.legacy_read = None;
            self.rows.insert(row.id.clone(), Some(row.into()));
        }
        self.invalidate_prompt();
        true
    }

    pub(super) fn disconnect(&mut self) {
        self.legacy_read = None;
        self.awaiting_catalog = true;
        self.invalidate_prompt();
        for row in self.rows.values_mut() {
            *row = None;
        }
    }

    pub(super) fn deleted(&mut self, id: &str) {
        if let Some(row) = self.rows.get_mut(id) {
            if row.is_some() {
                self.legacy_read = None;
            }
            *row = None;
        }
    }

    pub(super) fn update(&mut self, row: &SessionInfo, page: Option<u64>) {
        if let Some(Some(mark)) = self.rows.get_mut(&row.id) {
            if mark.archived != row.archived || mark.tags != row.tags {
                self.legacy_read = None;
            }
            *mark = row.into();
            mark.event_during_page = page;
        }
    }

    // Tour and older-daemon reads are unpaged. While marks exist only the
    // latest same-generation read may replace their catalog, and not after
    // a conflicting live update or a newer page.
    pub(super) fn legacy_requested(&mut self, id: u64, generation: u64) {
        self.legacy_read = Some((id, generation));
    }

    pub(super) fn accepts_legacy(&self, id: u64, generation: u64, page_loading: bool) -> bool {
        self.is_empty() || (!page_loading && self.legacy_read == Some((id, generation)))
    }

    pub(super) fn catalog(&mut self, rows: &[SessionInfo], generation: u64, complete: bool) {
        self.legacy_read = None;
        self.awaiting_catalog = false;
        if self.is_empty() {
            return;
        }
        for row in rows {
            let Some(slot) = self.rows.get_mut(&row.id) else {
                continue;
            };
            let Some(mark) = slot else { continue };
            // Tags and archive changes don't advance Session.updated_at.
            // Conflicting live and in-flight page values have no safe order.
            if mark.event_during_page == Some(generation)
                && (mark.tags != row.tags || mark.archived != row.archived)
            {
                *slot = None;
            } else {
                *mark = row.into();
            }
        }
        if complete {
            let loaded: HashSet<_> = rows.iter().map(|row| row.id.as_str()).collect();
            for (id, mark) in &mut self.rows {
                if !loaded.contains(id.as_str()) {
                    *mark = None;
                }
            }
        }
    }

    // Keep the catalog's order where known, then include every off-page
    // mark once, in stable order. Never dispatch a visible subset.
    pub(super) fn selection(&self, rows: &[SessionInfo]) -> Option<(u64, Vec<String>)> {
        if self.rows.is_empty() || self.rows.values().any(Option::is_none) {
            return None;
        }
        let mut remaining: std::collections::BTreeSet<_> = self.rows.keys().collect();
        let mut ids: Vec<_> = rows
            .iter()
            .filter(|s| remaining.remove(&s.id))
            .map(|s| s.id.clone())
            .collect();
        ids.extend(remaining.into_iter().cloned());
        Some((self.revision, ids))
    }

    pub(super) fn valid(&self, revision: u64, ids: &[String]) -> bool {
        self.revision == revision
            && !ids.is_empty()
            && ids.len() == self.rows.len()
            && ids
                .iter()
                .all(|id| self.rows.get(id).is_some_and(Option::is_some))
    }

    pub(super) fn all_archived(&self) -> bool {
        self.rows
            .values()
            .all(|mark| mark.as_ref().is_some_and(|m| m.archived))
    }

    pub(super) fn tags(&self, id: &str) -> Option<Vec<String>> {
        Some(self.rows.get(id)?.as_ref()?.tags.clone())
    }
}
