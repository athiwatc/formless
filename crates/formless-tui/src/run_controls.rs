//! Readback of per-Run controls. Never carry a verdict onto a newer Run,
//! or release a pending /limit because an older terminal event arrived.
use formless_protocol::RunStepLimit;
use ratatui::text::Line;
use serde_json::Value;

#[derive(Default)]
pub(super) struct RunControls {
    rating: Option<(String, String)>,
    pub(super) step_limit: Option<RunStepLimit>,
}

impl RunControls {
    pub(super) fn snapshot(result: &Value) -> Self {
        let mut state = Self {
            rating: None,
            step_limit: serde_json::from_value(result["step_limit"].clone()).ok(),
        };
        state.rated(&result["last_finished_run"]);
        state
    }

    pub(super) fn rated(&mut self, result: &Value) {
        let Some(run) = result["run_id"].as_str() else {
            return;
        };
        match result["rating"].as_str() {
            Some(rating @ ("good" | "bad")) => self.rating = Some((run.into(), rating.into())),
            Some("") if self.rating.as_ref().is_some_and(|(id, _)| id == run) => self.rating = None,
            _ => {}
        }
    }

    pub(super) fn displayed_rating_run(&self) -> Option<String> {
        self.rating.as_ref().map(|(run, _)| run.clone())
    }

    pub(super) fn backend_changed(&mut self, backend: &formless_protocol::MainChatBackend) {
        if let Some(cap) = &mut self.step_limit {
            cap.next_harness =
                matches!(backend, formless_protocol::MainChatBackend::Harness { .. });
            // An in-flight Run retains its admitted backend.
            if cap.run_id.is_none() {
                let configured = cap.max_steps.or(cap.harness_steps);
                if cap.next_harness {
                    cap.max_steps = None;
                    cap.harness_steps = configured;
                } else {
                    cap.max_steps = configured;
                    cap.harness_steps = None;
                }
            }
        }
    }

    fn restore_profile(&mut self) {
        self.step_limit = self.step_limit.as_ref().and_then(|cap| {
            let steps = cap.profile_steps?;
            Some(RunStepLimit {
                run_id: None,
                max_steps: (!cap.next_harness).then_some(steps),
                profile_steps: Some(steps),
                waived: false,
                harness_steps: cap.next_harness.then_some(steps),
                next_harness: cap.next_harness,
            })
        });
    }

    pub(super) fn started(&mut self, run: &str) {
        if self
            .step_limit
            .as_ref()
            .and_then(|cap| cap.run_id.as_deref())
            .is_some_and(|id| id != run)
        {
            self.restore_profile();
        }
        if let Some(cap) = &mut self.step_limit {
            cap.run_id = Some(run.into());
        }
    }

    pub(super) fn ended(&mut self, run: &str, status: &str) {
        if self
            .step_limit
            .as_ref()
            .and_then(|cap| cap.run_id.as_deref())
            == Some(run)
        {
            self.restore_profile();
        }
        if status != "paused" && self.rating.as_ref().is_some_and(|(id, _)| id != run) {
            self.rating = None;
        }
    }

    pub(super) fn line(&self) -> Option<Line<'static>> {
        let mut labels = vec![];
        if let Some((_, rating)) = &self.rating {
            labels.push(format!("Last finished Run: rated {rating} · /unrate"));
        }
        if let Some(cap) = &self.step_limit {
            if let Some(n) = cap.harness_steps {
                labels.push(format!("Harness: step limit not enforced ({n} configured)"));
            } else if cap.waived {
                labels.push("This Run: step limit waived".into());
            } else if let Some(n) = cap.max_steps {
                let which = if cap.run_id.is_some() {
                    "This Run"
                } else {
                    "Next Run"
                };
                labels.push(format!("{which}: {n} steps"));
            }
        }
        (!labels.is_empty()).then(|| Line::raw(labels.join(" · ")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use formless_protocol::{HarnessKind, MainChatBackend};

    #[test]
    fn harness_changes_affect_only_the_next_run() {
        let mut state = RunControls::snapshot(&serde_json::json!({
            "step_limit":{"run_id":null, "max_steps":null, "waived":false,
                "profile_steps":19, "harness_steps":4, "next_harness":true}
        }));
        let harness = MainChatBackend::Harness {
            harness: HarnessKind::Muse,
            acp_agent: None,
        };
        let label = |s: &RunControls| s.line().unwrap().to_string();
        assert!(label(&state).contains("not enforced (4 configured)"));
        state.started("harness");
        state.backend_changed(&MainChatBackend::Inherit);
        assert!(label(&state).contains("not enforced (4 configured)"));
        state.ended("harness", "completed");
        assert_eq!(label(&state), "Next Run: 19 steps");
        state.started("native");
        state.backend_changed(&harness);
        assert_eq!(label(&state), "This Run: 19 steps");
        state.ended("native", "completed");
        assert!(label(&state).contains("not enforced (19 configured)"));
        state.backend_changed(&MainChatBackend::Inherit);
        assert_eq!(label(&state), "Next Run: 19 steps");
    }
}
