//! Wires Topic Chats into the App: daemon requests, replies, keys and layout.

use super::*;
use crate::topic::{self, Action, ConfirmedAction, Node};

/// Terminals at least this wide show the conversation rail beside the chat.
pub(crate) const WIDE_RAIL: u16 = 110;
const RAIL_WIDTH: u16 = 34;

macro_rules! parse {
    ($ty:ty, $ok:expr, $result:expr) => {
        $result
            .filter(|_| $ok)
            .and_then(|value| serde_json::from_value::<$ty>(value).ok())
    };
}

fn ready_harness_count(harnesses: &[formless_protocol::HarnessAvailability]) -> usize {
    harnesses
        .iter()
        .filter(|harness| {
            harness.installed
                && if harness.kind == formless_protocol::HarnessKind::Acp {
                    harness.signed_in == Some(true)
                } else {
                    harness.signed_in != Some(false)
                }
        })
        .count()
}

impl App {
    pub(crate) fn topic_connected(&mut self) {
        self.topic.disconnected();
        self.topic_epoch = self.topic_epoch.wrapping_add(1);
        self.pending_topic_actions.clear();
        self.send_request(
            Pending::TopicCapability {
                epoch: self.topic_epoch,
            },
            Request::Ping,
        );
    }

    pub(crate) fn topic_tick(&mut self) {
        if self.client.is_some() && self.offline.is_none() && self.topic.needs_refresh() {
            self.refresh_topics();
        }
    }

    pub(crate) fn refresh_topics(&mut self) {
        self.refresh_topics_with_main(false);
    }

