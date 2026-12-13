//! Steering is accepted against a live Run and consumed only by a context that
//! actually reached its provider-request boundary. Wake-ups carry no authority.
use super::*;
use std::sync::atomic::{AtomicI64, AtomicU8};

const RUN_STORAGE_ACTIVE: u8 = 0;
const RUN_STORAGE_PAUSED: u8 = 1;
const RUN_STORAGE_TERMINAL: u8 = 2;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SteeringOutcome {
    Extend,
    Completed,
    Interrupted,
}

pub(super) struct RunSteering {
    accepted: AtomicI64,
    consumed: AtomicI64,
    accepting: AtomicBool,
    storage_lifecycle: AtomicU8,
}

impl Default for RunSteering {
    fn default() -> Self {
        Self {
            accepted: AtomicI64::new(0),
            consumed: AtomicI64::new(0),
            accepting: AtomicBool::new(true),
            storage_lifecycle: AtomicU8::new(RUN_STORAGE_ACTIVE),
        }
    }
}

impl RunSteering {
    pub(super) fn accepts(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
    }
    pub(super) fn accepted(&self, seq: i64) {
        self.accepted.fetch_max(seq, Ordering::SeqCst);
    }

    pub(super) fn mark_storage_full(&self) -> bool {
        match self.storage_lifecycle.compare_exchange(
            RUN_STORAGE_ACTIVE,
            RUN_STORAGE_PAUSED,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) | Err(RUN_STORAGE_PAUSED) => true,
            Err(RUN_STORAGE_TERMINAL) => false,
            Err(state) => unreachable!("invalid Run storage lifecycle {state}"),
        }
    }

    pub(super) fn finish_terminal(&self) -> bool {
        self.storage_lifecycle
            .swap(RUN_STORAGE_TERMINAL, Ordering::SeqCst)
            == RUN_STORAGE_PAUSED
    }
}

impl Daemon {
    pub(super) fn mark_steering_context_included(
        &self,
        session: &str,
        run: &str,
        seq: i64,
        included_steer_message_ids: &[String],
        resumed_from: Option<&str>,
        step: i64,
    ) -> Result<()> {
        if self.with_store(|st| {
            st.mark_steering_context_included(
                session,
                run,
                seq,
                included_steer_message_ids,
                resumed_from,
                step,
            )
        })? {
            self.broadcast(Event::MessagesEdited {
                session_id: session.to_string(),
                metadata_only: Some(true),
            });
        }
        Ok(())
    }

    pub(super) fn mark_context_consumed(&self, session: &str, run: &str, seq: i64) {
        if let Some(control) = self
            .runs
            .locked()
            .get(session)
            .filter(|control| control.run_id == run)
        {
            control.steering.consumed.fetch_max(seq, Ordering::SeqCst);
        }
    }

    /// The same admission lock serializes Send's final classification and this
    /// final-answer decision. After false, every new send queues before append.
    pub(super) fn extend_or_close_steering(
        &self,
        session: &str,
        run: &str,
        cancelled: bool,
    ) -> SteeringOutcome {
        let _admission = self.forecast_admission.locked();
        let runs = self.runs.locked();
        let Some(control) = runs.get(session).filter(|control| control.run_id == run) else {
            return SteeringOutcome::Completed;
        };
        let interrupted = cancelled
            || control.cancel.is_cancelled()
            || control.cancel_flag.load(Ordering::SeqCst);
        if !interrupted
            && control.steering.accepted.load(Ordering::SeqCst)
                > control.steering.consumed.load(Ordering::SeqCst)
        {
            return SteeringOutcome::Extend;
        }
        control.steering.accepting.store(false, Ordering::SeqCst);
        if interrupted {
            SteeringOutcome::Interrupted
        } else {
            SteeringOutcome::Completed
        }
    }

    pub(super) fn close_run_steering(&self, session: &str, run: &str) {
        let _admission = self.forecast_admission.locked();
        if let Some(control) = self
            .runs
            .locked()
            .get(session)
            .filter(|control| control.run_id == run)
        {
            control.steering.accepting.store(false, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
#[path = "steering_daemon_tests.rs"]
mod tests;
