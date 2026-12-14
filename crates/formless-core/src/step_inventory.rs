//! Step inventory and conditional mode changes. Neither grants decision authority.
use super::*;
use formless_protocol::{PendingStep, PendingSteps, MAX_PENDING_STEPS, STEP_PREVIEW_BYTES};

/// A direct mode change is not another client decision: the Session flag has
/// already been cleared, and may have been re-enabled before the receiver runs.
pub(super) enum Reply {
    Decision(String, Option<String>),
    ModeOff,
    Stopped(Stop),
}

/// Internal only: an undecided Step still emits StepResolved("interrupted").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Stop {
    Interrupted,
    Disconnected,
    NoRoute,
}
impl Stop {
    pub(super) fn disconnected(cancel: &CancellationToken) -> Self {
        if cancel.is_cancelled() {
            Self::Interrupted
        } else {
            Self::Disconnected
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Disconnected => crate::errors::STEP_DISCONNECTED,
            Self::NoRoute => crate::errors::STEP_NO_ROUTE,
        }
    }
}

pub(super) struct Waiter {
    pub prompt: PendingStep,
    pub decision: tokio::sync::oneshot::Sender<Reply>,
    /// Only apply Session-filter retirement after fan-out, never during
    /// registration. This does not imply receipt or reviewer capability.
    offered: bool,
}
impl Waiter {
    pub(super) fn new(prompt: &Event, decision: tokio::sync::oneshot::Sender<Reply>) -> Self {
        let Event::StepPending {
            session_id,
            run_id,
            step_id,
            tool_name,
            arguments,
            index,
            count,
        } = prompt
        else {
            unreachable!()
        };
        let mut end = arguments.len().min(STEP_PREVIEW_BYTES);
        while !arguments.is_char_boundary(end) {
            end -= 1;
        }
        Self {
            prompt: PendingStep {
                session_id: session_id.clone(),
                run_id: run_id.clone(),
                step_id: step_id.clone(),
                tool_name: tool_name.clone(),
                arguments_preview: arguments[..end].into(),
                arguments_bytes: arguments.len(),
                index: *index,
                count: *count,
            },
            decision,
            offered: false,
        }
    }
}

/// The waiting future owns retirement, including when it is dropped/aborted.
/// A successful decision removes authority immediately; this guard still emits
/// the existing resolution event exactly once when the wait ends.
pub(super) struct Waiting<'a> {
    pub daemon: &'a Daemon,
    pub session: &'a str,
    pub id: &'a str,
    pub outcome: String,
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.daemon.step_waiters.locked().remove(self.id);
        self.daemon.broadcast(Event::StepResolved {
            session_id: self.session.into(),
            step_id: self.id.into(),
            outcome: self.outcome.clone(),
        });
    }
}

impl EventFilter {
    fn step_reviewer(&self) -> Option<&str> {
        self.step_review_session
            .as_deref()
            .filter(|id| self.sessions.as_ref().is_some_and(|ids| ids.contains(*id)))
    }
}

/// Shared eligibility rule for initial offers and rechecks. The callback
/// reports when all required Sessions have a live reviewer.
fn missing_reviewers(subs: &[Subscriber], mut covered: impl FnMut(&str) -> bool) -> Option<Stop> {
    let mut reason = Stop::Disconnected;
    for sub in subs {
        if sub.tx.is_closed() || sub.kick.is_cancelled() {
            continue;
        }
        reason = Stop::NoRoute;
        if sub
            .filter
            .locked()
            .step_reviewer()
            .is_some_and(&mut covered)
        {
            return None;
        }
    }
    Some(reason)
}

/// Retire only missing Sessions under the caller's locks. A Step-off or
/// decision that already claimed a sender still owns it. Wake after unlock.
fn detach_missing_reviewers(
    subs: &[Subscriber],
    waiters: &mut HashMap<String, Waiter>,
) -> Option<(Vec<Waiter>, Stop)> {
    if waiters.is_empty() {
        return None;
    }
    // Bound scratch by pending Sessions, not by the subscription lists.
    let mut missing: HashSet<_> = waiters
        .values()
        .map(|w| w.prompt.session_id.clone())
        .collect();
    let reason = missing_reviewers(subs, |id| {
        missing.remove(id);
        missing.is_empty()
    })?;
    let detached = waiters
        .extract_if(|_, w| {
            (w.offered || reason == Stop::Disconnected) && missing.contains(&w.prompt.session_id)
        })
        .map(|(_, waiter)| waiter)
        .collect();
    Some((detached, reason))
}

impl Daemon {
    /// No clients at all retains the existing initially unattended behavior.
    /// With clients, do not offer even a transient prompt to observers alone.
    /// Recheck after fan-out to cover a concurrent change during registration.
    pub(super) fn step_review_available(&self, session: &str) -> Result<bool, Stop> {
        let subs = self.subs.locked();
        if subs.is_empty() {
            return Ok(false);
        }
        match missing_reviewers(&subs, |id| id == session) {
            None => Ok(true),
            Some(reason) => Err(reason),
        }
    }

    pub(super) fn retire_disconnected_steps(&self, departing: Option<u64>) {
        self.update_step_routes(|subs| {
            if let Some(conn) = departing {
                subs.retain(|sub| sub.conn != conn);
            }
        });
    }

    pub(super) fn recheck_offered_step(&self, id: &str) {
        // Never arm a replacement waiter for the same Session or Run.
        if let Some(waiter) = self.step_waiters.locked().get_mut(id) {
            waiter.offered = true;
        }
        self.retire_disconnected_steps(None);
    }