    fn refresh_topics_with_main(&mut self, include_main: bool) {
        if !self.topic.enabled() {
            return;
        }
        self.topic.mark_refreshed();
        self.topic_list_generation = self.topic_list_generation.wrapping_add(1);
        self.request(
            Pending::TopicList {
                generation: self.topic_list_generation,
            },
            Request::ListTopics,
        );
        if (include_main || self.topic.main().is_some())
            && !self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::TopicMain { .. }))
        {
            self.request_main_chat(false);
        }
    }

    fn request_main_chat(&mut self, open: bool) {
        self.topic_main_generation = self.topic_main_generation.wrapping_add(1);
        self.request(
            Pending::TopicMain {
                generation: self.topic_main_generation,
                open,
            },
            Request::GetMainChat,
        );
    }

    fn topic_unavailable(&mut self) -> bool {
        if self.topic.enabled() {
            return false;
        }
        self.notes.push(if self.topic.capability_known() {
            format!(
                "Topic Chats need a daemon with {}; /sessions still lists every session.",
                topic::CAPABILITY
            )
        } else {
            "Checking Topic Chat support with the daemon; try again in a moment.".into()
        });
        true
    }

    /// `/main`, `/topics` and `/topic …`.
    pub(crate) fn topic_slash(&mut self, name: &str, args: &str) {
        if self.topic_unavailable() {
            return;
        }
        match name {
            "main" if args.trim() == "backend" => {
                self.request(Pending::MainBackendCatalog, Request::ListMainChatBackends)
            }
            "main" if args.trim().is_empty() => self.open_main_chat(),
            "main" => self.notes.push("Usage: /main [backend]".into()),
            "topics" => {
                self.refresh_topics_with_main(true);
                self.topic.open_picker();
            }
            _ => {
                let args = args.trim();
                if args.is_empty() || args == "new" {
                    self.open_topic_proposal();
                } else if let Some(control) = self.topic.control_command(args) {
                    match control {
                        Ok((topic_id, request, done)) => {
                            self.request(Pending::TopicControl { topic_id, done }, request)
                        }
                        Err(error) => self.notes.push(error),
                    }
                } else if let Err(error) = self.topic.open_topic_command(args) {
                    self.notes.push(error);
                }
            }
        }
    }

    fn open_topic_proposal(&mut self) {
        let Some(current) = self.current.clone() else {
            self.notes
                .push("Open Main Chat (/main) before proposing a topic.".into());
            return;
        };
        if self.topic.is_harness_session(&current) {
            self.notes
                .push("Harness conversations are read-only; propose topics from Main Chat.".into());
            return;
        }
        let source = self
            .current_session()
            .or_else(|| self.topic.main().filter(|main| main.id == current))
            .cloned();
        let Some(source) = source else {
            self.notes
                .push("This session is still loading; try /topic again.".into());
            return;
        };
        let parent = match self.topic.topic_for_session(&current) {
            Some(Node::Topic(topic_id)) => Some(topic_id),
            _ => None,
        };
        let workspace = source
            .cwd
            .clone()
            .filter(|cwd| !cwd.trim().is_empty())
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|dir| dir.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let name = std::path::Path::new(&workspace)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let messages = self.messages.clone();
        self.topic
            .open_proposal(&source, &messages, &workspace, &name, parent.as_deref());
    }

    /// Always asks the daemon: a purged Main Chat is replaced there, so a
    /// cached id may no longer exist.
    fn open_main_chat(&mut self) {
        self.request_main_chat(true);
    }

    fn open_topic_session(&mut self, id: String) {
        self.topic.close_overlay();
        if let Some(node) = self.topic.topic_for_session(&id) {
            self.topic.select(node);
        }
        self.view = View::Chat;
        if self.current.as_deref() != Some(id.as_str()) {
            self.switch_session(id.clone());
            self.request_session_page(id);
        }
    }

    /// Topic overlays own the keyboard while open, below approvals.
    pub(crate) fn topic_key(&mut self, key: KeyEvent) -> bool {
        if !self.topic.overlay_open() || !self.approvals.is_empty() || !self.promotions.is_empty() {
            return false;
        }
        let action = self.topic.key(key);
        self.topic_action(action);
        true
    }

    /// Harness permission prompts sit above every other overlay.
    pub(crate) fn topic_permission_key(&mut self, key: KeyEvent) {
        if self.offline.is_some()
            && matches!(
                key.code,
                KeyCode::Esc | KeyCode::Char('d' | 'D' | '1'..='9')
            )
        {
            if key.kind != KeyEventKind::Repeat {
                self.notes
                    .push("not sent — offline; retry after reconnecting".into());
            }
            return;
        }
        let action = self.topic.key(key);
        self.topic_action(action);
    }

    pub(crate) fn topic_proposal_timed_out(&mut self) {
        self.topic.close_overlay();
        self.refresh_topics();
        self.notes.push(
            "Topic proposal timed out; its outcome is unknown. Check /topics before trying again. No proposal was resent."
                .into(),
        );
    }

    fn topic_action(&mut self, action: Action) {
        match action {
            Action::None | Action::Close => {}
            Action::Refresh => self.refresh_topics_with_main(true),
            Action::OpenMain => self.open_main_chat(),
            Action::SetMainBackend(backend) => self.request(
                Pending::MainBackendSaved,
                Request::SetMainChatBackend { backend },
            ),
            Action::OpenTopic(topic_id) => self.open_node(Node::Topic(topic_id)),
            Action::OpenAttempt {
                topic_id,
                attempt_id,
            } => self.open_node(Node::Attempt {
                topic_id,
                attempt_id,
            }),
            Action::Propose(proposal) => {
                self.topic.proposal_pending();
                self.request(Pending::TopicPropose, Request::ProposeTopic { proposal });
            }
            Action::Confirm { topic_id, action } => self.confirm_topic_action(topic_id, action),
            Action::PermissionDecision {
                permission_id,
                option_id,
            } => self.request(
                Pending::TopicPermission {
                    permission_id: permission_id.clone(),
                },
                Request::HarnessPermissionDecision {
                    permission_id,
                    option_id,
                },
            ),
            Action::Reject { topic_id, reason } => {
                if self.claim_topic_action(format!("reject:{topic_id}")) {
                    self.request(
                        Pending::TopicReject {
                            topic_id: topic_id.clone(),
                        },
                        Request::RejectTopic {
                            rejection: TopicRejectionRequest { topic_id, reason },
                        },
                    );
                }
            }
        }
    }

    fn open_node(&mut self, node: Node) {
        match self.topic.session_id(&node).map(str::to_string) {
            Some(id) => self.open_topic_session(id),
            None => self
                .notes
                .push("This conversation has not started yet.".into()),
        }
    }

    fn claim_topic_action(&mut self, key: String) -> bool {
        if self.pending_topic_actions.insert(key) {
            return true;
        }
        self.notes
            .push("That topic action is already in progress.".into());
        false
    }

    fn confirm_topic_action(&mut self, topic_id: String, action: ConfirmedAction) {
        match action {
            ConfirmedAction::Approve | ConfirmedAction::ApproveAndStart => {
                let Some(source_session_id) = self
                    .topic
                    .topic(&topic_id)
                    .map(|topic| topic.source_session_id.clone())
                else {
                    return;
                };
                if !self.claim_topic_action(format!("approve:{topic_id}")) {
                    return;
                }
                self.request(
                    Pending::TopicApprove {
                        topic_id: topic_id.clone(),
                        source_session_id,
                        start_after_approval: action == ConfirmedAction::ApproveAndStart,
                    },
                    Request::ApproveTopic {
                        approval: TopicApprovalRequest { topic_id },
                    },
                );
            }
            ConfirmedAction::Start => self.start_topic(topic_id),
            ConfirmedAction::Cancel => {
                if self.claim_topic_action(format!("cancel:{topic_id}")) {
                    self.request(
                        Pending::TopicCancel {
                            topic_id: topic_id.clone(),
                        },
                        Request::CancelTopic { topic_id },
                    );
                }
            }
            ConfirmedAction::Recover => {
                if self.claim_topic_action(format!("recover:{topic_id}")) {
                    self.request(
                        Pending::TopicRecover {
                            topic_id: topic_id.clone(),
                        },
                        Request::RecoverTopic {
                            recovery: TopicRecoveryRequest { topic_id },
                        },
                    );
                }
            }
            ConfirmedAction::Retry { feature_id } => {
                if self.claim_topic_action(format!("retry:{topic_id}:{feature_id}")) {
                    self.request(
                        Pending::TopicRetry {
                            topic_id: topic_id.clone(),
                            feature_id: feature_id.clone(),
                        },
                        Request::RetryTopicFeature {
                            retry: TopicFeatureRetryRequest {
                                topic_id,
                                feature_id,
                            },
                        },
                    );
                }
            }
        }
    }

    fn start_topic(&mut self, topic_id: String) {
        if let Some(topic) = self
            .topic
            .topic(&topic_id)
            .filter(|topic| topic.status != TopicStatus::Approved)
        {
            self.notes.push(format!(
                "“{}” is {}; only an approved topic can start.",
                topic.name,
                topic::topic_status_label(topic)
            ));
            return;
        }
        if !self.claim_topic_action(format!("start:{topic_id}")) {
            return;
        }
        self.request(
            Pending::TopicStart {
                topic_id: topic_id.clone(),
            },
            Request::StartTopicWorkflow { topic_id },
        );
    }

    pub(crate) fn topic_permission_event(&mut self, event: Event) {
        match event {
            Event::HarnessPermissionRequested {
                permission_id,
                session_id,
                topic_id,
                attempt_id,
                harness,
                acp_agent,
                title,
                kind,
                raw_input,
                options,
            } => self.topic.push_permission(topic::HarnessPermission {
                permission_id,
                session_id,
                topic_id,
                attempt_id,
                harness,
                acp_agent,
                title,
                kind,
                raw_input,
                options,
            }),
            Event::HarnessPermissionClosed {
                permission_id,
                option_id,
                by,
            } => {
                let closed = self.topic.close_permission(&permission_id);
                if let (Some(permission), Some(rule)) = (
                    closed,
                    by.as_deref().and_then(|by| by.strip_prefix("rule:")),
                ) {
                    let answer = option_id
                        .and_then(|id| permission.options.into_iter().find(|o| o.option_id == id))
                        .map_or_else(|| "denied".to_string(), |option| option.name);
                    self.notes.push(format!(
                        "Topic rule {rule} answered \"{}\": {answer}.",
                        permission.title
                    ));
                }
            }
            _ => {}
        }
    }

    pub(crate) fn topic_changed(&mut self, topic_id: String) {
        if self.topic.enabled() && self.offline.is_none() {
            self.request(
                Pending::TopicGet {
                    topic_id: topic_id.clone(),
                    epoch: self.topic_epoch,
                },
                Request::GetTopic { topic_id },
            );
        }
    }

    fn topic_name(&self, topic_id: &str) -> String {
        self.topic
            .topic(topic_id)
            .map(|topic| topic.name.clone())
            .unwrap_or_else(|| topic_id.to_string())
    }

    pub(crate) fn topic_reply(
        &mut self,
        kind: Pending,
        ok: bool,
        result: Option<serde_json::Value>,
        error: Option<String>,
    ) {
        let reason = error.unwrap_or_else(|| "unexpected daemon reply".into());
        match kind {
            Pending::TopicCapability { epoch } => {
                if epoch != self.topic_epoch {
                    return;
                }
                let enabled = ok
                    && result
                        .as_ref()
                        .and_then(|result| result["features"].as_array())
                        .is_some_and(|features| {
                            features
                                .iter()
                                .any(|feature| feature.as_str() == Some(topic::CAPABILITY))
                        });
                self.topic.set_capability(enabled);
                if ok
                    && result
                        .as_ref()
                        .and_then(|value| value["features"].as_array())
                        .is_some_and(|features| {
                            features.iter().any(|feature| {
                                feature == formless_protocol::MAIN_CHAT_BACKEND_FEATURE
                            })
                        })
                {
                    self.send_request(
                        Pending::MainBackendSubscription,
                        Request::SubscribeMainChatBackend,
                    );
                }
                if enabled {
                    self.refresh_topics();
                }
            }
            Pending::MainBackendCatalog => {
                match parse!(formless_protocol::MainChatBackends, ok, result) {
                    Some(catalog) => self.topic.open_main_backend(catalog),
                    None => self
                        .notes
                        .push(format!("Main Chat backend unavailable: {reason}")),
                }
            }
            Pending::MainBackendSaved => {
                match parse!(formless_protocol::MainChatBackend, ok, result) {
                    Some(backend) => self.notes.push(format!("Main Chat: {}", backend.label())),
                    None => self
                        .notes
                        .push(format!("Main Chat backend not saved: {reason}")),
                }
            }
            Pending::TopicMain { generation, open } => {
                if generation != self.topic_main_generation {
                    return;
                }
                match parse!(SessionInfo, ok, result) {
                    Some(main) => {
                        let id = main.id.clone();
                        self.topic.set_main(main);
                        if open {
                            self.open_topic_session(id);
                        }
                    }
                    None if open => self
                        .notes
                        .push(format!("Main Chat is unavailable: {reason}")),
                    None => {}
                }
            }
            Pending::TopicList { generation } => {
                if generation != self.topic_list_generation {
                    return;
                }
                // Periodic refreshes stay quiet on failure.
                let Some(topics) = parse!(Vec<TopicInfo>, ok, result) else {
                    return;
                };
                if let Some(topic_id) = self.topic.update_topics(topics) {
                    self.topic.mark_pending_reviewed(&topic_id);
                    self.notes.push(format!(
                        "Topic proposal “{}” needs approval: /topic {topic_id} to review. Nothing moves until you approve.",
                        self.topic_name(&topic_id)
                    ));
                }
            }
            Pending::TopicGet { topic_id, epoch } => {
                if epoch != self.topic_epoch {
                    return;
                }
                if let Some(topic) =
                    parse!(TopicInfo, ok, result).filter(|topic| topic.id == topic_id)
                {
                    self.topic.upsert_topic(topic, false);
                }
            }
            Pending::TopicPropose => match parse!(TopicInfo, ok, result) {
                Some(topic) => {
                    let topic_id = topic.id.clone();
                    let review = self.topic.proposal_is_sending();
                    self.topic.upsert_topic(topic, review);
                    if review {
                        self.topic.close_overlay();
                        self.topic.open_review(&topic_id);
                    }
                    self.notes.push(
                        "Topic proposed. Review it to approve or reject; nothing has moved yet."
                            .into(),
                    );
                }
                None => {
                    self.topic.proposal_failed();
                    self.notes.push(format!("Topic proposal failed: {reason}"));
                }
            },
            Pending::TopicApprove {
                topic_id,
                source_session_id,
                start_after_approval,
            } => {
                self.pending_topic_actions
                    .remove(&format!("approve:{topic_id}"));
                match parse!(TopicInfo, ok, result) {
                    Some(topic) => {
                        let name = topic.name.clone();
                        self.topic.upsert_topic(topic, false);
                        if self.current.as_deref() == Some(source_session_id.as_str()) {
                            self.request_session_page(source_session_id);
                        }
                        self.notes.push(format!(
                            "Approved “{name}”: the selected requests moved into the topic."
                        ));
                        if start_after_approval {
                            self.start_topic(topic_id);
                        }
                    }
                    None => self.notes.push(format!(
                        "Topic approval failed: {reason}. Nothing moved or started."
                    )),
                }
            }
            Pending::TopicStart { topic_id } => {
                self.pending_topic_actions
                    .remove(&format!("start:{topic_id}"));
                match parse!(TopicInfo, ok, result) {
                    Some(topic) => {
                        let name = topic.name.clone();
                        self.topic.upsert_topic(topic, false);
                        self.notes.push(format!(
                            "Started “{name}”. Formless runs it from the Topic Chat; nothing merges or pushes automatically."
                        ));
                    }
                    None => self.notes.push(format!("Workflow start failed: {reason}")),
                }
            }
            Pending::TopicCancel { topic_id } => {
                self.pending_topic_actions
                    .remove(&format!("cancel:{topic_id}"));
                self.topic_updated(
                    ok,
                    result,
                    &reason,
                    "Topic cancelled; running harness work was stopped.",
                );
            }
            Pending::TopicControl {
                topic_id: Some(_),
                done,
            } => self.topic_updated(ok, result, &reason, &done),
            Pending::TopicControl { topic_id: None, .. } => {
                match parse!(Vec<formless_protocol::HarnessAvailability>, ok, result) {
                    Some(harnesses) if harnesses.is_empty() => {
                        self.notes.push("No harnesses reported.".into())
                    }
                    Some(harnesses) => {
                        let ready = ready_harness_count(&harnesses);
                        let total = harnesses.len();
                        for harness in harnesses {
                            self.notes.push(topic::harness_availability_line(&harness));
                        }
                        self.notes.push(format!(
                            "Harnesses: {ready} of {total} ready · /notes lists them all."
                        ));
                    }
                    None => self.notes.push(format!("Harness check failed: {reason}")),
                }
            }
            Pending::TopicPermission { permission_id } => {
                if !ok {
                    self.notes.push(format!(
                        "Permission answer for {permission_id} failed: {reason}. The harness treats it as denied."
                    ));
                }
            }
            Pending::TopicReject { topic_id } => {
                self.pending_topic_actions
                    .remove(&format!("reject:{topic_id}"));
                self.topic_updated(ok, result, &reason, "Proposal rejected; no requests moved.");
            }
            Pending::TopicRecover { topic_id } => {
                self.pending_topic_actions
                    .remove(&format!("recover:{topic_id}"));
                self.topic_updated(ok, result, &reason, "Topic recovery requested.");
            }
            Pending::TopicRetry {
                topic_id,
                feature_id,
            } => {
                self.pending_topic_actions
                    .remove(&format!("retry:{topic_id}:{feature_id}"));
                self.topic_updated(
                    ok,
                    result,
                    &reason,
                    "Work item reset. Start the topic again to run it (/topic start).",
                );
            }
            _ => {}
        }
    }

    fn topic_updated(
        &mut self,
        ok: bool,
        result: Option<serde_json::Value>,
        reason: &str,
        done: &str,
    ) {
        match parse!(TopicInfo, ok, result) {
            Some(topic) => {
                self.topic.upsert_topic(topic, false);
                self.notes.push(done.into());
            }
            None => self.notes.push(format!("Topic action failed: {reason}")),
        }
    }

    /// Nested harness transcripts are read-only; slash commands still work.
    pub(crate) fn topic_blocks_submit(&mut self) -> bool {
        if self.search_mode || !self.topic.current_is_harness(self.current.as_deref()) {
            return false;
        }
        // A harness question takes the typed line as its answer.
        if self
            .questions
            .iter()
            .any(|q| Some(q.session_id.as_str()) == self.current.as_deref())
        {
            return false;
        }
        if matches!(self.bulk.as_ref(), Some((BulkAction::Forget { .. }, _))) {
            return false;
        }
        let text = self.input.expanded();
        if text.starts_with('/')
            && !self.input.is_literal()
            && self.editing_id.is_none()
            && self.editing_queued.is_none()
        {
            return false;
        }
        self.notes.push(
            "Harness conversations are read-only. Use /topics or /main to return to a chat you can send to."
                .into(),
        );
        true
    }
}

impl Pending {
    pub(crate) fn is_topic(&self) -> bool {
        matches!(
            self,
            Pending::TopicCapability { .. }
                | Pending::MainBackendCatalog
                | Pending::MainBackendSaved
                | Pending::TopicMain { .. }
                | Pending::TopicList { .. }
                | Pending::TopicGet { .. }
                | Pending::TopicPropose
                | Pending::TopicApprove { .. }
                | Pending::TopicStart { .. }
                | Pending::TopicReject { .. }
                | Pending::TopicRecover { .. }
                | Pending::TopicRetry { .. }
                | Pending::TopicCancel { .. }
                | Pending::TopicPermission { .. }
                | Pending::TopicControl { .. }
        )
    }
}

