//! Bounded, editor-independent undo and kill-ring storage.
//!
//! Snapshots belong to the editor: in particular a collapsed paste's backing
//! text must be included, not just its visible placeholder. Limits cover
//! retained payload; the live draft itself is never truncated to fit history.
use std::collections::VecDeque;

const HISTORY_ENTRIES: usize = 128;
const HISTORY_BYTES: usize = 16 * 1024 * 1024;
const RING_ENTRIES: usize = 16;
const RING_BYTES: usize = 1024 * 1024;

pub(crate) trait Snapshot: Clone {
    fn retained_bytes(&self) -> usize;
}

#[derive(Debug, PartialEq)]
pub(crate) enum Restore<T> {
    Value(T),
    Empty,
    BudgetRefused,
}

#[derive(Debug, Clone)]
struct Entry<T> {
    value: T,
    bytes: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct History<T> {
    undo: VecDeque<Entry<T>>,
    redo: VecDeque<Entry<T>>,
    bytes: usize,
    typing: bool,
}

impl<T> Default for History<T> {
    fn default() -> Self {
        Self {
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            bytes: 0,
            typing: false,
        }
    }
}

impl<T: Snapshot> History<T> {
    pub(crate) fn coalesces(&self, typing: bool) -> bool {
        typing && self.typing
    }

    /// Call BEFORE a real mutation. Adjacent typing calls share one undo
    /// point; navigation, commands and programmatic replacements break it.
    pub(crate) fn before_edit(&mut self, current: &T, typing: bool) {
        for entry in self.redo.drain(..) {
            self.bytes -= entry.bytes;
        }
        if !typing || !self.typing {
            let bytes = current.retained_bytes();
            if bytes <= HISTORY_BYTES {
                self.undo.push_back(Entry {
                    value: current.clone(),
                    bytes,
                });
                self.bytes += bytes;
            } else {
                // Keeping older snapshots would jump across an unrecordable
                // edit, so make this an explicit history boundary instead.
                self.undo.clear();
                self.bytes = 0;
            }
        }
        self.typing = typing;
        self.trim();
    }

    pub(crate) fn break_group(&mut self) {
        self.typing = false;
    }

    pub(crate) fn undo(&mut self, current: &T) -> Restore<T> {
        if self.undo.is_empty() {
            self.break_group();
            return Restore::Empty;
        }
        if current.retained_bytes() > HISTORY_BYTES {
            return Restore::BudgetRefused;
        }
        self.break_group();
        let entry = self.undo.pop_back().expect("checked undo entry");
        self.bytes -= entry.bytes;
        self.push_current(current, false);
        Restore::Value(entry.value)
    }

    pub(crate) fn redo(&mut self, current: &T) -> Restore<T> {
        if self.redo.is_empty() {
            self.break_group();
            return Restore::Empty;
        }
        if current.retained_bytes() > HISTORY_BYTES {
            return Restore::BudgetRefused;
        }
        self.break_group();
        let entry = self.redo.pop_back().expect("checked redo entry");
        self.bytes -= entry.bytes;
        self.push_current(current, true);
        Restore::Value(entry.value)
    }

    fn push_current(&mut self, current: &T, undo: bool) {
        let bytes = current.retained_bytes();
        if bytes <= HISTORY_BYTES {
            let entry = Entry {
                value: current.clone(),
                bytes,
            };
            if undo {
                self.undo.push_back(entry);
            } else {
                self.redo.push_back(entry);
            }
            self.bytes += bytes;
        }
        self.trim();
    }

    fn trim(&mut self) {
        while self.bytes > HISTORY_BYTES || self.undo.len() + self.redo.len() > HISTORY_ENTRIES {
            // Preserve the next redo, rather than its furthest future state.
            let oldest = self.undo.pop_front().or_else(|| self.redo.pop_front());
            let Some(entry) = oldest else {
                break;
            };
            self.bytes -= entry.bytes;
        }
    }
}

/// A recalled literal is not necessarily server-authored. Only the
/// private editing surface carries this metadata, never the clipboard.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CutIntent {
    pub(crate) literal: bool,
    pub(crate) mcp_preview: bool,
}