    pub(super) fn update_session_filter<R>(
        &self,
        filter: &StdMutex<EventFilter>,
        change: impl FnOnce(&mut EventFilter) -> R,
    ) -> R {
        self.update_step_routes(|_| change(&mut filter.locked()))
    }

    /// Serialize subscription changes, detach and waiter claims. A reviewer
    /// can hold only its explicitly selected Session, not a background feed.
    /// Presence is not a decision and never confers authority.
    fn update_step_routes<R>(&self, change: impl FnOnce(&mut Vec<Subscriber>) -> R) -> R {
        let (result, detached, reason) = {
            let mut subs = self.subs.locked();
            let result = change(&mut subs);
            let mut waiters = self.step_waiters.locked();
            let Some((detached, reason)) = detach_missing_reviewers(&subs, &mut waiters) else {
                return result;
            };
            (result, detached, reason)
        };
        for waiter in detached {
            let _ = waiter.decision.send(Reply::Stopped(reason));
        }
        result
    }

    pub(super) fn set_step_mode(&self, session_id: &str, on: bool) {
        // Same admission order as step_gate: a waiter cannot be registered
        // between changing the mode and detaching the existing prompts.
        let detached = {
            let mut mode = self.step_sessions.locked();
            if on {
                mode.insert(session_id.to_owned());
                return;
            }
            mode.remove(session_id);
            self.step_waiters
                .locked()
                .extract_if(|_, waiter| waiter.prompt.session_id == session_id)
                .map(|(_, waiter)| waiter)
                .collect::<Vec<_>>()
        };
        for waiter in detached {
            let _ = waiter.decision.send(Reply::ModeOff);
        }
    }

    pub(super) fn disable_step_mode_if_idle(&self, session_id: &str) -> Result<Value> {
        if session_id.is_empty()
            || session_id.len() > 256
            || session_id.chars().any(char::is_control)
        {
            return Err(RequestFailure::invalid("invalid Session identity").into());
        }
        // Run startup, Resume and queue drain share this admission lock.
        let _admission = self.forecast_admission.locked();
        if self.runs.locked().contains_key(session_id) || self.session_is_publishing(session_id) {
            return Err(RequestFailure::busy("Session is active. Step mode was kept.").into());
        }
        self.with_store(|store| {
            let idle = store
                .idle_step_off_status(session_id)?
                .context(RequestFailure::not_found("session not found"))?;
            if !idle {
                return Err(RequestFailure::busy(
                    "Session has unfinished or unknown Run state. Step mode was kept.",
                )
                .into());
            }

            // Hold the Store through the effect and use the same lock order
            // as Step prompt registration to exclude a new waiter.
            let mut mode = self.step_sessions.locked();
            let waiters = self.step_waiters.locked();
            if waiters
                .values()
                .any(|waiter| waiter.prompt.session_id == session_id)
            {
                return Err(
                    RequestFailure::busy("Session has waiting Steps. Step mode was kept.").into(),
                );
            }
            mode.remove(session_id);
            Ok(json!({"session_id":session_id,"on":false}))
        })
    }