/// Chat with the conversation rail (wide) or a breadcrumb (narrow).
pub(crate) fn draw_chat_with_topics(
    f: &mut Frame,
    area: Rect,
    app: &mut App,
) -> Option<keys::ChatFocus> {
    if !app.topic.enabled() {
        return draw_chat(f, area, app);
    }
    let mut chat = area;
    if area.width >= WIDE_RAIL {
        let parts =
            Layout::horizontal([Constraint::Length(RAIL_WIDTH), Constraint::Min(1)]).split(area);
        app.topic
            .draw_rail(f, parts[0], app.current.as_deref(), app.color);
        chat = parts[1];
    }
    if chat.height > 4 {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(chat);
        let crumb = app.topic.breadcrumb(app.current.as_deref());
        let hint = if area.width >= WIDE_RAIL {
            ""
        } else {
            "  ·  /topics"
        };
        f.render_widget(
            Paragraph::new(Line::styled(
                format!(" {crumb}{hint}"),
                crate::ui::dim(app.color),
            )),
            parts[0],
        );
        chat = parts[1];
    }
    draw_chat(f, chat, app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::test_app;

    #[test]
    fn acp_harness_count_and_status_require_verified_readiness() {
        let availability =
            |kind, acp_agent, installed, signed_in| formless_protocol::HarnessAvailability {
                kind,
                acp_agent,
                installed,
                signed_in,
                version: None,
                detail: None,
            };
        let harnesses = vec![
            availability(
                formless_protocol::HarnessKind::Acp,
                Some("gemini".into()),
                true,
                Some(true),
            ),
            availability(
                formless_protocol::HarnessKind::Acp,
                Some("cursor".into()),
                true,
                None,
            ),
            availability(
                formless_protocol::HarnessKind::Acp,
                Some("cline".into()),
                true,
                Some(false),
            ),
            availability(formless_protocol::HarnessKind::Codex, None, true, None),
            availability(
                formless_protocol::HarnessKind::Codex,
                None,
                true,
                Some(false),
            ),
            availability(
                formless_protocol::HarnessKind::Claude,
                None,
                false,
                Some(true),
            ),
        ];

        assert_eq!(ready_harness_count(&harnesses), 2);
        assert!(topic::harness_availability_line(&harnesses[1])
            .contains("unavailable for execution; sign-in readiness cannot be verified"));
        assert!(topic::harness_availability_line(&harnesses[2])
            .contains("unavailable for execution; sign-in required"));
        assert!(topic::harness_availability_line(&harnesses[0]).contains("ready"));
        assert!(
            topic::harness_availability_line(&harnesses[3]).contains("installed (sign-in unknown)")
        );
    }

    fn feature(id: &str, request: &str, status: TopicFeatureStatus) -> TopicFeatureInfo {
        TopicFeatureInfo {
            id: id.into(),
            source_message_id: "m1".into(),
            source_seq: 1,
            request: request.into(),
            status,
            active_attempt_id: None,
            outputs: vec![],
            attempt_count: 0,
            detail: None,
        }
    }

    fn topic(id: &str, status: TopicStatus) -> TopicInfo {
        TopicInfo {
            id: id.into(),
            parent_topic_id: None,
            name: format!("Topic {id}"),
            workspace: Some("/repo".into()),
            workspace_kind: formless_protocol::WorkspaceKind::Git,
            base_revision: Some("base".into()),
            outline: vec![],
            source_session_id: "main".into(),
            topic_session_id: Some(format!("session-{id}")),
            status,
            features: vec![
                feature("x", "Add X", TopicFeatureStatus::Pending),
                feature("y", "Add Y", TopicFeatureStatus::Pending),
            ],
            attempts: vec![],
            created_at: String::new(),
            updated_at: String::new(),
            allow_external_context: false,
            permission_rules: vec![],
            limits: Default::default(),
        }
    }

    fn attempt(topic_id: &str, session: &str, harness: HarnessKind) -> TopicAttemptInfo {
        TopicAttemptInfo {
            id: format!("attempt-{session}"),
            topic_id: topic_id.into(),
            feature_id: "x".into(),
            step_title: if harness == HarnessKind::Claude {
                "Implement"
            } else {
                "Review"
            }
            .into(),
            access: formless_protocol::StepAccess::Write,
            model: None,
            inputs: vec![],
            outputs: vec![],
            summary: None,
            harness,
            acp_agent: None,
            status: TopicAttemptStatus::Running,
            conversation_session_id: session.into(),
            harness_session_id: None,
            detail: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    struct Wire {
        sent: mpsc::Receiver<String>,
        reply: mpsc::Sender<ServerMessage>,
    }

    impl Wire {
        fn requests(&self) -> Vec<RequestEnvelope> {
            self.sent
                .try_iter()
                .map(|line| serde_json::from_str(&line).unwrap())
                .collect()
        }

        fn topic_requests(&self) -> Vec<RequestEnvelope> {
            self.requests()
                .into_iter()
                .filter(|envelope| {
                    matches!(
                        envelope.request,
                        Request::ProposeTopic { .. }
                            | Request::ApproveTopic { .. }
                            | Request::RejectTopic { .. }
                            | Request::StartTopicWorkflow { .. }
                            | Request::RecoverTopic { .. }
                            | Request::SetTopicContextAccess { .. }
                            | Request::SetTopicLimits { .. }
                            | Request::AddTopicPermissionRule { .. }
                            | Request::RemoveTopicPermissionRule { .. }
                            | Request::ListHarnesses
                            | Request::RetryTopicFeature { .. }
                            | Request::CancelTopic { .. }
                    )
                })
                .collect()
        }

        fn respond(&self, app: &mut App, id: u64, value: serde_json::Value) {
            self.reply
                .send(ServerMessage::Response {
                    id,
                    ok: true,
                    result: Some(value),
                    error: None,
                })
                .unwrap();
            app.drain_daemon();
        }
    }

    fn connected(topics: Vec<TopicInfo>) -> (App, Wire) {
        let mut app = test_app();
        let (client, sent) = DaemonClient::recording();
        let (reply, inbox) = mpsc::channel();
        app.client = Some(client);
        app.inbox = Some(inbox);
        app.topic.set_capability(true);
        app.topic.mark_refreshed();
        app.topic.update_topics(topics);
        (app, Wire { sent, reply })
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[test]
    fn approve_and_start_needs_consent_then_moves_refreshes_and_starts_once() {
        let (mut app, wire) = connected(vec![topic("t1", TopicStatus::PendingApproval)]);
        app.current = Some("main".into());
        app.topic_slash("topic", "t1");
        press(&mut app, KeyCode::Char('s'));
        assert!(
            wire.topic_requests().is_empty(),
            "review alone sends nothing"
        );
        press(&mut app, KeyCode::Enter);
        let approve = wire.topic_requests();
        assert_eq!(approve.len(), 1);
        assert!(matches!(
            &approve[0].request,
            Request::ApproveTopic { approval } if approval.topic_id == "t1"
        ));
        wire.respond(
            &mut app,
            approve[0].id,
            serde_json::to_value(topic("t1", TopicStatus::Approved)).unwrap(),
        );
        let after = wire.requests();
        assert!(after
            .iter()
            .any(|e| matches!(&e.request, Request::GetSessionPage { id, limit: Some(100), .. } if id == "main")));
        let starts: Vec<_> = after
            .iter()
            .filter(|e| matches!(&e.request, Request::StartTopicWorkflow { topic_id } if topic_id == "t1"))
            .collect();
        assert_eq!(starts.len(), 1);
        wire.respond(
            &mut app,
            starts[0].id,
            serde_json::to_value(topic("t1", TopicStatus::Running)).unwrap(),
        );
        app.confirm_topic_action("t1".into(), ConfirmedAction::Start);
        assert!(wire.topic_requests().is_empty(), "start is requested once");
    }

    #[test]
    fn approve_only_never_starts_and_cancel_sends_nothing() {
        let (mut app, wire) = connected(vec![topic("t1", TopicStatus::PendingApproval)]);
        app.topic_slash("topic", "t1");
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert!(wire.topic_requests().is_empty());
        app.topic_slash("topic", "t1");
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('y'));
        let approve = wire.topic_requests();
        assert_eq!(approve.len(), 1);
        wire.respond(
            &mut app,
            approve[0].id,
            serde_json::to_value(topic("t1", TopicStatus::Approved)).unwrap(),
        );
        assert!(
            wire.topic_requests().is_empty(),
            "approval alone does not start"
        );
    }

    #[test]
    fn reject_sends_reason_without_approving() {
        let (mut app, wire) = connected(vec![topic("t1", TopicStatus::PendingApproval)]);
        app.topic_slash("topic", "t1");
        press(&mut app, KeyCode::Char('r'));
        press(&mut app, KeyCode::Enter);
        let requests = wire.topic_requests();
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            &requests[0].request,
            Request::RejectTopic { rejection } if rejection.topic_id == "t1" && !rejection.reason.is_empty()
        ));
    }

    fn session(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            forked_from: None,
            fork_point_seq: None,
            name: "Main Chat".into(),
            model: None,
            reasoning_effort: None,
            created_at: String::new(),
            updated_at: String::new(),
            cwd: Some("/work/formless".into()),
            message_count: 0,
            preview: None,
            last_run_status: None,
            pinned: false,
            archived: false,
            tags: Vec::new(),
            instructions: None,
        }
    }

    #[test]
    fn topic_proposal_keeps_the_off_page_source_after_an_archived_refresh() {
        let (mut app, wire) = connected(vec![]);
        let mut source = session("open");
        source.cwd = Some("/work/retained-topic".into());
        app.current = Some(source.id.clone());
        app.topic.set_main(session("main"));
        app.apply_session_list(vec![source], false, None);
        let mut archived = session("archived");
        archived.archived = true;
        app.session_page_archived = Some(true);
        app.apply_session_list(vec![archived], false, None);
        assert!(app.sessions.iter().all(|s| s.id != "open"));
        app.messages = vec![MessageInfo {
            id: "m1".into(),
            session_id: "open".into(),
            seq: 1,
            role: "user".into(),
            content: "Review the retained project".into(),
            created_at: String::new(),
            meta: None,
            generated_by: None,
        }];
        app.topic_slash("topic", "");
        assert!(app.topic.overlay_open());
        assert!(render(&mut app, 120).contains("Review the retained project"));
        press(&mut app, KeyCode::Enter);
        assert!(render(&mut app, 120).contains("/work/retained-topic"));
        press(&mut app, KeyCode::Esc);
        assert!(!app.topic.overlay_open());
        assert!(wire.requests().is_empty());
    }

    #[test]
    fn topic_proposal_needs_matching_metadata_or_the_exact_main_chat() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("missing".into());
        app.topic.set_main(session("main"));
        for info in [None, Some(session("previous"))] {
            app.current_session_info = info;
            app.topic_slash("topic", "new");
            assert!(!app.topic.overlay_open());
            assert!(app.notes.last().unwrap().contains("still loading"));
        }
        app.current = Some("main".into());
        app.topic_slash("topic", "new");
        assert!(app.topic.overlay_open());
        press(&mut app, KeyCode::Esc);
        assert!(wire.requests().is_empty());
    }

    #[test]
    fn manual_proposal_is_reviewed_before_it_is_sent_and_cancel_sends_nothing() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.topic.set_main(session("main"));
        app.messages = vec![MessageInfo {
            id: "m1".into(),
            session_id: "main".into(),
            seq: 1,
            role: "user".into(),
            content: "Let's add X and Y to Formless".into(),
            created_at: String::new(),
            meta: None,
            generated_by: None,
        }];
        app.topic_slash("topic", "");
        assert!(app.topic.overlay_open());
        press(&mut app, KeyCode::Esc);
        assert!(!app.topic.overlay_open());
        assert!(wire.topic_requests().is_empty());

        app.topic_slash("topic", "");
        press(&mut app, KeyCode::Enter);
        for _ in 0..3 {
            press(&mut app, KeyCode::Tab);
        }
        press(&mut app, KeyCode::Right);
        for _ in 0..11 {
            press(&mut app, KeyCode::Enter);
        }
        assert!(
            wire.topic_requests().is_empty(),
            "the review step sends nothing"
        );
        press(&mut app, KeyCode::Enter);
        let requests = wire.topic_requests();
        assert_eq!(requests.len(), 1);
        let Request::ProposeTopic { proposal } = &requests[0].request else {
            panic!("expected a proposal");
        };
        assert_eq!(proposal.message_ids, ["m1"]);
        assert_eq!(proposal.name, "formless");
        assert_eq!(
            proposal.workspace,
            Some(std::path::PathBuf::from("/work/formless"))
        );
        assert_eq!(proposal.parent_topic_id, None);
        let steps: Vec<_> = proposal
            .outline
            .iter()
            .map(|step| (step.title.as_str(), step.harness, step.access))
            .collect();
        assert_eq!(
            steps,
            [
                ("Implement", Some(HarnessKind::Claude), StepAccess::Write),
                ("Review", Some(HarnessKind::Codex), StepAccess::ReadOnly),
            ]
        );
        wire.respond(
            &mut app,
            requests[0].id,
            serde_json::to_value(topic("t1", TopicStatus::PendingApproval)).unwrap(),
        );
        assert!(app.topic.overlay_open());
        assert!(wire.topic_requests().is_empty(), "proposing never approves");
    }

    #[test]
    fn stale_topic_lists_are_ignored() {
        let (mut app, wire) = connected(vec![]);
        app.refresh_topics();
        app.refresh_topics();
        let lists: Vec<_> = wire
            .requests()
            .into_iter()
            .filter(|e| matches!(e.request, Request::ListTopics))
            .collect();
        assert_eq!(lists.len(), 2);
        wire.respond(
            &mut app,
            lists[0].id,
            serde_json::to_value(vec![topic("old", TopicStatus::Running)]).unwrap(),
        );
        assert!(app.topic.topic("old").is_none());
        wire.respond(
            &mut app,
            lists[1].id,
            serde_json::to_value(vec![topic("new", TopicStatus::Running)]).unwrap(),
        );
        assert!(app.topic.topic("new").is_some());
    }

    #[test]
    fn pending_suggestion_is_announced_once_without_approving() {
        let (mut app, wire) = connected(vec![]);
        for _ in 0..2 {
            app.refresh_topics();
            let list = wire
                .requests()
                .into_iter()
                .find(|e| matches!(e.request, Request::ListTopics))
                .unwrap();
            wire.respond(
                &mut app,
                list.id,
                serde_json::to_value(vec![topic("s1", TopicStatus::PendingApproval)]).unwrap(),
            );
        }
        let announced = app
            .notes
            .iter()
            .filter(|note| note.contains("needs approval"))
            .count();
        assert_eq!(announced, 1);
        assert!(wire.topic_requests().is_empty());
    }

    fn permission_event(id: &str) -> Event {
        Event::HarnessPermissionRequested {
            permission_id: id.into(),
            session_id: "claude-1".into(),
            topic_id: "t1".into(),
            attempt_id: "attempt-claude-1".into(),
            harness: HarnessKind::Claude,
            acp_agent: None,
            title: "Run cargo test".into(),
            kind: "execute".into(),
            raw_input: Some(serde_json::json!({ "command": "cargo test" })),
            options: vec![
                formless_protocol::HarnessPermissionOption {
                    option_id: "allow".into(),
                    name: "Allow once".into(),
                    kind: formless_protocol::HarnessPermissionOptionKind::AllowOnce,
                },
                formless_protocol::HarnessPermissionOption {
                    option_id: "always".into(),
                    name: "Always allow".into(),
                    kind: formless_protocol::HarnessPermissionOptionKind::AllowAlways,
                },
            ],
        }
    }

    fn permission_decisions(wire: &Wire) -> Vec<(String, Option<String>)> {
        wire.requests()
            .into_iter()
            .filter_map(|sent| match sent.request {
                Request::HarnessPermissionDecision {
                    permission_id,
                    option_id,
                } => Some((permission_id, option_id)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn harness_permissions_wait_for_the_user_and_esc_denies() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        let (mut app, wire) = connected(vec![running]);
        app.on_event(permission_event("p1"));
        app.on_event(permission_event("p1"));
        app.on_event(permission_event("p2"));
        let screen = render(&mut app, 120);
        assert!(screen.contains("Run cargo test"), "{screen}");
        assert!(screen.contains("Topic t1 / Implement · Claude"), "{screen}");
        assert!(screen.contains("1 more permission"), "{screen}");
        assert!(
            permission_decisions(&wire).is_empty(),
            "nothing is auto-answered"
        );
        press(&mut app, KeyCode::Char('2'));
        let _ = render(&mut app, 120);
        press(&mut app, KeyCode::Esc);
        assert_eq!(
            permission_decisions(&wire),
            [("p1".into(), Some("always".into())), ("p2".into(), None)]
        );
        assert!(!app.topic.overlay_open());
        app.on_event(permission_event("p3"));
        app.on_event(Event::HarnessPermissionClosed {
            permission_id: "p3".into(),
            option_id: None,
            by: None,
        });
        assert!(!app.topic.overlay_open());
        app.on_event(permission_event("p4"));
        app.on_event(Event::HarnessPermissionClosed {
            permission_id: "p4".into(),
            option_id: None,
            by: Some("rule:r7".into()),
        });
        assert!(!app.topic.overlay_open());
        assert_eq!(
            app.notes.last().unwrap(),
            "Topic rule r7 answered \"Run cargo test\": denied."
        );
    }

    #[test]
    fn permission_decisions_require_the_front_prompt_to_be_drawn() {
        let (mut app, wire) = connected(vec![topic("t1", TopicStatus::Running)]);
        app.on_event(permission_event("p1"));
        app.on_event(permission_event("p2"));

        press(&mut app, KeyCode::Char('1'));
        assert!(permission_decisions(&wire).is_empty());

        let _ = render(&mut app, 120);
        let mut repeated = KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE);
        repeated.kind = crossterm::event::KeyEventKind::Repeat;
        app.topic_permission_key(repeated);
        assert!(permission_decisions(&wire).is_empty());

        press(&mut app, KeyCode::Char('1'));
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(
            permission_decisions(&wire),
            [("p1".into(), Some("allow".into()))]
        );

        let _ = render(&mut app, 120);
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(
            permission_decisions(&wire),
            [("p2".into(), Some("allow".into()))]
        );
    }

    #[test]
    fn generated_user_messages_render_with_marker_attribution() {
        let mut app = test_app();
        app.current = Some("s1".into());
        let generated = formless_protocol::MessageInfo {
            id: "generated".into(),
            session_id: "s1".into(),
            seq: 1,
            role: "user".into(),
            content: "Same kickoff text".into(),
            created_at: String::new(),
            meta: None,
            generated_by: Some("topic_kickoff".into()),
        };
        let other_generated = formless_protocol::MessageInfo {
            id: "other-generated".into(),
            session_id: "s1".into(),
            seq: 2,
            role: "user".into(),
            content: "Same kickoff text".into(),
            created_at: String::new(),
            meta: None,
            generated_by: Some("private_internal_marker".into()),
        };
        let genuine = formless_protocol::MessageInfo {
            id: "genuine".into(),
            session_id: "s1".into(),
            seq: 3,
            role: "user".into(),
            content: "Same kickoff text".into(),
            created_at: String::new(),
            meta: None,
            generated_by: None,
        };
        app.messages = vec![generated, other_generated, genuine];

        let screen = render(&mut app, 120);
        assert!(screen.contains("Formless · workflow kickoff"), "{screen}");
        assert!(
            screen.contains("Workflow kickoff for this topic."),
            "{screen}"
        );
        assert!(screen.contains("Formless · generated"), "{screen}");
        assert!(screen.contains("You"), "{screen}");
        assert!(!screen.contains("topic_kickoff"), "{screen}");
        assert!(!screen.contains("private_internal_marker"), "{screen}");
        assert_eq!(screen.matches("Same kickoff text").count(), 2, "{screen}");
    }

    #[test]
    fn cancel_asks_first_then_sends_cancel_topic() {
        let (mut app, wire) = connected(vec![topic("t1", TopicStatus::Running)]);
        app.topic_slash("topic", "cancel t1");
        assert!(wire.topic_requests().is_empty());
        press(&mut app, KeyCode::Enter);
        let requests = wire.topic_requests();
        assert!(matches!(
            &requests[..],
            [sent] if matches!(&sent.request, Request::CancelTopic { topic_id } if topic_id == "t1")
        ));
        wire.respond(
            &mut app,
            requests[0].id,
            serde_json::to_value(topic("t1", TopicStatus::Cancelled)).unwrap(),
        );
        assert!(app.notes.last().unwrap().contains("cancelled"));
        assert_eq!(
            app.topic.topic("t1").unwrap().status,
            TopicStatus::Cancelled
        );
    }

    #[test]
    fn harness_conversations_are_read_only_but_accept_commands() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        let (mut app, wire) = connected(vec![running]);
        app.current = Some("claude-1".into());
        app.input.set("please change this");
        app.submit_chat(false);
        assert!(wire.requests().is_empty());
        assert!(app.notes.last().unwrap().contains("read-only"));
        assert_eq!(app.input.expanded(), "please change this");
        app.input.set("/topics");
        app.submit_chat(false);
        assert!(app.topic.overlay_open());
    }

    #[test]
    fn nested_harness_confirms_only_previewed_memories_without_enabling_chat() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        let (mut app, wire) = connected(vec![running]);
        app.current = Some("claude-1".into());

        app.input.set("please change this");
        app.submit_chat(false);
        assert!(wire.requests().is_empty());
        assert!(app.notes.last().unwrap().contains("read-only"));
        assert_eq!(app.input.expanded(), "please change this");

        let memories: Vec<_> = (0..6)
            .map(|index| {
                serde_json::json!({
                    "id": format!("fixture-{index}"),
                    "text": "marker note",
                    "scope": "global",
                    "author": "user",
                    "session_id": null,
                    "enabled": true,
                    "created_at": "",
                    "updated_at": "",
                    "last_used": null,
                })
            })
            .collect();

        app.input.set("/forget marker");
        app.submit_chat(false);
        let listing = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::ListMemories))
            .expect("/forget should list memories");
        wire.respond(&mut app, listing.id, serde_json::Value::Array(memories));

        app.input.set("/forget marker");
        app.submit_chat(false);
        assert!(matches!(
            app.bulk.as_ref(),
            Some((BulkAction::Forget { .. }, ids)) if ids == &(0..6).map(|i| format!("fixture-{i}")).collect::<Vec<_>>()
        ));

        app.input.set("delete");
        app.submit_chat(false);
        let requests = wire.requests();
        let deleted: Vec<_> = requests
            .iter()
            .filter_map(|request| match &request.request {
                Request::DeleteMemory { id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            deleted,
            (0..6).map(|i| format!("fixture-{i}")).collect::<Vec<_>>()
        );
        assert!(!requests
            .iter()
            .any(|request| matches!(request.request, Request::SendMessage { .. })));
    }

    #[test]
    fn mcp_prompt_waits_in_composer_until_explicit_send() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set(r#"/mcp:fixture:prompt "two words" """#);
        app.submit_chat(false);
        let prompt = wire.requests().into_iter().find(|request| {
            matches!(&request.request, Request::PrepareMcpPrompt { raw_arguments, .. } if raw_arguments == r#""two words" """#)
        }).unwrap();
        wire.respond(&mut app, prompt.id, serde_json::json!({"text": "/help"}));
        assert_eq!(app.input.expanded(), "/help");
        assert!(!wire
            .requests()
            .iter()
            .any(|r| matches!(r.request, Request::SendMessage { .. })));
        app.submit_chat(false);
        assert!(wire.requests().is_empty());
        press(&mut app, KeyCode::F(4));
        assert!(wire.requests().iter().any(
            |r| matches!(&r.request, Request::SendMessage { content, .. } if content == "/help")
        ));
    }

    #[test]
    fn mcp_prompt_requires_a_fresh_submit_and_preserves_a_trailing_backslash() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set("/mcp:fixture:prompt");
        press(&mut app, KeyCode::Enter);
        let request = wire
            .requests()
            .into_iter()
            .find(|r| matches!(r.request, Request::PrepareMcpPrompt { .. }))
            .unwrap();
        let preview = r"MCP prompt from fixture:prompt

[user] C:\work\";
        wire.respond(&mut app, request.id, serde_json::json!({"text": preview}));
        for (code, modifiers) in [
            (KeyCode::Enter, KeyModifiers::NONE),
            (KeyCode::Enter, KeyModifiers::CONTROL),
            (KeyCode::Enter, KeyModifiers::ALT),
            (KeyCode::Char('j'), KeyModifiers::CONTROL),
        ] {
            let mut repeat = KeyEvent::new(code, modifiers);
            repeat.kind = KeyEventKind::Repeat;
            app.key(repeat);
            assert_eq!(app.input.expanded(), preview);
            assert!(!wire
                .requests()
                .iter()
                .any(|r| matches!(r.request, Request::SendMessage { .. })));
        }
        press(&mut app, KeyCode::Enter);
        assert!(wire.requests().is_empty());
        press(&mut app, KeyCode::F(4));
        let requests = wire.requests();
        let sent: Vec<_> = requests
            .iter()
            .filter_map(|r| match &r.request {
                Request::SendMessage { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(sent, [preview]);
    }

    #[test]
    fn mcp_prompt_send_and_queue_require_distinct_f4_even_for_legacy_repeats() {
        for (code, modifiers, mode, action) in [
            (KeyCode::Enter, KeyModifiers::NONE, SendMode::Send, "send"),
            (KeyCode::Enter, KeyModifiers::NONE, SendMode::Steer, "steer"),
            (
                KeyCode::Enter,
                KeyModifiers::CONTROL,
                SendMode::Queue,
                "queue",
            ),
            (KeyCode::Enter, KeyModifiers::ALT, SendMode::Queue, "queue"),
            (
                KeyCode::Char('j'),
                KeyModifiers::CONTROL,
                SendMode::Queue,
                "queue",
            ),
        ] {
            let (mut app, wire) = connected(vec![]);
            app.current = Some("main".into());
            if mode != SendMode::Send {
                app.running_sessions.insert("main".into());
            }
            let preview = r"MCP prompt from fixture:summary

[user] C:\work\";
            app.input.set(preview);
            app.input.mark_mcp_preview();
            press(&mut app, KeyCode::F(4));
            for kind in [
                KeyEventKind::Press,
                KeyEventKind::Press,
                KeyEventKind::Repeat,
                KeyEventKind::Release,
            ] {
                let mut key = KeyEvent::new(code, modifiers);
                key.kind = kind;
                app.key(key);
                assert_eq!(app.input.expanded(), preview);
                assert_eq!(app.input.mcp_submit, Some((mode, app.running())));
            }
            let label = if mode == SendMode::Queue {
                "queue (sends if idle)"
            } else {
                action
            };
            assert!(render(&mut app, 90).contains(&format!("F4: {label} · Esc: edit")));
            assert!(!wire
                .requests()
                .iter()
                .any(|r| matches!(r.request, Request::SendMessage { .. })));
            press(&mut app, KeyCode::F(4));
            press(&mut app, KeyCode::F(4));
            let requests = wire.requests();
            let sent: Vec<_> = requests
                .iter()
                .filter_map(|r| match &r.request {
                    Request::SendMessage {
                        session_id,
                        content,
                        mode,
                        ..
                    } => Some((session_id.as_str(), content.as_str(), *mode)),
                    _ => None,
                })
                .collect();
            assert_eq!(sent, [("main", preview, mode)]);
        }
    }

    #[test]
    fn mcp_prompt_queue_identifies_idle_send_and_rechecks_run_state() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        let preview = "Trip notes";
        app.input.set(preview);
        app.input.mark_mcp_preview();
        let queue = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
        for key in [KeyCode::F(4), KeyCode::Esc] {
            app.key(queue);
            assert!(render(&mut app, 90).contains("F4: send if idle, else queue"));
            app.running_sessions.insert("main".into());
            assert!(render(&mut app, 90).contains("Run changed"));
            press(&mut app, key);
            assert!(wire.requests().is_empty());
            app.key(queue);
            assert!(render(&mut app, 90).contains("F4: queue (sends if idle)"));
            app.running_sessions.clear();
            press(&mut app, key);
            assert!(wire.requests().is_empty());
            assert_eq!(app.input.expanded(), preview);
        }
        app.key(queue);
        assert!(render(&mut app, 90).contains("F4: send if idle, else queue"));
        press(&mut app, KeyCode::F(4));
        assert!(wire.requests().iter().any(|r| matches!(&r.request,
            Request::SendMessage { content, mode: SendMode::Queue, .. } if content == preview)));
        app.input.set("ordinary");
        app.key(queue);
        assert!(wire.requests().iter().any(|r| matches!(&r.request,
            Request::SendMessage { content, mode: SendMode::Queue, .. } if content == "ordinary")));
    }

    #[test]
    fn mcp_prompt_full_selection_can_be_replaced_by_a_typed_question_answer() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.running_sessions.insert("main".into());
        app.input.set("Trip notes");
        app.input.mark_mcp_preview();
        press(&mut app, KeyCode::Enter);
        assert!(app.input.mcp_submit.is_some());
        app.on_event(Event::UserQuestion {
            topic_id: None,
            attempt_id: None,
            question_id: "q1".into(),
            session_id: "main".into(),
            question: "Which folder?".into(),
            options: vec![],
            questions: vec![],
            user_only: true,
        });
        assert_eq!(app.input.mcp_submit, None);
        assert!(render(&mut app, 90).contains("Replace the entire MCP draft to answer"));
        press(&mut app, KeyCode::F(4));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input.expanded(), "Trip notes");
        assert!(wire.requests().is_empty());
        app.input.prepare_selection(true);
        app.input.home();
        for c in "docs".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.input.expanded(), "docs");
        assert!(!app.input.is_mcp_preview() && app.input.is_literal());
        press(&mut app, KeyCode::Enter);
        let replies = wire.requests();
        assert_eq!(replies.len(), 1);
        assert!(
            matches!(&replies[0].request,Request::AnswerQuestion { question_id, answer, .. }
            if question_id == "q1" && answer == "docs")
        );
    }

    #[test]
    fn mcp_prompt_yank_only_replaces_a_whole_different_selection_and_undo_is_unarmed() {
        for (cut, whole, expected, preview) in [
            ("Report", true, "Report", true),
            ("ts", false, "Reports", true),
            ("docs", true, "docs", false),
        ] {
            let (mut app, wire) = connected(vec![]);
            app.current = Some("main".into());
            app.input.set(cut);
            app.input.kill_to_start();
            app.input.set("Report");
            app.input.mark_mcp_preview();
            press(&mut app, KeyCode::Enter);
            assert!(app.input.mcp_submit.is_some());
            app.input.prepare_selection(true);
            if whole {
                app.input.home();
            } else {
                app.input.left();
            }
            app.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
            assert_eq!(app.input.expanded(), expected);
            assert_eq!(app.input.is_mcp_preview(), preview);
            assert!(app.input.is_literal());
            assert_eq!(app.input.mcp_submit, None);
            assert!(app.input.undo());
            assert_eq!(app.input.expanded(), "Report");
            assert!(app.input.is_mcp_preview() && app.input.is_literal());
            assert_eq!(app.input.mcp_submit, None);
            press(&mut app, KeyCode::F(4));
            assert!(wire.requests().is_empty());
        }
    }

    #[test]
    fn mcp_prompt_private_yank_retains_the_explicit_composer_review() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set("Morning notes");
        app.input.mark_mcp_preview();
        app.input.kill_to_start();
        app.input.clear();
        app.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(app.input.expanded(), "Morning notes");
        assert!(app.input.is_literal() && app.input.is_mcp_preview());
        assert_eq!(app.input.mcp_submit, None);
        press(&mut app, KeyCode::Enter);
        assert!(render(&mut app, 90).contains("F4: send"));
        assert!(wire.requests().is_empty());
        press(&mut app, KeyCode::F(4));
        let sent = wire.requests();
        assert_eq!(sent.len(), 1);
        assert!(
            matches!(&sent[0].request, Request::SendMessage { content, mode: SendMode::Send, .. }
            if content == "Morning notes")
        );
    }

    #[test]
    fn mcp_prompt_preserves_both_review_markers_across_literal_draft_restore() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set("Trip notes");
        app.input.project_review_pending = true;
        app.input.mark_mcp_preview();
        app.save_drafts();
        app.input.clear();
        app.load_drafts();
        app.input = app.drafts.remove("main").unwrap().input;
        assert_eq!(app.input.expanded(), "Trip notes");
        assert!(app.input.project_review_pending);
        assert!(app.input.is_literal() && app.input.is_mcp_preview());
        assert!(app.input.mcp_submit.is_none());
        assert_eq!(app.forecast_input(), ForecastInput::default());
        press(&mut app, KeyCode::Enter);
        assert!(render(&mut app, 90).contains("F4: send"));
        assert!(app.input.project_review_pending && wire.requests().is_empty());
    }

    #[test]
    fn mcp_prompt_edit_cue_offers_replacement_or_cancel_for_both_edit_modes() {
        for queued in [false, true] {
            for cancel in [false, true] {
                let (mut app, wire) = connected(vec![]);
                app.current = Some("main".into());
                app.input.set("Trip notes");
                app.input.mark_mcp_preview();
                app.input.kill_to_start();
                app.input.set("Original ");
                app.input.set_literal(true);
                if queued {
                    app.editing_queued = Some(QueuedEdit {
                        id: 7,
                        revision: 3,
                        stale: false,
                    });
                } else {
                    app.messages.push(MessageInfo {
                        id: "m".into(),
                        session_id: "main".into(),
                        seq: 1,
                        role: "user".into(),
                        content: "Original ".into(),
                        created_at: String::new(),
                        meta: None,
                        generated_by: None,
                    });
                    app.editing_id = Some("m".into());
                }
                app.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
                assert_eq!(app.input.expanded(), "Original Trip notes");
                let screen = render(&mut app, 90);
                assert!(
                    screen.contains("Replace the entire MCP draft to save · Esc: cancel edit"),
                    "{screen}"
                );
                assert!(!screen.contains("Enter review"));
                if cancel {
                    press(&mut app, KeyCode::Esc);
                    assert!(app.editing_id.is_none() && app.editing_queued.is_none());
                    assert!(app.input.is_empty() && wire.requests().is_empty());
                    continue;
                }
                app.input.prepare_selection(true);
                app.input.home();
                app.paste("Revised");
                assert!(app.input.is_literal() && !app.input.is_mcp_preview());
                press(&mut app, KeyCode::Enter);
                let sent = wire.requests();
                assert_eq!(sent.len(), 1);
                if queued {
                    assert!(
                        matches!(&sent[0].request, Request::EditQueuedIfCurrent { id: 7, revision: 3, content, .. } if content == "Revised")
                    );
                } else {
                    assert!(
                        matches!(&sent[0].request, Request::EditMessage { message_id, content, .. } if message_id == "m" && content == "Revised")
                    );
                }
            }
        }
    }

    #[test]
    fn mcp_prompt_confirmation_yields_to_lifecycle_review_scroll_and_escape() {
        for key in [KeyCode::Esc, KeyCode::Down] {
            let (mut app, wire) = connected(vec![]);
            app.current = Some("main".into());
            app.input.set("Trip notes");
            app.input.mark_mcp_preview();
            press(&mut app, KeyCode::Enter);
            assert!(app.input.mcp_submit.is_some());
            app.lifecycle_review = Some(LifecycleImpactReview {
                preview: serde_json::from_value(serde_json::json!({
                    "target":"tool", "action":"retire", "id":"t", "name":"fixture",
                    "dependents":[], "sessions":[], "recent_invocations":[], "store_namespaces":[]
                }))
                .unwrap(),
                instruction: "Review".into(),
                scroll: 0,
                max_scroll: std::cell::Cell::new(3),
                visible: std::cell::Cell::new(true),
            });
            assert!(app.mcp_submit_mode(false).is_none());
            press(&mut app, key);
            assert!(app.input.mcp_submit.is_none());
            assert_eq!(app.input.expanded(), "Trip notes");
            assert!(wire.requests().is_empty());
            if key == KeyCode::Down {
                assert_eq!(app.lifecycle_review.as_ref().unwrap().scroll, 1);
            } else {
                assert!(app.lifecycle_review.is_none());
            }
        }
    }

    #[test]
    fn mcp_prompt_can_be_replaced_by_a_yanked_question_answer() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.running_sessions.insert("main".into());
        app.input.set("docs");
        app.input.kill_to_start();
        app.input.set("Trip notes");
        app.input.mark_mcp_preview();
        app.on_event(Event::UserQuestion {
            topic_id: None,
            attempt_id: None,
            question_id: "q1".into(),
            session_id: "main".into(),
            question: "Which folder?".into(),
            options: vec![],
            questions: vec![],
            user_only: true,
        });
        app.input.prepare_selection(true);
        app.input.home();
        app.key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(app.input.expanded(), "docs");
        assert!(!app.input.is_mcp_preview() && app.input.is_literal());
        assert!(wire.requests().is_empty());
        press(&mut app, KeyCode::Enter);
        let replies = wire.requests();
        assert_eq!(replies.len(), 1);
        assert!(
            matches!(&replies[0].request, Request::AnswerQuestion { question_id, answer, .. }
            if question_id == "q1" && answer == "docs")
        );
    }

    #[test]
    fn mcp_prompt_selection_keeps_partial_or_identical_edits_and_undo_unarmed() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set("Trip notes");
        app.input.mark_mcp_preview();
        app.input.prepare_selection(true);
        app.input.left();
        app.input.insert_char('d');
        assert_eq!(app.input.expanded(), "Trip noted");
        assert!(app.input.is_mcp_preview());
        app.input.prepare_selection(true);
        app.input.home();
        assert!(app.input.is_mcp_preview());
        app.paste("Trip noted");
        assert!(app.input.is_mcp_preview());
        press(&mut app, KeyCode::Enter);
        app.input.prepare_selection(true);
        app.input.home();
        app.paste("New answer");
        assert!(!app.input.is_mcp_preview() && app.input.is_literal());
        assert_eq!(app.input.mcp_submit, None);
        assert!(app.input.undo());
        assert_eq!(app.input.expanded(), "Trip noted");
        assert!(app.input.is_mcp_preview() && app.input.is_literal());
        press(&mut app, KeyCode::F(4));
        assert!(wire.requests().is_empty());
    }

    #[test]
    fn mcp_prompt_confirmation_rechecks_mode_and_yields_to_approvals() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        let preview = r"C:\work\";
        app.input.set(preview);
        app.input.mark_mcp_preview();
        for key in [KeyCode::F(4), KeyCode::Esc] {
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.input.mcp_submit, Some((SendMode::Send, false)));
            app.running_sessions.insert("main".into());
            press(&mut app, key);
            assert!(wire.requests().is_empty(), "no steer or interrupt");
            assert_eq!(app.input.expanded(), preview);
            assert_eq!(app.input.mcp_submit, None);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.input.mcp_submit, Some((SendMode::Steer, true)));
            app.running_sessions.clear();
            press(&mut app, key);
            assert!(wire.requests().is_empty(), "no new Run");
            assert_eq!(app.input.expanded(), preview);
        }
        press(&mut app, KeyCode::Enter);
        app.approvals.push_back(ApprovalReq {
            context: None,
            approval_id: "fixture".into(),
            tool_name: "fixture".into(),
            version: 1,
            capabilities: vec![],
            memory_mb: 64,
            detail: None,
            already_allowed: vec![],
            code_preview: None,
            tool_id: None,
            session_id: None,
        });
        press(&mut app, KeyCode::F(4));
        assert_eq!(app.input.mcp_submit, None);
        assert!(wire.requests().is_empty());
        assert_eq!(app.approvals.len(), 1);
        press(&mut app, KeyCode::Char('n'));
        assert!(app.approvals.is_empty());
        let requests = wire.requests();
        assert!(requests.iter().any(|r| matches!(&r.request,
            Request::ApprovalDecision { approval_id, approved: false, .. } if approval_id == "fixture")));
        assert!(!requests
            .iter()
            .any(|r| matches!(r.request, Request::SendMessage { .. })));
        assert_eq!(app.input.expanded(), preview);
    }

    #[test]
    fn mcp_prompt_confirmation_cancels_on_escape_changes_and_session_switches() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        let preview = r"C:\work\";
        app.input.set(preview);
        app.input.mark_mcp_preview();
        let arm = |app: &mut App| {
            press(app, KeyCode::Enter);
            assert_eq!(app.input.mcp_submit, Some((SendMode::Send, false)));
        };
        let check = |app: &mut App, expected: &str| {
            assert_eq!(app.input.mcp_submit, None);
            press(app, KeyCode::F(4));
            assert_eq!(app.input.expanded(), expected);
            assert!(!wire
                .requests()
                .iter()
                .any(|r| matches!(r.request, Request::SendMessage { .. })));
        };
        arm(&mut app);
        press(&mut app, KeyCode::Esc);
        check(&mut app, preview);
        arm(&mut app);
        let mut repeat = KeyEvent::new(KeyCode::F(4), KeyModifiers::NONE);
        repeat.kind = KeyEventKind::Repeat;
        app.key(repeat);
        check(&mut app, preview);
        arm(&mut app);
        press(&mut app, KeyCode::Char('x'));
        check(&mut app, r"C:\work\x");
        assert!(app.input.undo());
        check(&mut app, preview);
        arm(&mut app);
        app.paste("file");
        check(&mut app, r"C:\work\file");
        arm(&mut app);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        check(&mut app, "C:\\work\\file\n");
        arm(&mut app);
        app.switch_session("other".into());
        app.switch_session("main".into());
        check(&mut app, "C:\\work\\file\n");
        arm(&mut app);
        app.input.set("unrelated");
        check(&mut app, "unrelated");
        press(&mut app, KeyCode::Enter);
        assert!(wire.requests().iter().any(
            |r| matches!(&r.request, Request::SendMessage { content, .. } if content == "unrelated")
        ));
    }

    #[test]
    fn mcp_prompt_vim_put_and_dot_preserve_origin_and_exact_draft() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set(r"alpha beta\");
        app.input.mark_mcp_preview();
        app.input.set_modal_cursor(0);
        app.vim_input.mode = vim::Mode::Normal;
        let vim_key = |app: &mut App, code| {
            app.vim_input.key(
                &mut app.input,
                KeyEvent::new(code, KeyModifiers::NONE),
                vim::Surface::Composer,
            );
        };
        for c in "yiwwP".chars() {
            vim_key(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.input.expanded(), r"alpha alphabeta\");
        assert!(app.input.is_mcp_preview());
        for c in "iX".chars() {
            vim_key(&mut app, KeyCode::Char(c));
        }
        vim_key(&mut app, KeyCode::Esc);
        vim_key(&mut app, KeyCode::Char('.'));
        let edited = app.input.expanded();
        assert_eq!(edited.matches('X').count(), 2);
        assert!(app.input.is_mcp_preview() && app.input.is_literal());
        app.input.end();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input.expanded(), edited);
        assert!(wire.requests().is_empty());
        press(&mut app, KeyCode::F(4));
        assert!(wire.requests().iter().any(
            |r| matches!(&r.request, Request::SendMessage { content, .. } if content == &edited)
        ));
    }

    #[test]
    fn mcp_prompt_allows_explicit_newlines_without_changing_typed_text_shortcuts() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set(r"C:\work\");
        app.input.mark_mcp_preview();
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.input.expanded(), "C:\\work\\\n");
        app.input.set("typed\\");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input.expanded(), "typed\n");
        assert!(!wire
            .requests()
            .iter()
            .any(|r| matches!(r.request, Request::SendMessage { .. })));
    }

    #[test]
    fn mcp_prompt_origin_survives_edits_and_history_but_not_unrelated_drafts() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        app.input.set("Preview");
        app.input.mark_mcp_preview();
        app.input.insert_char('\\');
        assert!(app.input.is_mcp_preview());
        let history = [r"recalled\"];
        app.input.history_prev(&history);
        assert!(app.input.is_literal());
        assert!(!app.input.is_mcp_preview());
        app.input.history_next(&history);
        assert!(app.input.is_mcp_preview());
        app.input.set("another");
        app.input.set_literal(true);
        assert!(!app.input.is_mcp_preview());
        assert!(app.input.undo());
        assert!(app.input.is_mcp_preview());
        assert_eq!(app.input.expanded(), r"Preview\");
        app.save_drafts();
        app.input.clear();
        app.load_drafts();
        app.input = app.drafts.remove("main").unwrap().input;
        assert!(app.input.is_mcp_preview());
        app.input.history_prev(&history);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.input.expanded(), "recalled\n");
        assert!(wire.requests().is_empty());
    }

    #[test]
    fn mcp_prompt_does_not_disable_message_or_queue_edit_newlines() {
        for queued in [false, true] {
            let (mut app, wire) = connected(vec![]);
            app.current = Some("main".into());
            app.input.set("old preview");
            app.input.mark_mcp_preview();
            if queued {
                app.queued.push(QueuedMessage {
                    id: 7,
                    content: "work\\".into(),
                    revision: Some(0),
                });
                app.slash("queue edit 1");
            } else {
                app.messages.push(MessageInfo {
                    generated_by: None,
                    id: "m".into(),
                    session_id: "main".into(),
                    seq: 1,
                    role: "user".into(),
                    content: "work\\".into(),
                    created_at: String::new(),
                    meta: None,
                });
                app.slash("edit");
            }
            assert!(app.input.is_literal());
            assert!(!app.input.is_mcp_preview());
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.input.expanded(), "work\n");
            assert_eq!(app.editing_queued.is_some(), queued);
            assert_eq!(app.editing_id.is_some(), !queued);
            assert!(wire.requests().is_empty());
        }
    }

    #[test]
    fn mcp_prompt_typed_aliases_keep_a_final_backslash_but_other_lines_still_wrap() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        for command in [
            r"/prompt fixture:prompt path=C:\work\",
            r"/mcp:fixture:prompt path=C:\work\",
        ] {
            app.input.set(command);
            press(&mut app, KeyCode::Enter);
            assert!(wire.requests().iter().any(|r| matches!(&r.request,
                Request::PrepareMcpPrompt { raw_arguments, .. } if raw_arguments == r"path=C:\work\")));
        }
        for ordinary in ["/prompts", "/promptly", "/mcp log"] {
            app.input.set(&format!("{ordinary} work\\"));
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.input.expanded(), format!("{ordinary} work\n"));
        }
        app.input.set(r"/prompt fixture:prompt path=C:\work\x");
        app.input.left();
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.input.expanded(),
            "/prompt fixture:prompt path=C:\\work\nx"
        );
        app.input.clear();
        app.input
            .history_prev(&[r"/prompt fixture:prompt path=C:\work\"]);
        assert!(app.input.is_literal());
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.input.expanded(),
            "/prompt fixture:prompt path=C:\\work\n"
        );
        assert!(wire.requests().is_empty());
    }

    #[test]
    fn mcp_prompt_keeps_escaped_final_spaces_without_changing_normal_trim() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        for command in ["/mcp:fixture:prompt", "/prompt fixture:prompt"] {
            app.input.set(&format!("  {command} path=end\\ "));
            app.submit_chat(false);
            assert!(
                wire.requests().iter().any(|r| matches!(&r.request,
                Request::PrepareMcpPrompt { raw_arguments, .. } if raw_arguments == "path=end\\ "))
            );
        }
        app.input.set("  ordinary text  ");
        app.submit_chat(false);
        assert!(wire.requests().iter().any(|r| matches!(&r.request,
            Request::SendMessage { content, .. } if content == "ordinary text")));
    }

    #[test]
    fn mcp_prompt_preview_respects_the_session_and_new_drafts() {
        for (session, draft) in [("other", ""), ("main", ""), ("main", "local draft")] {
            let (mut app, wire) = connected(vec![]);
            app.current = Some("main".into());
            app.input
                .set(r#"/prompt fixture:summary "a=b" title='two  words' """#);
            app.submit_chat(false);
            let prompt = wire.requests().into_iter().find(|request| {
                matches!(&request.request, Request::PrepareMcpPrompt { server, name, raw_arguments }
                    if server == "fixture" && name == "summary" && raw_arguments == r#""a=b" title='two  words' """#)
            }).expect("the original quoted arguments must reach the daemon");
            if draft.is_empty() {
                app.switch_session("other".into());
                if session == "main" {
                    app.switch_session("main".into());
                }
            }
            assert_eq!(app.current.as_deref(), Some(session));
            app.input.set(draft);
            wire.respond(
                &mut app,
                prompt.id,
                serde_json::json!({"text": "MCP prompt from fixture:summary\n\n[user] Hello"}),
            );
            assert_eq!(app.input.expanded(), draft);
            assert!(!wire
                .requests()
                .iter()
                .any(|r| matches!(r.request, Request::SendMessage { .. })));
        }
    }

    #[test]
    fn only_the_latest_mcp_prompt_preview_can_fill_the_composer() {
        let (mut app, wire) = connected(vec![]);
        app.current = Some("main".into());
        let request = |app: &mut App, command: &str| {
            app.input.set(command);
            app.submit_chat(false);
            wire.requests()
                .into_iter()
                .find(|req| matches!(req.request, Request::PrepareMcpPrompt { .. }))
                .unwrap()
                .id
        };
        let first = request(&mut app, "/prompt fixture:first");
        let second = request(&mut app, "/mcp:fixture:second");
        wire.respond(
            &mut app,
            first,
            serde_json::json!({"text": "First preview"}),
        );
        assert!(app.input.is_empty());
        wire.respond(
            &mut app,
            second,
            serde_json::json!({"text": "Second preview"}),
        );
        assert_eq!(app.input.expanded(), "Second preview");
        assert!(app.input.is_literal());
        assert!(!wire
            .requests()
            .iter()
            .any(|r| matches!(r.request, Request::SendMessage { .. })));
    }

    #[test]
    fn mcp_prompt_text_cannot_confirm_a_pending_nested_forget() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        let (mut app, wire) = connected(vec![running]);
        app.current = Some("claude-1".into());

        app.input.set("/mcp:fixture:prompt");
        app.submit_chat(false);
        let prompt = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::PrepareMcpPrompt { .. }))
            .expect("MCP prompt request should remain pending");

        let memories: Vec<_> = (0..6)
            .map(|index| {
                serde_json::json!({
                    "id": format!("fixture-{index}"),
                    "text": "marker note",
                    "scope": "global",
                    "author": "user",
                    "session_id": null,
                    "enabled": true,
                    "created_at": "",
                    "updated_at": "",
                    "last_used": null,
                })
            })
            .collect();
        app.input.set("/forget marker");
        app.submit_chat(false);
        let listing = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::ListMemories))
            .expect("/forget should list synthetic memories");
        wire.respond(&mut app, listing.id, serde_json::Value::Array(memories));

        app.input.set("/forget marker");
        app.submit_chat(false);
        assert!(matches!(
            app.bulk.as_ref(),
            Some((BulkAction::Forget { .. }, ids)) if ids == &(0..6).map(|i| format!("fixture-{i}")).collect::<Vec<_>>()
        ));

        wire.respond(&mut app, prompt.id, serde_json::json!({"text":"delete"}));

        let requests = wire.requests();
        assert!(app.bulk.is_none());
        assert!(app
            .notes
            .iter()
            .any(|note| note.contains("MCP prompt response discarded")));
        assert!(app.input.expanded().is_empty());
        assert!(!requests.iter().any(|request| matches!(
            request.request,
            Request::DeleteMemory { .. } | Request::SendMessage { .. }
        )));
    }

    #[test]
    fn loaded_mcp_slash_text_cannot_run_after_pending_nested_forget() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        let (mut app, wire) = connected(vec![running]);
        app.current = Some("claude-1".into());

        app.input.set("/prompt fixture:loaded");
        app.submit_chat(false);
        let prompt = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::PrepareMcpPrompt { .. }))
            .expect("MCP prompt request should remain pending");

        let memories: Vec<_> = (0..6)
            .map(|index| {
                serde_json::json!({
                    "id": format!("fixture-{index}"),
                    "text": "marker note",
                    "scope": "global",
                    "author": "user",
                    "session_id": null,
                    "enabled": true,
                    "created_at": "",
                    "updated_at": "",
                    "last_used": null,
                })
            })
            .collect();
        app.input.set("/forget marker");
        app.submit_chat(false);
        let listing = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::ListMemories))
            .expect("/forget should list synthetic memories");
        wire.respond(&mut app, listing.id, serde_json::Value::Array(memories));
        app.input.set("/forget marker");
        app.submit_chat(false);
        assert!(matches!(
            app.bulk.as_ref(),
            Some((BulkAction::Forget { .. }, ids)) if ids.len() == 6
        ));

        wire.respond(
            &mut app,
            prompt.id,
            serde_json::json!({"text":"/forget marker"}),
        );
        assert!(app.bulk.is_none());
        assert!(app
            .notes
            .iter()
            .any(|note| note.contains("MCP prompt response discarded")));
        assert!(app.input.expanded().is_empty());

        app.submit_chat(false);
        let requests = wire.requests();
        assert!(app.input.expanded().is_empty());
        assert!(!requests.iter().any(|request| matches!(
            request.request,
            Request::ListMemories | Request::DeleteMemory { .. } | Request::SendMessage { .. }
        )));
    }

    #[test]
    fn auto_mcp_prompt_response_cannot_answer_an_open_question_during_forget() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        let (mut app, wire) = connected(vec![running]);
        app.current = Some("claude-1".into());

        app.input.set("/mcp:fixture:prompt");
        app.submit_chat(false);
        let prompt = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::PrepareMcpPrompt { .. }))
            .expect("MCP prompt request should remain pending");

        let memories: Vec<_> = (0..6)
            .map(|index| {
                serde_json::json!({
                    "id": format!("fixture-{index}"),
                    "text": "marker note",
                    "scope": "global",
                    "author": "user",
                    "session_id": null,
                    "enabled": true,
                    "created_at": "",
                    "updated_at": "",
                    "last_used": null,
                })
            })
            .collect();
        app.input.set("/forget marker");
        app.submit_chat(false);
        let listing = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::ListMemories))
            .expect("/forget should list synthetic memories");
        wire.respond(&mut app, listing.id, serde_json::Value::Array(memories));
        app.input.set("/forget marker");
        app.submit_chat(false);
        assert!(matches!(
            app.bulk.as_ref(),
            Some((BulkAction::Forget { .. }, ids)) if ids.len() == 6
        ));

        app.on_event(Event::UserQuestion {
            topic_id: Some("t1".into()),
            attempt_id: Some("claude-1".into()),
            question_id: "q1".into(),
            session_id: "claude-1".into(),
            question: "Which file?".into(),
            options: vec![],
            questions: vec![],
            user_only: true,
        });
        wire.respond(
            &mut app,
            prompt.id,
            serde_json::json!({"text":"answer from MCP"}),
        );

        assert!(app.bulk.is_none());
        assert_eq!(app.questions.len(), 1);
        assert!(app.input.expanded().is_empty());
        assert!(app
            .notes
            .iter()
            .any(|note| note.contains("MCP prompt response discarded")));
        let requests = wire.requests();
        assert!(!requests.iter().any(|request| matches!(
            request.request,
            Request::AnswerQuestion { .. }
                | Request::DeleteMemory { .. }
                | Request::SendMessage { .. }
        )));
    }

    #[test]
    fn user_topic_controls_send_their_requests() {
        let (mut app, wire) = connected(vec![topic("t1", TopicStatus::Approved)]);
        app.topic_slash("topic", "context t1 on");
        app.topic_slash("topic", "limits t1 1 5");
        app.topic_slash("topic", "deny t1 rm -rf *");
        app.topic_slash("topic", "unrule t1 nope");
        assert!(app.notes.last().unwrap().contains("no permission rule"));
        app.topic_slash("topic", "harnesses");
        let requests = wire.topic_requests();
        assert!(matches!(
            &requests[0].request,
            Request::SetTopicContextAccess { topic_id, allow: true } if topic_id == "t1"
        ));
        assert!(matches!(
            &requests[1].request,
            Request::SetTopicLimits { limits, .. }
                if limits.max_retries_per_step == 1 && limits.max_attempts_per_topic == 5
        ));
        assert!(matches!(
            &requests[2].request,
            Request::AddTopicPermissionRule { pattern, decision: formless_protocol::TopicRuleDecision::Reject, harness: None, .. }
                if pattern == "rm -rf *"
        ));
        assert!(matches!(&requests[3].request, Request::ListHarnesses));
        assert_eq!(requests.len(), 4);
        let mut updated = topic("t1", TopicStatus::Approved);
        updated.allow_external_context = true;
        wire.respond(
            &mut app,
            requests[0].id,
            serde_json::to_value(updated).unwrap(),
        );
        assert!(app.topic.topic("t1").unwrap().allow_external_context);
        wire.respond(
            &mut app,
            requests[3].id,
            serde_json::json!([{"kind":"codex","acp_agent":null,"installed":true,"signed_in":false,"version":"1.2","detail":null}]),
        );
        let notes = &app.notes[app.notes.len() - 2..];
        assert_eq!(notes[0], "Codex: signed out · 1.2");
        assert_eq!(notes[1], "Harnesses: 0 of 1 ready · /notes lists them all.");
    }

    #[test]
    fn topic_controls_accept_a_unique_topic_name() {
        let mut named = topic("t1", TopicStatus::Approved);
        named.name = "Accounting".into();
        let mut twin = topic("t2", TopicStatus::Approved);
        twin.name = "Books".into();
        let mut twin2 = topic("t3", TopicStatus::Approved);
        twin2.name = "Books".into();
        let (mut app, wire) = connected(vec![named, twin, twin2]);
        app.topic_slash("topic", "context Accounting on");
        app.topic_slash("topic", "context Books on");
        assert!(app
            .notes
            .last()
            .unwrap()
            .contains("Several topics are named Books"));
        let requests = wire.topic_requests();
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            &requests[0].request,
            Request::SetTopicContextAccess { topic_id, .. } if topic_id == "t1"
        ));
    }

    #[test]
    fn harness_questions_take_typed_answers() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        let (mut app, wire) = connected(vec![running]);
        app.current = Some("claude-1".into());
        app.on_event(Event::UserQuestion {
            topic_id: Some("t1".into()),
            attempt_id: Some("claude-1".into()),
            question_id: "q1".into(),
            session_id: "claude-1".into(),
            question: "Which file?".into(),
            options: vec![],
            questions: vec![],
            user_only: true,
        });
        app.input.set("src/main.rs");
        app.submit_chat(false);
        assert!(wire
            .requests()
            .iter()
            .any(|sent| matches!(&sent.request, Request::AnswerQuestion { question_id, .. } if question_id == "q1")));
    }

    #[test]
    fn permission_prompts_take_keys_before_other_overlays() {
        let (mut app, wire) = connected(vec![topic("t1", TopicStatus::Running)]);
        app.switcher = Some((String::new(), 0));
        app.on_event(permission_event("p1"));
        let screen = render(&mut app, 120);
        assert!(screen.contains("Run cargo test"), "{screen}");
        press(&mut app, KeyCode::Char('1'));
        assert_eq!(permission_decisions(&wire).len(), 1);
        assert_eq!(app.switcher.as_ref().unwrap().0, "");
    }

    #[test]
    fn drafts_and_ids_survive_switching_between_conversations() {
        let mut running = topic("t1", TopicStatus::Running);
        running
            .attempts
            .push(attempt("t1", "codex-1", HarnessKind::Codex));
        let (mut app, _wire) = connected(vec![running.clone()]);
        app.topic.set_main(session("main"));
        app.current = Some("main".into());
        app.input.set("half-written");
        app.open_node(Node::Topic("t1".into()));
        assert_eq!(app.current.as_deref(), Some("session-t1"));
        assert!(app.input.is_empty());
        app.topic.update_topics(vec![running]);
        assert_eq!(app.topic.selected(), &Node::Topic("t1".into()));
        app.open_main_chat();
        assert!(app
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::TopicMain { open: true, .. })));
        app.open_topic_session("main".into());
        assert_eq!(app.current.as_deref(), Some("main"));
        assert_eq!(app.input.expanded(), "half-written");
    }

    #[test]
    fn older_daemons_hide_topic_chats_quietly() {
        let mut app = test_app();
        let (client, sent) = DaemonClient::recording();
        let (reply, inbox) = mpsc::channel();
        app.client = Some(client);
        app.inbox = Some(inbox);
        let wire = Wire { sent, reply };
        app.topic_connected();
        let ping = wire.requests().pop().unwrap();
        assert!(matches!(ping.request, Request::Ping));
        wire.respond(&mut app, ping.id, serde_json::json!({ "features": [] }));
        assert!(!app.topic.enabled());
        app.topic_tick();
        assert!(wire.requests().is_empty());
        app.topic_slash("topics", "");
        assert!(!app.topic.overlay_open());
        assert!(app.notes.last().unwrap().contains("topic_orchestration_v2"));
    }

    #[test]
    fn background_topic_refresh_does_not_create_main_chat() {
        let (mut app, wire) = connected(vec![]);
        app.refresh_topics();
        assert!(wire
            .requests()
            .iter()
            .all(|request| !matches!(request.request, Request::GetMainChat)));

        app.topic_slash("topics", "");
        let main = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::GetMainChat))
            .expect("explicit hierarchy navigation loads Main Chat");
        wire.respond(
            &mut app,
            main.id,
            serde_json::json!({"id":"main","name":"Main Chat","created_at":"","updated_at":""}),
        );

        let before = wire.requests().len();
        app.refresh_topics();
        assert!(wire.requests()[before..]
            .iter()
            .any(|request| matches!(request.request, Request::GetMainChat)));
    }

    #[test]
    fn timed_out_topic_proposal_closes_and_refreshes_without_replay() {
        let (mut app, wire) = connected(vec![]);
        let source: SessionInfo = serde_json::from_value(serde_json::json!({
            "id":"main", "name":"Main Chat", "created_at":"", "updated_at":"", "cwd":"/repo"
        }))
        .unwrap();
        let messages = [formless_protocol::MessageInfo {
            id: "m1".into(),
            session_id: "main".into(),
            seq: 1,
            role: "user".into(),
            content: "Build a feature".into(),
            created_at: String::new(),
            meta: None,
            generated_by: None,
        }];
        app.topic
            .open_proposal(&source, &messages, "/repo", "Work", None);
        app.topic_action(Action::Propose(formless_protocol::TopicProposalRequest {
            parent_topic_id: None,
            source_session_id: "main".into(),
            message_ids: vec!["m1".into()],
            features: vec![],
            name: "Work".into(),
            workspace: Some("/repo".into()),
            outline: vec![],
        }));
        assert!(app.topic.proposal_is_sending());
        let proposal_id = wire
            .requests()
            .into_iter()
            .find(|request| matches!(request.request, Request::ProposeTopic { .. }))
            .unwrap()
            .id;
        app.pending_since.insert(
            proposal_id,
            std::time::Instant::now() - REQUEST_DEADLINE - std::time::Duration::from_secs(1),
        );

        app.expire_pending();

        assert!(!app.topic.overlay_open());
        assert!(app.notes.last().unwrap().contains("outcome is unknown"));
        let requests = wire.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| matches!(request.request, Request::ProposeTopic { .. }))
                .count(),
            0
        );
        assert!(requests
            .iter()
            .any(|request| matches!(request.request, Request::ListTopics)));
    }

    fn render(app: &mut App, width: u16) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, 30)).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn wide_terminals_show_the_hierarchy_and_narrow_ones_a_breadcrumb() {
        let _env = credential_env::EnvGuard::isolated();
        let mut running = topic("t1", TopicStatus::Running);
        running.features[0].status = TopicFeatureStatus::Running;
        running
            .attempts
            .push(attempt("t1", "claude-1", HarnessKind::Claude));
        running
            .attempts
            .push(attempt("t1", "codex-1", HarnessKind::Codex));
        let (mut app, _wire) = connected(vec![topic("t0", TopicStatus::PendingApproval), running]);
        app.current = Some("claude-1".into());
        let wide = render(&mut app, 140);
        for expected in [
            "Main Chat",
            "Topic Chats",
            "Topic t0",
            "Needs approval",
            "Topic t1",
            "Running",
            "Implement · Claude",
            "Review · Codex",
            "read-only",
        ] {
            assert!(wide.contains(expected), "missing {expected}:\n{wide}");
        }
        let narrow = render(&mut app, 80);
        assert!(!narrow.contains("Topic Chats\n"));
        assert!(narrow.contains("Topic t1 / Implement · Claude"), "{narrow}");
        assert!(narrow.contains("/topics"));
        app.topic.open_picker();
        let picker = render(&mut app, 80);
        assert!(picker.contains("Review · Codex"), "{picker}");
    }
}