impl CutIntent {
    pub(crate) fn joined(self, other: Self) -> Self {
        Self {
            literal: self.literal || other.literal,
            mcp_preview: self.mcp_preview || other.mcp_preview,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct KillRing {
    entries: VecDeque<(String, CutIntent)>,
    bytes: usize,
}

impl KillRing {
    #[cfg(test)]
    pub(crate) fn push(&mut self, text: String) {
        self.push_with_intent(text, CutIntent::default());
    }
    /// The existing bounded entry also retains whether its bytes are message
    /// data. Identical bytes with different origins remain distinct entries.
    fn push_with_intent(&mut self, text: String, intent: CutIntent) -> bool {
        if text.is_empty() {
            return true;
        }
        if text.len() > RING_BYTES {
            return false;
        }
        if self
            .entries
            .front()
            .is_some_and(|(previous, origin)| previous == &text && *origin == intent)
        {
            return true;
        }
        self.bytes += text.len();
        self.entries.push_front((text, intent));
        while self.bytes > RING_BYTES || self.entries.len() > RING_ENTRIES {
            self.bytes -= self
                .entries
                .pop_back()
                .expect("nonempty over-budget ring")
                .0
                .len();
        }
        true
    }
    /// False means this cut was not retained. In particular a failed join
    /// leaves every existing entry and its intent untouched.
    pub(crate) fn kill(
        &mut self,
        text: String,
        prepend: bool,
        consecutive: bool,
        intent: CutIntent,
    ) -> bool {
        if !consecutive || self.entries.is_empty() {
            return self.push_with_intent(text, intent);
        }
        if self
            .entries
            .front()
            .unwrap()
            .0
            .len()
            .saturating_add(text.len())
            > RING_BYTES
        {
            return false;
        }
        let (previous, previous_intent) = self.entries.pop_front().expect("nonempty ring");
        self.bytes -= previous.len();
        self.push_with_intent(
            if prepend {
                text + &previous
            } else {
                previous + &text
            },
            intent.joined(previous_intent),
        )
    }
    pub(crate) fn get(&self, index: usize) -> Option<&str> {
        if self.entries.is_empty() {
            None
        } else {
            Some(&self.entries[index % self.entries.len()].0)
        }
    }
    pub(crate) fn intent(&self, index: usize) -> CutIntent {
        if self.entries.is_empty() {
            CutIntent::default()
        } else {
            self.entries[index % self.entries.len()].1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Clone, Debug, PartialEq)]
    struct Draft(String, usize);
    impl Snapshot for Draft {
        fn retained_bytes(&self) -> usize {
            self.0.len()
        }
    }
    fn draft(s: &str, cursor: usize) -> Draft {
        Draft(s.into(), cursor)
    }

    #[test]
    fn typing_groups_restore_cursor_and_branching_discards_redo() {
        let mut h = History::default();
        h.before_edit(&draft("", 0), true);
        h.before_edit(&draft("é", 2), true);
        h.break_group();
        h.before_edit(&draft("é文", 2), true);
        assert_eq!(h.undo(&draft("é!文", 3)), Restore::Value(draft("é文", 2)));
        assert_eq!(h.undo(&draft("é文", 2)), Restore::Value(draft("", 0)));
        assert_eq!(h.redo(&draft("", 0)), Restore::Value(draft("é文", 2)));
        h.before_edit(&draft("é文", 2), false);
        assert_eq!(h.redo(&draft("new", 3)), Restore::Empty);
    }

    #[test]
    fn oversized_reverse_snapshot_refuses_without_consuming_either_stack() {
        let mut history = History::default();
        history.before_edit(&draft("first", 1), false);
        history.before_edit(&draft("second", 2), true);
        assert_eq!(
            history.undo(&draft("current", 3)),
            Restore::Value(draft("second", 2))
        );
        let before = format!("{history:?}");
        let huge = draft(&"x".repeat(HISTORY_BYTES + 1), 7);
        assert_eq!(history.undo(&huge), Restore::BudgetRefused);
        assert_eq!(format!("{history:?}"), before);
        assert_eq!(history.redo(&huge), Restore::BudgetRefused);
        assert_eq!(format!("{history:?}"), before);
        assert_eq!(
            history.redo(&draft("second", 2)),
            Restore::Value(draft("current", 3))
        );
        assert_eq!(
            history.undo(&draft("current", 3)),
            Restore::Value(draft("second", 2))
        );
        let mut empty: History<Draft> = History::default();
        assert_eq!(empty.undo(&huge), Restore::Empty);
        assert_eq!(empty.redo(&huge), Restore::Empty);
        let mut exact = History::default();
        exact.before_edit(&draft("small", 0), false);
        let at_limit = draft(&"x".repeat(HISTORY_BYTES), 1);
        assert_eq!(exact.undo(&at_limit), Restore::Value(draft("small", 0)));
        assert_eq!(exact.redo(&draft("small", 0)), Restore::Value(at_limit));
        assert!(exact.bytes <= HISTORY_BYTES);
    }

    #[test]
    fn retained_count_and_payload_are_bounded_in_both_directions() {
        let mut h = History::default();
        for n in 0..300 {
            h.before_edit(&draft(&n.to_string(), 0), false);
        }
        assert_eq!(h.undo.len(), HISTORY_ENTRIES);
        for _ in 0..64 {
            h.undo(&draft("current", 0));
        }
        assert!(h.undo.len() + h.redo.len() <= HISTORY_ENTRIES);
        let huge = Draft("x".repeat(HISTORY_BYTES + 1), 0);
        h.before_edit(&huge, false);
        assert!(h.undo.is_empty() && h.redo.is_empty());
        assert_eq!(h.bytes, 0);
    }

    #[test]
    fn kill_ring_cycles_unicode_and_bounds_without_splitting_text() {
        let mut ring = KillRing::default();
        ring.push("ไทย👩🏽‍💻".into());
        ring.push("中文".into());
        assert_eq!(ring.get(0), Some("中文"));
        assert_eq!(ring.get(1), Some("ไทย👩🏽‍💻"));
        assert_eq!(ring.get(2), Some("中文"));
        for n in 0..30 {
            ring.push(n.to_string());
        }
        assert_eq!(ring.entries.len(), RING_ENTRIES);
        let before = ring.entries.clone();
        let bytes = ring.bytes;
        ring.push("x".repeat(RING_BYTES + 1));
        assert_eq!(ring.entries, before);
        assert_eq!(ring.bytes, bytes);
    }

    #[test]
    fn mcp_prompt_ring_retains_distinct_origins_and_joins_in_both_orders() {
        let ordinary = CutIntent {
            literal: true,
            mcp_preview: false,
        };
        let preview = CutIntent {
            mcp_preview: true,
            ..ordinary
        };
        let mut ring = KillRing::default();
        for intent in [ordinary, preview, preview] {
            assert!(ring.kill("Notes".into(), false, false, intent));
        }
        assert_eq!(ring.entries.len(), 2);
        assert_eq!(ring.intent(0), preview);
        assert_eq!(ring.intent(1), ordinary);
        assert_eq!(ring.intent(2), preview);
        assert!(ring.kill(" today".into(), false, true, ordinary));
        assert_eq!(ring.get(0), Some("Notes today"));
        assert_eq!(ring.intent(0), preview);
        assert!(ring.kill("week".into(), false, false, ordinary));
        assert!(ring.kill("This ".into(), true, true, preview));
        assert_eq!(ring.get(0), Some("This week"));
        assert_eq!(ring.intent(0), preview);
        let before = ring.entries.clone();
        assert!(!ring.kill("x".repeat(RING_BYTES), false, true, ordinary));
        assert_eq!(ring.entries, before);
    }

    #[test]
    fn failed_cuts_preserve_entries_and_normal_coalescing_keeps_text_and_intent() {
        let mut ring = KillRing::default();
        let typed = CutIntent::default();
        let literal = CutIntent {
            literal: true,
            ..typed
        };
        assert!(ring.kill("older ไทย".into(), false, false, literal));
        assert!(ring.kill("new 🦀".into(), false, false, typed));
        let before = ring.entries.clone();
        let bytes = ring.bytes;
        for consecutive in [false, true] {
            assert!(!ring.kill("x".repeat(RING_BYTES + 1), false, consecutive, literal));
            assert_eq!(ring.entries, before);
            assert_eq!(ring.bytes, bytes);
        }
        assert!(ring.kill(" tail".into(), false, true, literal));
        assert_eq!(ring.get(0), Some("new 🦀 tail"));
        assert_eq!(ring.intent(0), literal);
        assert!(ring.kill("head ".into(), true, true, typed));
        assert_eq!(ring.get(0), Some("head new 🦀 tail"));
        assert_eq!(ring.get(1), Some("older ไทย"));
        let before = ring.entries.clone();
        let bytes = ring.bytes;
        assert!(!ring.kill("y".repeat(RING_BYTES - 5), true, true, typed));
        assert_eq!(ring.entries, before);
        assert_eq!(ring.bytes, bytes);
        assert!(ring.entries.len() <= RING_ENTRIES && ring.bytes <= RING_BYTES);
    }
}