    pub(super) fn pending_steps_snapshot(&self, session: &str) -> PendingSteps {
        let waiters = self.step_waiters.locked();
        // Keep the lowest identities with bounded scratch memory, regardless
        // of total waiting Sessions or HashMap iteration order.
        let mut selected = BTreeMap::new();
        let mut more = false;
        for waiter in waiters.values().filter(|w| w.prompt.session_id == session) {
            selected.insert(waiter.prompt.step_id.as_str(), &waiter.prompt);
            if selected.len() > MAX_PENDING_STEPS {
                selected.pop_last();
                more = true;
            }
        }
        let prompts = selected.into_values().cloned().collect();
        PendingSteps { prompts, more }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};
    struct Fixture {
        daemon: Arc<Daemon>,
        session: String,
        other: String,
        root: std::path::PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("fl-step-inventory-{}", uuid::Uuid::new_v4()));
            let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
            Config::default().save(&paths).unwrap();
            let daemon = Arc::new(Daemon::new(paths).unwrap());
            let (session, other) = daemon
                .with_store(|s| Ok((s.create_session(None)?.id, s.create_session(None)?.id)))
                .unwrap();
            Self {
                daemon,
                session,
                other,
                root,
            }
        }
        fn subscribe(&self) -> mpsc::Receiver<ServerMessage> {
            let (tx, rx) = mpsc::channel(256);
            self.daemon.subs.locked().push(Subscriber {
                conn: 1,
                tx: tx.into(),
                filter: Arc::new(StdMutex::new(EventFilter {
                    sessions: Some(HashSet::from([self.session.clone()])),
                    step_review_session: Some(self.session.clone()),
                    ..Default::default()
                })),
                kick: CancellationToken::new(),
                gaps: BTreeMap::new(),
            });
            rx
        }
        fn start(
            &self,
            cancel: CancellationToken,
        ) -> tokio::task::JoinHandle<
            Result<(
                Vec<ToolCall>,
                HashSet<String>,
                HashMap<String, String>,
                bool,
            )>,
        > {
            self.daemon
                .step_sessions
                .locked()
                .insert(self.session.clone());
            let daemon = self.daemon.clone();
            let session = self.session.clone();
            tokio::spawn(async move {
                let mut calls = vec![ToolCall {
                    id: "call".into(),
                    name: "fixture-read".into(),
                    arguments: "{\"value\":1}".into(),
                }];
                let (skipped, decisions, interrupted) = daemon
                    .step_gate(&session, "fixture-run", &mut calls, &cancel)
                    .await?;
                Ok((calls, skipped, decisions, interrupted.is_some()))
            })
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    async fn pending(rx: &mut mpsc::Receiver<ServerMessage>) -> String {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Some(ServerMessage::Event(Event::StepPending { step_id, .. })) =
                    rx.recv().await
                {
                    return step_id;
                }
            }
        })
        .await
        .unwrap()
    }
    async fn resolved(rx: &mut mpsc::Receiver<ServerMessage>) -> Option<ServerMessage> {
        tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("Step resolution deadline")
    }
    #[tokio::test]
    async fn idle_step_off_rejects_newly_admitted_and_publishing_runs() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        f.daemon.step_sessions.locked().insert(f.session.clone());
        let snapshot = f
            .daemon
            .handle(Request::GetSession {
                id: f.session.clone(),
            })
            .await
            .unwrap();
        assert_eq!(snapshot["running"], false);
        let request = || Request::DisableStepModeIfIdle {
            session_id: f.session.clone(),
        };
        let (steer_tx, _rx) = mpsc::unbounded_channel();
        f.daemon.runs.locked().insert(
            f.session.clone(),
            RunCtl {
                run_id: "new-run".into(),
                cancel: CancellationToken::new(),
                cancel_flag: Arc::new(AtomicBool::new(false)),
                steer_tx,
                steering: Arc::new(Default::default()),
                retry: Arc::new(Default::default()),
            },
        );
        assert!(f
            .daemon
            .handle(request())
            .await
            .unwrap_err()
            .to_string()
            .contains("Session is active"));
        assert!(f.daemon.step_sessions.locked().contains(&f.session));
        let publish = f.daemon.begin_run_publication(&f.session, "new-run");
        f.daemon.runs.locked().remove(&f.session);
        assert!(f
            .daemon
            .handle(request())
            .await
            .unwrap_err()
            .to_string()
            .contains("Session is active"));
        assert!(f.daemon.step_sessions.locked().contains(&f.session));
        drop(publish);
        assert_eq!(
            f.daemon.handle(request()).await.unwrap(),
            json!({"session_id":f.session,"on":false})
        );
        assert!(!f.daemon.step_sessions.locked().contains(&f.session));
        assert!(!f.daemon.runs.locked().contains_key(&f.session));
        assert_eq!(
            f.daemon
                .with_reader(|st| st.queued_count(&f.session))
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn idle_step_off_checks_storage_and_preserves_waiting_steps() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let request = || Request::DisableStepModeIfIdle {
            session_id: f.session.clone(),
        };
        f.daemon
            .step_sessions
            .locked()
            .extend([f.session.clone(), f.other.clone()]);
        let run = f.daemon.with_store(|st| st.create_run(&f.session)).unwrap();
        for status in ["running", "paused", "interrupted", "unrecognized"] {
            f.daemon
                .with_store(|st| st.set_run_status(&run, status))
                .unwrap();
            assert!(f
                .daemon
                .handle(request())
                .await
                .unwrap_err()
                .to_string()
                .contains("unfinished or unknown"));
            assert!(f.daemon.step_sessions.locked().contains(&f.session));
        }
        f.daemon
            .with_store(|st| st.set_run_status(&run, "completed"))
            .unwrap();
        let mut rx = f.subscribe();
        let cancel = CancellationToken::new();
        let waiter = f.start(cancel.clone());
        let id = pending(&mut rx).await;
        assert!(f
            .daemon
            .handle(request())
            .await
            .unwrap_err()
            .to_string()
            .contains("waiting Steps"));
        assert!(f.daemon.step_sessions.locked().contains(&f.session));
        assert_eq!(
            f.daemon.pending_steps_snapshot(&f.session).prompts[0].step_id,
            id
        );
        cancel.cancel();
        assert!(waiter.await.unwrap().is_err());
        assert_eq!(f.daemon.handle(request()).await.unwrap()["on"], false);
        assert_eq!(f.daemon.handle(request()).await.unwrap()["on"], false);
        assert!(f.daemon.step_sessions.locked().contains(&f.other));
        f.daemon
            .with_store(|st| st.soft_delete_session(&f.session))
            .unwrap();
        assert!(f
            .daemon
            .handle(request())
            .await
            .unwrap_err()
            .to_string()
            .contains("session not found"));
        for id in ["missing", "", "invalid\n"] {
            assert!(f
                .daemon
                .handle(Request::DisableStepModeIfIdle {
                    session_id: id.into()
                })
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn reconnect_snapshot_recovers_identity_and_resolved_authority_is_removed() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        f.daemon
            .with_store(|store| {
                store.create_tool_version(
                    "fixture-read",
                    "Fixture read",
                    r#"{"type":"object"}"#,
                    r#"{}"#,
                    "",
                    &Capabilities::default(),
                    64,
                    "test",
                )?;
                Ok(())
            })
            .unwrap();
        let mut events = f.subscribe();
        let task = f.start(CancellationToken::new());
        let id = pending(&mut events).await;
        // A later client needs no historical event to discover the existing prompt.
        let reply = f
            .daemon
            .handle(Request::GetSession {
                id: f.session.clone(),
            })
            .await
            .unwrap();
        let inventory: PendingSteps =
            serde_json::from_value(reply["pending_steps"].clone()).unwrap();
        assert_eq!(inventory.prompts.len(), 1);
        let p = &inventory.prompts[0];
        assert_eq!(p.step_id, id);
        assert_eq!(p.run_id, "fixture-run");
        assert_eq!(p.arguments_preview, "{\"value\":1}");
        assert_eq!(p.arguments_bytes, p.arguments_preview.len());
        assert_eq!((p.index, p.count), (0, 1));
        let other = f
            .daemon
            .handle(Request::GetSession {
                id: f.other.clone(),
            })
            .await
            .unwrap();
        assert_eq!(other["pending_steps"]["prompts"], json!([]));
        assert!(f
            .daemon
            .handle(Request::StepDecision {
                step_id: id.clone(),
                action: "edit".into(),
                arguments: Some("[]".into())
            })
            .await
            .is_err());
        assert_eq!(f.daemon.pending_steps_snapshot(&f.session).prompts.len(), 1);
        f.daemon
            .handle(Request::StepDecision {
                step_id: id.clone(),
                action: "edit".into(),
                arguments: Some("{\"value\":2}".into()),
            })
            .await
            .unwrap();
        assert!(f
            .daemon
            .pending_steps_snapshot(&f.session)
            .prompts
            .is_empty());
        let (calls, skipped, decisions, interrupted) = task.await.unwrap().unwrap();
        assert_eq!(calls[0].arguments, "{\"value\":2}");
        assert!(skipped.is_empty());
        assert_eq!(decisions.get("call").map(String::as_str), Some("edit"));
        assert!(!interrupted);
        assert!(f
            .daemon
            .handle(Request::StepDecision {
                step_id: id,
                action: "continue".into(),
                arguments: None
            })
            .await
            .is_err());
    }
    #[tokio::test]
    async fn existing_continue_skip_and_all_actions_retain_their_semantics() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let mut events = f.subscribe();
        for action in ["continue", "skip", "all"] {
            let task = f.start(CancellationToken::new());
            let id = pending(&mut events).await;
            f.daemon
                .handle(Request::StepDecision {
                    step_id: id,
                    action: action.into(),
                    arguments: None,
                })
                .await
                .unwrap();
            let (calls, skipped, decisions, interrupted) = task.await.unwrap().unwrap();
            assert_eq!(calls[0].arguments, "{\"value\":1}");
            assert_eq!(skipped.contains("call"), action == "skip");
            assert_eq!(decisions.get("call").map(String::as_str), Some(action));
            assert!(!interrupted);
            assert_eq!(
                f.daemon.step_sessions.locked().contains(&f.session),
                action != "all"
            );
            assert!(f
                .daemon
                .pending_steps_snapshot(&f.session)
                .prompts
                .is_empty());
            assert!(matches!(
                resolved(&mut events).await,
                Some(ServerMessage::Event(Event::StepResolved { .. }))
            ));
        }
    }
    #[tokio::test]
    async fn explicit_step_off_releases_only_its_session_and_preserves_reenable() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let mut events = f.subscribe();
        let task = f.start(CancellationToken::new());
        let id = pending(&mut events).await;
        let set = |session: &str, on| Request::SetStepMode {
            session_id: session.into(),
            on,
        };
        f.daemon.handle(set(&f.other, false)).await.unwrap();
        assert_eq!(
            f.daemon.pending_steps_snapshot(&f.session).prompts[0].step_id,
            id
        );
        f.daemon.handle(set(&f.session, false)).await.unwrap();
        assert!(f
            .daemon
            .pending_steps_snapshot(&f.session)
            .prompts
            .is_empty());
        assert!(!f.daemon.step_sessions.locked().contains(&f.session));
        // On this current-thread runtime, re-enable before the woken gate runs.
        f.daemon.handle(set(&f.session, true)).await.unwrap();
        let (calls, skipped, decisions, interrupted) =
            tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .expect("Step off must release the waiter")
                .unwrap()
                .unwrap();
        assert_eq!(calls[0].arguments, r#"{"value":1}"#);
        assert!(skipped.is_empty() && !interrupted);
        assert_eq!(decisions.get("call").map(String::as_str), Some("all"));
        assert!(f.daemon.step_sessions.locked().contains(&f.session));
        assert!(matches!(
            resolved(&mut events).await,
            Some(ServerMessage::Event(Event::StepResolved { step_id, outcome, .. }))
                if step_id == id && outcome == "all"
        ));
        assert!(crate::daemon::is_control(&Request::StepDecision {
            step_id: id,
            action: "continue".into(),
            arguments: None,
        }));
        assert!(!crate::daemon::is_control(
            &Request::DisableStepModeIfIdle {
                session_id: f.session.clone(),
            }
        ));
    }

    #[tokio::test]
    async fn step_wait_survives_raw_eof_until_the_last_relay_cancels() {
        use crate::relay_buffers::{RelayOutput, OUTBOUND_MESSAGES};
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let (client, server) = tokio::io::duplex(4096);
        let raw = tokio::spawn(f.daemon.clone().handle_conn(server));
        let (mut peer, stream) = tokio::io::duplex(4096);
        let memory = f
            .daemon
            .relay_memory
            .client(CancellationToken::new())
            .unwrap();
        let (tx, mut frames) = mpsc::channel(OUTBOUND_MESSAGES);
        let relay = tokio::spawn(f.daemon.clone().handle_conn_relay(
            stream,
            RelayOutput {
                tx,
                memory: memory.clone(),
            },
        ));
        let bound = std::time::Duration::from_secs(3);
        tokio::time::timeout(bound, async {
            memory.started().await.unwrap();
            let mut line = serde_json::to_vec(&RequestEnvelope {
                id: 1,
                protocol: PROTOCOL_VERSION,
                request: review(&f.session),
            })
            .unwrap();
            line.push(b'\n');
            peer.write_all(&line).await.unwrap();
            while let Some(frame) = frames.recv().await {
                if let ServerMessage::Response { id: 1, ok, .. } =
                    serde_json::from_str(&frame.line).unwrap()
                {
                    assert!(ok);
                    break;
                }
            }
            while f.daemon.subscriber_count() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let task = f.start(CancellationToken::new());
        let id = tokio::time::timeout(bound, async {
            loop {
                if let Some(prompt) = f.daemon.pending_steps_snapshot(&f.session).prompts.first() {
                    return prompt.step_id.clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        drop(client);
        tokio::time::timeout(bound, raw).await.unwrap().unwrap();
        assert_eq!(
            f.daemon.pending_steps_snapshot(&f.session).prompts[0].step_id,
            id
        );
        assert!(!task.is_finished());
        memory.cancel.cancel();
        tokio::time::timeout(bound, relay).await.unwrap().unwrap();
        let result = tokio::time::timeout(bound, task).await.unwrap().unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            Stop::Disconnected.message()
        );
        assert!(f
            .daemon
            .pending_steps_snapshot(&f.session)
            .prompts
            .is_empty());
        assert!(f.daemon.step_sessions.locked().contains(&f.session));
    }

    #[tokio::test]
    async fn detach_preserves_claimed_step_decisions_mode_off_and_interrupts() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        // No yield between claiming (or cancelling), detaching, and
        // installing the observer: make the race deterministic.
        for action in ["continue", "skip", "all", "off", "cancel", "disconnect"] {
            let mut events = f.subscribe();
            let cancel = CancellationToken::new();
            let task = f.start(cancel.clone());
            let id = pending(&mut events).await;
            match action {
                "off" => f.daemon.set_step_mode(&f.session, false),
                "cancel" => cancel.cancel(),
                "disconnect" => {}
                _ => {
                    f.daemon
                        .handle(Request::StepDecision {
                            step_id: id.clone(),
                            action: action.into(),
                            arguments: None,
                        })
                        .await
                        .unwrap();
                }
            }
            f.daemon.retire_disconnected_steps(Some(1));
            if action != "disconnect" {
                cancel.cancel();
            }
            let mut observer = f.subscribe();
            let result = tokio::time::timeout(std::time::Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap();
            let expected = match action {
                "cancel" | "disconnect" => {
                    let stop = if action == "cancel" {
                        Stop::Interrupted
                    } else {
                        Stop::Disconnected
                    };
                    assert_eq!(result.unwrap_err().to_string(), stop.message());
                    "interrupted"
                }
                _ => {
                    let expected = if action == "off" { "all" } else { action };
                    let (_, _, decisions, stopped) = result.unwrap();
                    assert!(!stopped);
                    assert_eq!(decisions["call"], expected);
                    expected
                }
            };
            assert!(
                matches!(resolved(&mut observer).await,Some(ServerMessage::Event(Event::StepResolved {step_id, outcome,..})) if step_id==id && outcome==expected)
            );
            assert!(observer.try_recv().is_err());
            assert_eq!(
                f.daemon.step_sessions.locked().contains(&f.session),
                expected != "all"
            );
            f.daemon.retire_disconnected_steps(Some(1));
        }
    }

    #[tokio::test]
    async fn filter_changes_do_not_retire_a_step_before_its_own_offer() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let _events = f.subscribe();
        let filter = f.daemon.subs.locked()[0].filter.clone();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let prompt = Event::StepPending {
            session_id: f.session.clone(),
            run_id: "r".into(),
            step_id: "current".into(),
            tool_name: "fixture-read".into(),
            arguments: "{}".into(),
            index: 0,
            count: 1,
        };
        f.daemon
            .step_waiters
            .locked()
            .insert("current".into(), Waiter::new(&prompt, tx));
        let replace = |id: &str| {
            f.daemon.update_session_filter(&filter, |filter| {
                filter.sessions = Some(HashSet::from([id.to_owned()]));
            })
        };
        replace(&f.other);
        f.daemon.recheck_offered_step("previous");
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        replace(&f.session);
        f.daemon.broadcast(prompt);
        f.daemon.recheck_offered_step("current");
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        replace(&f.other);
        // Rejoining before the receiver polls cannot revive an old claim.
        replace(&f.session);
        assert!(matches!(rx.try_recv(), Ok(Reply::Stopped(Stop::NoRoute))));
        assert!(f
            .daemon
            .pending_steps_snapshot(&f.session)
            .prompts
            .is_empty());
    }

    async fn send_route(
        client: &mut BufReader<tokio::io::DuplexStream>,
        id: u64,
        request: Request,
    ) {
        let mut line = serde_json::to_vec(&RequestEnvelope {
            id,
            protocol: PROTOCOL_VERSION,
            request,
        })
        .unwrap();
        line.push(b'\n');
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            client.write_all(&line).await.unwrap();
            loop {
                let line = read_frame(client, 64 * 1024).await.unwrap().unwrap();
                if let ServerMessage::Response { id: reply, ok, .. } =
                    serde_json::from_str(&line).unwrap()
                {
                    assert_eq!(reply, id);
                    assert!(ok);
                    return;
                }
            }
        })
        .await
        .expect("subscription response");
    }

    fn review(id: &str) -> Request {
        Request::Subscribe {
            sessions: Some(vec![id.to_owned()]),
            deltas: false,
            client: None,
            step_review_session: Some(id.to_owned()),
        }
    }

    #[test]
    fn step_reviewer_presence_requires_a_live_explicit_in_scope_claim() {
        let connection = |conn| {
            let (tx, rx) = mpsc::channel(4);
            (
                Subscriber {
                    conn,
                    tx: tx.into(),
                    filter: Arc::new(StdMutex::new(EventFilter::default())),
                    kick: CancellationToken::new(),
                    gaps: BTreeMap::new(),
                },
                rx,
            )
        };
        let (one, first_rx) = connection(1);
        let (two, _second_rx) = connection(2);
        let subs = [one, two];
        let missing = |session: &str| missing_reviewers(&subs, |id| id == session);
        let change = |i: usize, sessions: Option<&[&str]>, claim: Option<&str>| {
            let mut filter = subs[i].filter.locked();
            filter.label = Some("TUI".into());
            filter.sessions = sessions.map(|ids| ids.iter().map(|id| id.to_string()).collect());
            filter.set_step_reviewer(claim.map(str::to_owned));
        };
        assert_eq!(missing("a"), Some(Stop::NoRoute));
        change(0, None, Some("a"));
        change(1, Some(&["a"]), None);
        assert_eq!(missing("a"), Some(Stop::NoRoute));
        for bad in ["", "bad\n", &"x".repeat(257)] {
            change(0, Some(&[bad]), Some(bad));
            assert_eq!(missing(bad), Some(Stop::NoRoute));
        }
        change(0, Some(&["b"]), Some("a"));
        assert_eq!(missing("a"), Some(Stop::NoRoute));
        change(0, Some(&["a", "b"]), Some("b"));
        assert_eq!(missing("a"), Some(Stop::NoRoute));
        assert_eq!(missing("b"), None);
        change(1, Some(&["a"]), Some("a"));
        let mut waiting = HashSet::from(["a", "b"]);
        assert_eq!(
            missing_reviewers(&subs, |id| {
                waiting.remove(id);
                waiting.is_empty()
            }),
            None
        );
        change(1, Some(&["a"]), None);
        assert_eq!(missing("a"), Some(Stop::NoRoute));
        drop(first_rx);
        assert_eq!(missing("b"), Some(Stop::NoRoute));
        subs[1].kick.cancel();
        assert_eq!(missing("b"), Some(Stop::Disconnected));
    }

    #[test]
    fn step_reviewer_detach_preserves_other_and_unoffered_waiters() {
        let (tx, receiver) = mpsc::channel(4);
        let subs = [Subscriber {
            conn: 1,
            tx: tx.into(),
            filter: Arc::new(StdMutex::new(EventFilter {
                sessions: Some(HashSet::from(["a".into(), "b".into()])),
                step_review_session: Some("b".into()),
                ..Default::default()
            })),
            kick: CancellationToken::new(),
            gaps: BTreeMap::new(),
        }];
        let mut waiters = HashMap::new();
        let mut receivers = Vec::new();
        for (session, step, offered) in [
            ("a", "one", true),
            ("b", "two", true),
            ("a", "three", false),
        ] {
            let (decision, rx) = tokio::sync::oneshot::channel();
            receivers.push(rx);
            let mut waiter = Waiter::new(
                &Event::StepPending {
                    session_id: session.into(),
                    run_id: "r".into(),
                    step_id: step.into(),
                    tool_name: "fixture".into(),
                    arguments: "{}".into(),
                    index: 0,
                    count: 1,
                },
                decision,
            );
            waiter.offered = offered;
            waiters.insert(step.to_owned(), waiter);
        }
        let (retired, reason) = detach_missing_reviewers(&subs, &mut waiters).unwrap();
        assert_eq!(reason, Stop::NoRoute);
        assert_eq!(retired.len(), 1);
        assert_eq!(retired[0].prompt.step_id, "one");
        for waiter in retired {
            assert!(waiter.decision.send(Reply::Stopped(reason)).is_ok());
        }
        assert!(matches!(
            receivers[0].try_recv(),
            Ok(Reply::Stopped(Stop::NoRoute))
        ));
        assert!(waiters.contains_key("two") && waiters.contains_key("three"));
        drop(receiver);
        let (retired, reason) = detach_missing_reviewers(&subs, &mut waiters).unwrap();
        assert_eq!(reason, Stop::Disconnected);
        assert_eq!(retired.len(), 2);
        assert!(waiters.is_empty());
    }

    #[tokio::test]
    async fn fresh_legacy_wildcard_headless_and_background_clients_cannot_hold_steps() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let (peer, stream) = tokio::io::duplex(8192);
        let mut client = BufReader::new(peer);
        let serving = tokio::spawn(f.daemon.clone().handle_conn(stream));
        let subscribe = |sessions, step_review_session| Request::Subscribe {
            sessions,
            deltas: true,
            client: Some("TUI".into()),
            step_review_session,
        };
        let selected = || Some(vec![f.session.clone()]);
        let claim = || Some(f.session.clone());
        for request in [
            Request::Ping,               // fresh, no Subscribe
            subscribe(selected(), None), // legacy, despite matching label and Session
            subscribe(None, claim()),    // even an opt-in requires explicit membership
            subscribe(Some(vec![f.other.clone()]), claim()),
            subscribe(
                Some(vec![f.session.clone(), f.other.clone()]),
                Some(f.other.clone()),
            ),
            Request::SubscribeTranscriptAttempts {
                session_id: f.session.clone(),
                step_review_session: None,
            },
            Request::SubscribeTranscriptAttempts {
                session_id: f.session.clone(),
                step_review_session: Some(f.other.clone()),
            },
        ] {
            send_route(&mut client, 1, request).await;
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                f.start(CancellationToken::new()),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(result.unwrap_err().to_string(), Stop::NoRoute.message());
            assert!(f
                .daemon
                .pending_steps_snapshot(&f.session)
                .prompts
                .is_empty());
            assert!(f.daemon.step_sessions.locked().contains(&f.session));
        }
        drop(client);
        serving.await.unwrap();
    }

    #[tokio::test]
    async fn step_retires_when_the_last_reviewer_leaves_even_if_observers_remain() {
        let _env = crate::credential_env::EnvGuard::isolated();
        for exit in [
            "subscribe",
            "attempts",
            "disconnect",
            "legacy",
            "wildcard",
            "passive-attempts",
        ] {
            let f = Fixture::new();
            let open = || {
                let (peer, stream) = tokio::io::duplex(8192);
                (
                    BufReader::new(peer),
                    tokio::spawn(f.daemon.clone().handle_conn(stream)),
                )
            };
            let (mut first, serving) = open();
            // First follows A in the background, but can only review B.
            send_route(
                &mut first,
                1,
                Request::Subscribe {
                    sessions: Some(vec![f.session.clone(), f.other.clone()]),
                    deltas: true,
                    client: None,
                    step_review_session: Some(f.other.clone()),
                },
            )
            .await;
            let (mut second, watching) = open();
            send_route(&mut second, 1, review(&f.session)).await;
            let cancel = CancellationToken::new();
            let call = || {
                [ToolCall {
                    id: "fixture".into(),
                    name: "fixture-read".into(),
                    arguments: "{}".into(),
                }]
            };
            let (mut a_calls, mut b_calls) = (call(), call());
            f.daemon.set_step_mode(&f.session, true);
            f.daemon.set_step_mode(&f.other, true);
            let a = f.daemon.step_gate(&f.session, "a", &mut a_calls, &cancel);
            let b = f.daemon.step_gate(&f.other, "b", &mut b_calls, &cancel);
            tokio::pin!(a, b);
            assert!(futures_util::poll!(&mut a).is_pending());
            assert!(futures_util::poll!(&mut b).is_pending());
            let inventory = |id: &str| f.daemon.pending_steps_snapshot(id);
            let original = inventory(&f.session);
            let other = inventory(&f.other);
            assert_eq!((original.prompts.len(), other.prompts.len()), (1, 1));

            // Either subscription mode may reaffirm A without replacing the Step.
            send_route(
                &mut second,
                2,
                Request::SubscribeTranscriptAttempts {
                    session_id: f.session.clone(),
                    step_review_session: Some(f.session.clone()),
                },
            )
            .await;
            assert_eq!(inventory(&f.session), original);
            send_route(&mut second, 3, review(&f.session)).await;
            assert_eq!(inventory(&f.session), original);

            if exit != "disconnect" {
                let replacement = match exit {
                    "attempts" => Request::SubscribeTranscriptAttempts {
                        session_id: f.other.clone(),
                        step_review_session: Some(f.other.clone()),
                    },
                    "passive-attempts" => Request::SubscribeTranscriptAttempts {
                        session_id: f.session.clone(),
                        step_review_session: None,
                    },
                    "legacy" | "wildcard" => Request::Subscribe {
                        sessions: (exit == "legacy").then(|| vec![f.session.clone()]),
                        deltas: true,
                        client: None,
                        step_review_session: None,
                    },
                    _ => review(&f.other),
                };
                send_route(&mut second, 4, replacement).await;
                assert_eq!(f.daemon.subscriber_count(), 2);
                assert!(inventory(&f.session).prompts.is_empty());
            }
            drop(second);
            watching.await.unwrap();
            assert_eq!(f.daemon.subscriber_count(), 1);
            assert_eq!(inventory(&f.other), other);
            assert!(futures_util::poll!(&mut b).is_pending());
            assert!(
                matches!(futures_util::poll!(&mut a), std::task::Poll::Ready(Err(e)) if e.to_string() == Stop::NoRoute.message())
            );
            assert!(f.daemon.step_sessions.locked().contains(&f.session));

            // An unrelated observer present from registration cannot strand A either.
            let fresh = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                f.start(CancellationToken::new()),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(fresh.unwrap_err().to_string(), Stop::NoRoute.message());
            assert_eq!(inventory(&f.other), other);
            f.daemon.set_step_mode(&f.other, false);
            let (skips, decisions, stop) = b.await.unwrap();
            assert!(skips.is_empty() && stop.is_none());
            assert_eq!(decisions["fixture"], "all");
            drop(first);
            serving.await.unwrap();
        }
    }

    #[tokio::test]
    async fn losing_the_last_transport_between_or_during_steps_stops_the_batch() {
        let _env = crate::credential_env::EnvGuard::isolated();
        for (between, filtered) in [(true, false), (false, false), (true, true), (false, true)] {
            let f = Fixture::new();
            let mut events = f.subscribe();
            f.daemon.set_step_mode(&f.session, true);
            let mut calls = ["first", "second", "third"].map(|id| ToolCall {
                id: id.into(),
                name: "fixture-read".into(),
                arguments: "{}".into(),
            });
            let cancel = CancellationToken::new();
            let (skipped, decisions, stop) = {
                let gate = f
                    .daemon
                    .step_gate(&f.session, "fixture-run", &mut calls, &cancel);
                tokio::pin!(gate);
                for action in ["continue", "skip"] {
                    assert!(futures_util::poll!(&mut gate).is_pending());
                    f.daemon
                        .handle(Request::StepDecision {
                            step_id: pending(&mut events).await,
                            action: action.into(),
                            arguments: None,
                        })
                        .await
                        .unwrap();
                }
                if !between {
                    assert!(futures_util::poll!(&mut gate).is_pending());
                    let _ = pending(&mut events).await;
                }
                if filtered {
                    let filter = f.daemon.subs.locked()[0].filter.clone();
                    f.daemon.update_session_filter(&filter, |filter| {
                        filter.sessions = Some(HashSet::new())
                    });
                } else {
                    f.daemon.retire_disconnected_steps(Some(1));
                }
                let std::task::Poll::Ready(result) = futures_util::poll!(&mut gate) else {
                    panic!("disconnected Step still waiting")
                };
                result.unwrap()
            };
            assert_eq!(
                stop,
                Some(if filtered {
                    Stop::NoRoute
                } else {
                    Stop::Disconnected
                })
            );
            assert_eq!(decisions.len(), 2);
            assert_eq!(decisions["first"], "continue");
            assert_eq!(decisions["second"], "skip");
            assert!(f
                .daemon
                .pending_steps_snapshot(&f.session)
                .prompts
                .is_empty());
            f.daemon
                .append_interrupted_step_results(
                    &f.session,
                    "fixture-run",
                    &calls,
                    &skipped,
                    &decisions,
                )
                .unwrap();
            let messages = f
                .daemon
                .with_store(|s| s.list_messages(&f.session))
                .unwrap();
            let statuses: Vec<_> = messages
                .iter()
                .filter(|m| m.role == "tool")
                .map(|m| {
                    let meta: Value = serde_json::from_str(m.meta.as_ref().unwrap()).unwrap();
                    meta["result_status"].as_str().unwrap().to_string()
                })
                .collect();
            assert_eq!(
                statuses,
                [
                    "not_run_interrupted",
                    "skipped",
                    "interrupted_before_decision"
                ]
            );
        }
    }

    #[tokio::test]
    async fn headless_beginning_is_unchanged_but_a_kicked_last_writer_cannot_strand_registration() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let (_, skips, decisions, stopped) =
            f.start(CancellationToken::new()).await.unwrap().unwrap();
        assert!(skips.is_empty() && decisions.is_empty() && !stopped);
        let _events = f.subscribe();
        f.daemon.subs.locked()[0].kick.cancel();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            f.start(CancellationToken::new()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            Stop::Disconnected.message()
        );
        assert!(f
            .daemon
            .pending_steps_snapshot(&f.session)
            .prompts
            .is_empty());
    }

    #[tokio::test]
    async fn accepted_step_decisions_win_when_cancellation_is_also_ready() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let mut events = f.subscribe();
        for _ in 0..16 {
            let cancel = CancellationToken::new();
            let task = f.start(cancel.clone());
            let id = pending(&mut events).await;
            f.daemon
                .handle(Request::StepDecision {
                    step_id: id,
                    action: "continue".into(),
                    arguments: None,
                })
                .await
                .unwrap();
            cancel.cancel();
            let (_, _, decisions, interrupted) = task.await.unwrap().unwrap();
            assert_eq!(decisions.get("call").map(String::as_str), Some("continue"));
            assert!(!interrupted);
            assert!(matches!(
                resolved(&mut events).await,
                Some(ServerMessage::Event(Event::StepResolved { outcome, .. }))
                    if outcome == "continue"
            ));
        }
    }
    #[tokio::test]
    async fn cancellation_and_owner_abort_retire_inventory_and_emit_resolution() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let mut events = f.subscribe();
        for abort in [false, true] {
            let cancel = CancellationToken::new();
            let task = f.start(cancel.clone());
            let id = pending(&mut events).await;
            if abort {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                cancel.cancel();
                assert!(task.await.unwrap().is_err());
            }
            assert!(f
                .daemon
                .pending_steps_snapshot(&f.session)
                .prompts
                .is_empty());
            assert!(
                matches!(resolved(&mut events).await,Some(ServerMessage::Event(Event::StepResolved{step_id,..})) if step_id==id)
            );
            assert!(f
                .daemon
                .handle(Request::StepDecision {
                    step_id: id,
                    action: "continue".into(),
                    arguments: None
                })
                .await
                .is_err());
        }
    }
    #[tokio::test]
    async fn inventory_is_session_scoped_stable_bounded_and_utf8_exact() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let f = Fixture::new();
        let text = "ก".repeat(5000);
        let mut receivers = Vec::new();
        for i in (0..MAX_PENDING_STEPS + 2).rev() {
            let id = format!("step-{i:03}");
            let (tx, rx) = tokio::sync::oneshot::channel();
            receivers.push(rx);
            f.daemon.step_waiters.locked().insert(
                id.clone(),
                Waiter::new(
                    &Event::StepPending {
                        session_id: f.session.clone(),
                        run_id: "r".into(),
                        step_id: id,
                        tool_name: "fixture-read".into(),
                        arguments: text.clone(),
                        index: 0,
                        count: 1,
                    },
                    tx,
                ),
            );
        }
        let a = f.daemon.pending_steps_snapshot(&f.session);
        assert_eq!(a, f.daemon.pending_steps_snapshot(&f.session));
        assert!(a.more);
        assert_eq!(a.prompts.len(), MAX_PENDING_STEPS);
        assert!(a.prompts.windows(2).all(|p| p[0].step_id < p[1].step_id));
        assert!(a
            .prompts
            .iter()
            .all(|p| p.arguments_preview.len() <= STEP_PREVIEW_BYTES
                && text.starts_with(&p.arguments_preview)
                && p.arguments_bytes == text.len()));
        assert!(f.daemon.pending_steps_snapshot(&f.other).prompts.is_empty());
    }
}
