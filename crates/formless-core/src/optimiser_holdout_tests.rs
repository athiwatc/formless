use super::*;
use std::path::PathBuf;

struct Fixture {
    daemon: Arc<Daemon>,
    paths: crate::Paths,
    root: PathBuf,
    tool: ToolInfo,
    candidate: CandidateData,
}
impl Fixture {
    fn new(env: &crate::credential_env::EnvGuard, minimum: usize) -> Self {
        Self::with_codes(
            env,
            minimum,
            "function run(){throw new Error('baseline fails');}",
            "function run(){return {ok:true};}",
        )
    }
    fn with_codes(
        env: &crate::credential_env::EnvGuard,
        minimum: usize,
        baseline_code: &str,
        candidate_code: &str,
    ) -> Self {
        Self::with_capabilities(
            env,
            minimum,
            baseline_code,
            candidate_code,
            &Capabilities::default(),
            vec![],
        )
    }
    fn with_capabilities(
        env: &crate::credential_env::EnvGuard,
        minimum: usize,
        baseline_code: &str,
        candidate_code: &str,
        baseline_caps: &Capabilities,
        candidate_caps: Vec<String>,
    ) -> Self {
        env.remove("FORMLESS_BASE_URL");
        env.remove("FORMLESS_MODEL");
        let root =
            std::env::temp_dir().join(format!("formless-paired-gate-{}", uuid::Uuid::new_v4()));
        let paths = crate::Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let mut cfg = Config::default();
        cfg.provider.base_url = "http://127.0.0.1:9/v1".into();
        cfg.provider.model = "no-live-provider".into();
        cfg.optimiser.replay_min_holdout = minimum;
        cfg.save(&paths).unwrap();
        let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
        let input = r#"{"type":"object","properties":{"optional":{"type":"integer"}}}"#;
        let tool = daemon
            .with_store(|st| {
                st.create_tool_version(
                    "held_target",
                    "paired fixture",
                    input,
                    r#"{"type":"object"}"#,
                    baseline_code,
                    baseline_caps,
                    64,
                    "agent",
                )
            })
            .unwrap()
            .0;
        let candidate = CandidateData {
            code: candidate_code.into(),
            description: "candidate".into(),
            input_schema: input.into(),
            output_schema: r#"{"type":"object"}"#.into(),
            capabilities: candidate_caps,
            memory_mb: 64,
        };
        Self {
            daemon,
            paths,
            root,
            tool,
            candidate,
        }
    }
    fn seed(&self, n: usize) {
        self.daemon
            .with_store(|st| {
                for index in 0..n {
                    st.record_invocation(
                        &self.tool.id,
                        1,
                        None,
                        None,
                        None,
                        "failure",
                        "js",
                        &json!({"case":format!("unique-source-{index}"),"optional":1}).to_string(),
                        "",
                        "baseline fails",
                        1,
                        1000,
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }
    fn mixed(&self, n: usize, tag: &str) {
        self.daemon
            .with_store(|st| {
                for index in 0..n {
                    let input = json!({"case":format!("mixed-{index}"),"optional":1}).to_string();
                    st.record_invocation(
                        &self.tool.id,
                        1,
                        None,
                        None,
                        None,
                        "success",
                        "",
                        &input,
                        "{}",
                        "",
                        1,
                        1000,
                    )?;
                    st.record_invocation(
                        &self.tool.id,
                        1,
                        None,
                        None,
                        None,
                        "failure",
                        tag,
                        &input,
                        "",
                        &format!("latest-{tag}-{index}"),
                        1,
                        1000,
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }
    fn attempt(&self) -> (String, ReplaySnapshot) {
        self.daemon
            .with_store(|st| {
                let snapshot = st.create_replay_snapshot(&self.tool.id, 1, 200, 50)?;
                let id = st.create_attempt_with_replay_snapshot(
                    &self.tool.id,
                    1,
                    &self.candidate,
                    0,
                    &snapshot.id,
                )?;
                Ok((id, snapshot))
            })
            .unwrap()
    }
    async fn replay(&self, id: &str) {
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.daemon.replay_and_maybe_promote(
                id.into(),
                &self.daemon.config().unwrap(),
                PromotionApprovals::default(),
            ),
        )
        .await
        .unwrap();
    }
    fn ticket(&self) -> PromotionTicket {
        let mut tickets = self.daemon.promotions.locked();
        assert_eq!(tickets.len(), 1);
        let id = tickets.keys().next().unwrap().clone();
        tickets.remove(&id).unwrap()
    }
    fn version(&self) -> i64 {
        self.daemon
            .with_store(|st| st.get_tool_current(&self.tool.id))
            .unwrap()
            .unwrap()
            .1
            .version
    }
    fn detail(&self, id: &str) -> Value {
        serde_json::from_str(
            &self
                .daemon
                .with_store(|st| st.attempt_scores(id))
                .unwrap()
                .0,
        )
        .unwrap()
    }
    fn status(&self, id: &str) -> String {
        self.daemon
            .with_store(|st| st.get_attempt(id))
            .unwrap()
            .unwrap()
            .status
    }
}

#[tokio::test]
async fn promotion_approval_reports_next_stored_version_after_rollback() {
    let env = crate::credential_env::EnvGuard::isolated();
    let fixture = Fixture::new(&env, 2);
    fixture
        .daemon
        .with_store(|st| {
            assert_eq!(st.next_tool_version_number(&fixture.tool.id)?, 2);
            let (_, version) = st.create_tool_version(
                "held_target",
                "historical second version",
                &fixture.candidate.input_schema,
                &fixture.candidate.output_schema,
                "function run(){return {version:2};}",
                &Capabilities::default(),
                64,
                "test",
            )?;
            assert_eq!(version, 2);
            assert_eq!(
                st.rollback_tool(&fixture.tool.id, 1)?
                    .unwrap()
                    .current_version,
                1
            );
            Ok(())
        })
        .unwrap();

    let session = fixture
        .daemon
        .handle(Request::CreateSession { name: None })
        .await
        .unwrap();
    let session_id = session["id"].as_str().unwrap().to_owned();
    let (attempt_id, _) = fixture.attempt();
    fixture.daemon.request_promotion_ticket(
        &fixture.tool,
        PromotionTicket::widening(attempt_id),
        &fixture.candidate,
    );

    let snapshot = fixture
        .daemon
        .handle(Request::GetSession { id: session_id })
        .await
        .unwrap();
    let event: Event = serde_json::from_value(
        snapshot["pending_events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|event| event["type"] == "promotion_approval_requested")
            .unwrap()
            .clone(),
    )
    .unwrap();
    assert!(matches!(
        event,
        Event::PromotionApprovalRequested {
            version: Some(3),
            ..
        }
    ));
}

#[tokio::test]
async fn narrowing_replay_baseline_keeps_removed_filesystem_grant() {
    let env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("baseline-capability-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("input.txt");
    std::fs::write(&file, "baseline-read").unwrap();
    let filesystem = format!("fs:read:{}", root.display());
    let original_caps = Capabilities::parse(&[filesystem, "net:example.com".into()]).unwrap();
    let path = serde_json::to_string(&file.to_string_lossy().to_string()).unwrap();
    let code = format!("function run() {{ return {{text: fs.read({path})}}; }}");
    let f = Fixture::with_capabilities(
        &env,
        2,
        &code,
        &code,
        &original_caps,
        vec!["net:example.com".into()],
    );
    f.seed(6);
    let (attempt, snapshot) = f.attempt();
    assert!(!snapshot.holdout.is_empty());
    f.daemon
        .replay_and_maybe_promote(
            attempt.clone(),
            &f.daemon.config().unwrap(),
            PromotionApprovals {
                capability_narrowing: true,
                replay_limited: true,
                ..PromotionApprovals::default()
            },
        )
        .await;
    let evidence = f.detail(&attempt);
    let paired = &evidence["holdout"]["paired"];
    let counts = &evidence["holdout"]["paired_counts"];
    assert_eq!(paired["baseline_only"], snapshot.holdout.len());
    assert_eq!(paired["candidate_only"], 0);
    assert_eq!(counts["both_pass"], 0);
    assert_eq!(counts["candidate_only"], 0);
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(unix)]
#[tokio::test]
async fn replay_limited_nested_symlink_cannot_escape_parent_filesystem_ceiling() {
    use std::os::unix::fs::symlink;

    let env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("replay-parent-root-{}", uuid::Uuid::new_v4()));
    let outside =
        std::env::temp_dir().join(format!("replay-outside-root-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let secret = outside.join("private.txt");
    std::fs::write(&secret, "synthetic-private-fixture").unwrap();
    let inside = root.join("inside.txt");
    std::fs::write(&inside, "approved-fixture").unwrap();
    symlink(&outside, root.join("alias")).unwrap();

    let parent_caps = Capabilities::parse(&[format!("fs:read:{}", root.display())]).unwrap();
    let inside_caps = Capabilities::parse(&[format!("fs:read:{}", inside.display())]).unwrap();
    let nested_caps =
        Capabilities::parse(&[format!("fs:read:{}", root.join("alias").display())]).unwrap();
    assert!(parent_caps.covers(&inside_caps));
    assert!(parent_caps.covers(&nested_caps));

    let parent_code = "async function run(){return {value:await tools.call('nested_reader',{})};}";
    let inside_path = serde_json::to_string(&inside.to_string_lossy().to_string()).unwrap();
    let inside_code = format!("function run(){{return {{text:fs.read({inside_path})}};}}");
    let nested_path = serde_json::to_string(&secret.to_string_lossy().to_string()).unwrap();
    let nested_code = format!("function run(){{return {{text:fs.read({nested_path})}};}}");
    let f = Fixture::with_capabilities(&env, 2, parent_code, parent_code, &parent_caps, vec![]);
    f.daemon
        .with_store(|st| {
            st.create_tool_version(
                "nested_inside",
                "approved nested replay fixture",
                "{}",
                r#"{"type":"object"}"#,
                &inside_code,
                &inside_caps,
                64,
                "test",
            )?;
            st.create_tool_version(
                "nested_reader",
                "symlink boundary fixture",
                "{}",
                r#"{"type":"object"}"#,
                &nested_code,
                &nested_caps,
                64,
                "test",
            )?;
            Ok(())
        })
        .unwrap();

    let inside_parent_code =
        "async function run(){return {value:await tools.call('nested_inside',{})};}";
    let result = f
        .daemon
        .replay_exec_with_mode(
            &f.tool.name,
            inside_parent_code,
            r#"{"type":"object"}"#,
            &parent_caps,
            64,
            json!({}),
            &f.tool.name,
            None,
            0,
            Overlay::default(),
            HostMode::ReplayLimited,
        )
        .await
        .unwrap();
    assert_eq!(result["value"]["text"], "approved-fixture");

    let error = f
        .daemon
        .replay_exec_with_mode(
            &f.tool.name,
            parent_code,
            r#"{"type":"object"}"#,
            &parent_caps,
            64,
            json!({}),
            &f.tool.name,
            None,
            0,
            Overlay::default(),
            HostMode::ReplayLimited,
        )
        .await
        .unwrap_err();
    assert!(
        error.contains("exceeds the approved ReplayLimited capability scope"),
        "{error}"
    );
    assert!(!error.contains("synthetic-private-fixture"), "{error}");
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(outside);
}

#[cfg(unix)]
#[tokio::test]
async fn replay_limited_nested_dangling_fs_grant_fails_closed_when_unused() {
    use std::os::unix::fs::symlink;

    let env = crate::credential_env::EnvGuard::isolated();
    let root = std::env::temp_dir().join(format!("replay-dangling-root-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let dangling = root.join("dangling");
    symlink(root.join("missing-target"), &dangling).unwrap();

    let parent_caps = Capabilities::parse(&[format!("fs:read:{}", root.display())]).unwrap();
    let nested_caps = Capabilities::parse(&[format!("fs:read:{}", dangling.display())]).unwrap();
    assert!(parent_caps.covers(&nested_caps));

    let parent_code = "async function run(){return {value:await tools.call('nested_idle',{})};}";
    let nested_code = "function run(){return {ok:true};}";
    let f = Fixture::with_capabilities(&env, 2, parent_code, parent_code, &parent_caps, vec![]);
    f.daemon
        .with_store(|st| {
            st.create_tool_version(
                "nested_idle",
                "unused dangling filesystem scope fixture",
                "{}",
                r#"{"type":"object"}"#,
                nested_code,
                &nested_caps,
                64,
                "test",
            )?;
            Ok(())
        })
        .unwrap();

    let error = f
        .daemon
        .replay_exec_with_mode(
            &f.tool.name,
            parent_code,
            r#"{"type":"object"}"#,
            &parent_caps,
            64,
            json!({}),
            &f.tool.name,
            None,
            0,
            Overlay::default(),
            HostMode::ReplayLimited,
        )
        .await
        .unwrap_err();
    assert!(error.contains("dangling symlink:"), "{error}");
    let _ = std::fs::remove_dir_all(root);
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.daemon.shutdown.cancel();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn manual_edit_supersedes_an_awaiting_candidate_without_overwriting_it() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 2);
    f.seed(10);
    let (id, _) = f.attempt();
    f.replay(&id).await;
    let ticket = f.ticket();
    f.daemon
        .with_store(|st| {
            st.create_tool_version(
                &f.tool.name,
                "manual edit",
                "{}",
                "{}",
                "function run(){return {manual:true};}",
                &Capabilities::default(),
                64,
                "user",
            )
        })
        .unwrap();
    f.daemon.clone().resume_promotion(ticket, true).await;
    assert_eq!(f.status(&id), "discarded");
    assert!(f.detail(&id).to_string().contains("stale"));
    let (tool, version) = f
        .daemon
        .with_store(|st| st.get_tool_current(&f.tool.id))
        .unwrap()
        .unwrap();
    assert_eq!(tool.current_version, 2);
    assert!(version.code.contains("manual:true"));
}

#[tokio::test]
async fn failed_version_insert_is_terminal_and_audited() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 2);
    f.seed(20);
    let (id, _) = f.attempt();
    let connection = rusqlite::Connection::open(f.paths.db_file()).unwrap();
    connection.execute_batch("CREATE TRIGGER refuse_fixture_version BEFORE INSERT ON tool_versions BEGIN SELECT RAISE(ABORT, 'fixture refuses version'); END;").unwrap();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.status(&id), "failed");
    assert!(f
        .detail(&id)
        .to_string()
        .contains("fixture refuses version"));
    let audit = f
        .daemon
        .with_store(|st| st.list_audit(Some("tool.promotion_failed"), None, 10))
        .unwrap();
    assert!(audit
        .iter()
        .any(|row| row.detail.contains(&id) && row.detail.contains("fixture refuses version")));
}

#[tokio::test]
async fn a_promotion_decision_only_applies_to_a_waiting_attempt() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 2);
    f.seed(20);
    let (id, _) = f.attempt();
    f.daemon
        .clone()
        .resume_promotion(PromotionTicket::widening(id.clone()), true)
        .await;
    assert_eq!(f.status(&id), "generated");
    assert_eq!(f.version(), 1);
}

#[tokio::test]
async fn exact_five_vs_six_discordant_wins_select_manual_vs_automatic_promotion() {
    let env = crate::credential_env::EnvGuard::isolated();
    let manual = Fixture::new(&env, 2);
    manual.seed(10);
    let (id, snapshot) = manual.attempt();
    manual.replay(&id).await;
    assert_eq!(snapshot.holdout.len(), 5);
    assert_eq!(manual.version(), 1);
    assert_eq!(manual.status(&id), "awaiting_approval");
    let evidence = manual.detail(&id);
    let paired = &evidence["holdout"]["paired"];
    assert_eq!(paired["n"], 5);
    assert_eq!(paired["candidate_only"], 5);
    assert_eq!(paired["baseline_only"], 0);
    assert_eq!(paired["p_value"], 0.0625);
    assert_eq!(paired["reason"], "not_significant");
    assert_eq!(evidence["holdout"]["paired_counts"]["both_fail"], 0);
    assert!(paired["candidate_ci"].is_array() && paired["baseline_ci"].is_array());
    let ticket = manual.ticket();
    assert!(matches!(ticket.gate, PromotionGate::Holdout(_)));
    manual.daemon.clone().resume_promotion(ticket, true).await;
    assert_eq!(manual.version(), 2);
    assert_eq!(manual.detail(&id)["holdout"]["manual_acknowledged"], true);
    let automatic = Fixture::new(&env, 2);
    automatic.seed(12);
    let (id, snapshot) = automatic.attempt();
    automatic.replay(&id).await;
    assert_eq!(snapshot.holdout.len(), 6);
    assert_eq!(automatic.version(), 2);
    assert_eq!(automatic.status(&id), "promoted");
    assert_eq!(
        automatic.detail(&id)["holdout"]["paired"]["p_value"],
        0.03125
    );
    assert_eq!(
        automatic.detail(&id)["holdout"]["paired"]["eligible_auto"],
        true
    );
    assert!(automatic.daemon.promotions.locked().is_empty());
}

#[tokio::test]
async fn significant_but_small_holdout_waits_and_a_denial_never_changes_the_tool() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 20);
    f.seed(12);
    let (id, _) = f.attempt();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(
        f.detail(&id)["holdout"]["paired"]["reason"],
        "insufficient_holdout"
    );
    assert_eq!(f.detail(&id)["holdout"]["paired"]["p_value"], 0.03125);
    let ticket = f.ticket();
    f.daemon.clone().resume_promotion(ticket, false).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.status(&id), "discarded");
    assert_eq!(f.detail(&id)["holdout"]["holdout_count"], 6);
}

#[tokio::test]
async fn frozen_pairs_survive_new_calls_and_changed_criteria_require_a_new_manual_ack() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 2);
    f.seed(10);
    let (id, snapshot) = f.attempt();
    f.replay(&id).await;
    let ticket = f.ticket();
    let PromotionGate::Holdout(old_context) = &ticket.gate else {
        panic!("holdout ticket");
    };
    let old_context = old_context.clone();
    f.seed(80);
    f.daemon
        .handle(Request::SetSetting {
            key: "optimiser.replay_min_holdout".into(),
            value: json!(6),
        })
        .await
        .unwrap();
    f.daemon.clone().resume_promotion(ticket, true).await;
    assert_eq!(f.version(), 1);
    let refreshed = f.ticket();
    let PromotionGate::Holdout(new_context) = &refreshed.gate else {
        panic!("fresh holdout ticket");
    };
    assert_ne!(&old_context, new_context);
    assert_eq!(
        refreshed
            .approvals
            .evaluation
            .as_ref()
            .unwrap()
            .counts
            .candidate_only,
        5
    );
    let detail = f.detail(&id);
    assert_eq!(detail["holdout"]["snapshot_digest"], snapshot.digest);
    assert_eq!(detail["holdout"]["holdout_count"], 5);
    assert_eq!(detail["holdout"]["paired"]["criteria"]["minimum_n"], 6);
    f.daemon.clone().resume_promotion(refreshed, true).await;
    assert_eq!(f.version(), 2);
    assert_eq!(f.detail(&id)["holdout"]["paired"]["n"], 5);
}

#[tokio::test]
async fn an_unproven_legacy_attempt_keeps_history_but_cannot_resample_or_promote() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 2);
    f.seed(12);
    let id = f
        .daemon
        .with_store(|st| st.create_attempt(&f.tool.id, 1, &f.candidate, 0))
        .unwrap();
    f.daemon
        .with_store(|st| {
            st.update_attempt(
                &id,
                "awaiting_approval",
                "historical replay result",
                Some(1.0),
                Some(0.0),
                6,
                0,
            )
        })
        .unwrap();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.status(&id), "awaiting_approval");
    assert!(f.daemon.promotions.locked().is_empty());
    let (_, candidate, baseline, n, _) = f.daemon.with_store(|st| st.attempt_scores(&id)).unwrap();
    assert_eq!((candidate, baseline, n), (Some(1.0), Some(0.0), 6));
    assert_eq!(f.detail(&id)["holdout"]["action"], "regenerate");
    assert!(f
        .daemon
        .with_store(|st| st.attempt_replay_snapshot(&id))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn audit_or_detail_statistics_cannot_replace_actual_paired_evidence_or_regression_gates() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 2);
    f.seed(10);
    let (id, _) = f.attempt();
    f.daemon
        .with_store(|st| {
            st.set_attempt_holdout_detail(
                &id,
                &json!({"paired":{"eligible_auto":true,"p_value":0.0},"manual_acknowledged":true}),
            )?;
            st.audit("user", "optimiser.holdout_approved", &id)
        })
        .unwrap();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.detail(&id)["holdout"]["paired"]["p_value"], 0.0625);
    let ticket = f.ticket();
    f.daemon
        .with_store(|st| {
            st.create_tool_version(
                "held_target",
                "newer",
                "{}",
                "{}",
                "function run(){return {newer:true};}",
                &Capabilities::default(),
                64,
                "user",
            )
        })
        .unwrap();
    f.daemon.clone().resume_promotion(ticket, true).await;
    assert_eq!(f.version(), 2);
    assert_eq!(f.status(&id), "discarded");
}

#[tokio::test]
async fn weak_holdout_ack_composes_with_capability_network_and_schema_gates_without_early_credit() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env, 2);
    f.seed(10);
    f.daemon
        .with_store(|st| {
            st.create_tool_version(
                "held_caller",
                "caller",
                "{}",
                "{}",
                "function run(i){return tools.call('held_target',i);}",
                &Capabilities::default(),
                64,
                "agent",
            )
        })
        .unwrap();
    let mut schema: Value = serde_json::from_str(&f.candidate.input_schema).unwrap();
    schema["required"] = json!(["optional"]);
    f.candidate.input_schema = schema.to_string();
    f.candidate.capabilities = vec!["net:127.0.0.1".into()];
    let (id, _) = f.attempt();
    f.daemon
        .with_store(|st| st.set_consecutive_failures(&f.tool.id, 2))
        .unwrap();
    f.daemon
        .with_store(|st| st.update_attempt(&id, "awaiting_approval", "widening", None, None, 0, 0))
        .unwrap();
    f.daemon
        .request_promotion_ticket(&f.tool, PromotionTicket::widening(id.clone()), &f.candidate);
    let widening = f.ticket();
    f.daemon.clone().resume_promotion(widening, true).await;
    let weak = f.ticket();
    assert!(matches!(weak.gate, PromotionGate::Holdout(_)));
    assert_eq!(f.version(), 1);
    f.daemon.clone().resume_promotion(weak, true).await;
    let network = f.ticket();
    assert!(matches!(network.gate, PromotionGate::ReplayLimited));
    assert_eq!(f.version(), 1);
    f.daemon.clone().resume_promotion(network, true).await;
    let schema = f.ticket();
    assert!(matches!(schema.gate, PromotionGate::Schema(_)));
    assert_eq!(f.version(), 1);
    assert!(schema.approvals.holdout_context.is_some() && schema.approvals.replay_limited);
    assert_eq!(
        f.daemon
            .with_store(|st| st.get_opt_state(&f.tool.id))
            .unwrap()
            .1,
        2
    );
    f.daemon.clone().resume_promotion(schema, true).await;
    assert_eq!(f.version(), 2);
    assert_eq!(f.status(&id), "promoted");
    assert_eq!(
        f.daemon
            .with_store(|st| st.get_opt_state(&f.tool.id))
            .unwrap()
            .1,
        0
    );
    assert_eq!(
        f.daemon
            .with_store(|st| st.internal_tokens_today("optimiser"))
            .unwrap(),
        0
    );
}

fn seed_narrowing_history(f: &Fixture, grant: &str, exercised: &str) -> (i64, Vec<String>) {
    let capabilities = Capabilities::parse(&[grant.to_string()]).unwrap();
    f.daemon
        .with_store(|st| {
            let (tool, version) = st.create_tool_version(
                "held_target",
                "paired fixture",
                &f.candidate.input_schema,
                &f.candidate.output_schema,
                &f.candidate.code,
                &capabilities,
                64,
                "user",
            )?;
            for index in 0..12 {
                let input = json!({"case":format!("narrowing-{index}"),"optional":1}).to_string();
                let invocation =
                    st.start_invocation(&tool.id, version, None, None, None, &input)?;
                st.set_invocation_capability_evidence(
                    &invocation,
                    &[(grant.to_string(), grant.to_string())],
                    &[exercised.to_string()],
                    true,
                )?;
                st.finish_invocation(&invocation, &tool.id, "success", "", "{}", "", 1, 100)?;
            }
            let current_declarations = capabilities.to_specs();
            let audit = st.capability_audit(&tool.id, version, &current_declarations, 30)?;
            Ok((
                version,
                audit
                    .suggested_narrowing
                    .ok_or_else(|| anyhow!("fixture should support narrowing"))?,
            ))
        })
        .unwrap()
}

fn seed_network_narrowing_history(
    f: &Fixture,
    grant: &str,
    exercised: &str,
    url: &str,
) -> (i64, Vec<String>) {
    let capabilities = Capabilities::parse(&[grant.to_string()]).unwrap();
    f.daemon
        .with_store(|st| {
            let (tool, version) = st.create_tool_version(
                "held_target",
                "paired fixture",
                &f.candidate.input_schema,
                &f.candidate.output_schema,
                &f.candidate.code,
                &capabilities,
                64,
                "user",
            )?;
            for index in 0..12 {
                let input = json!({
                    "case": format!("network-narrowing-{index}"),
                    "optional": 1,
                    "url": url,
                })
                .to_string();
                let invocation =
                    st.start_invocation(&tool.id, version, None, None, None, &input)?;
                st.set_invocation_capability_evidence(
                    &invocation,
                    &[(grant.to_string(), grant.to_string())],
                    &[exercised.to_string()],
                    true,
                )?;
                st.finish_invocation(&invocation, &tool.id, "success", "", "{}", "", 1, 100)?;
            }
            let current_declarations = capabilities.to_specs();
            let audit = st.capability_audit(&tool.id, version, &current_declarations, 30)?;
            Ok((
                version,
                audit
                    .suggested_narrowing
                    .ok_or_else(|| anyhow!("fixture should support narrowing"))?,
            ))
        })
        .unwrap()
}

struct LoopbackGetServer {
    url: String,
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    only_get: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackGetServer {
    fn start() -> Self {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_server = stop.clone();
        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let requests_server = requests.clone();
        let only_get = std::sync::Arc::new(AtomicBool::new(true));
        let only_get_server = only_get.clone();
        let thread = std::thread::spawn(move || {
            while !stop_server.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut method = [0; 4];
                        if stream.read_exact(&mut method).is_err() || &method != b"GET " {
                            only_get_server.store(false, Ordering::SeqCst);
                        }
                        requests_server.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Err(error) => panic!("local replay fixture failed: {error}"),
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/fixture"),
            port,
            stop,
            requests,
            only_get,
            thread: Some(thread),
        }
    }

    fn stop(&mut self) -> (usize, bool) {
        use std::sync::atomic::Ordering;

        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
        (
            self.requests.load(Ordering::SeqCst),
            self.only_get.load(Ordering::SeqCst),
        )
    }
}

impl Drop for LoopbackGetServer {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;

        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

async fn wait_for_attempt(f: &Fixture, id: &str, status: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            if f.status(id) == status {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "attempt {id} did not reach {status}; current status {}: {}",
            f.status(id),
            f.detail(id)
        )
    });
}

#[tokio::test]
async fn user_accepted_narrowing_replays_equal_candidate_and_keeps_rollback_version() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::with_codes(
        &env,
        20,
        "function run(){return {ok:true};}",
        "function run(){return {ok:true};}",
    );
    let (base_version, proposal) =
        seed_narrowing_history(&f, "fs:read:/tmp/root", "fs:read:/tmp/root/file");
    assert_eq!(proposal, ["fs:read:/tmp/root/file"]);
    let cfg = f.daemon.config().unwrap();
    let failure_streak = (cfg.optimiser.give_up_after_failures as i64 - 1).max(0);
    let cooldown_until = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    f.daemon
        .with_store(|st| {
            st.set_consecutive_failures(&f.tool.id, failure_streak)?;
            st.set_cooldown(&f.tool.id, Some(&cooldown_until))?;
            st.set_needs_attention(&f.tool.id, false)
        })
        .unwrap();
    let attempt = f
        .daemon
        .begin_capability_narrowing(&f.tool.id, base_version, &proposal)
        .unwrap();
    assert_eq!(
        f.daemon
            .with_store(|st| st.attempts_today(&f.tool.id))
            .unwrap(),
        0
    );
    wait_for_attempt(&f, &attempt, "awaiting_approval").await;
    assert_eq!(f.version(), base_version);
    assert_eq!(
        f.daemon
            .with_store(|st| st.get_opt_state(&f.tool.id))
            .unwrap(),
        (Some(cooldown_until.clone()), failure_streak)
    );
    assert!(
        !f.daemon
            .with_store(|st| st.get_tool_current(&f.tool.id))
            .unwrap()
            .unwrap()
            .0
            .needs_attention
    );
    let evidence = f.detail(&attempt);
    assert_eq!(
        evidence["holdout"]["paired"]["reason"],
        "insufficient_holdout"
    );
    assert_eq!(evidence["holdout"]["paired"]["criteria"]["minimum_n"], 20);
    let ticket = f.ticket();
    assert!(matches!(&ticket.gate, PromotionGate::Holdout(_)));

    let attempt_record = f
        .daemon
        .with_store(|st| st.get_attempt(&attempt))
        .unwrap()
        .unwrap();
    let (info, _) = f
        .daemon
        .with_store(|st| st.get_tool_current(&f.tool.id))
        .unwrap()
        .unwrap();
    let cfg = f.daemon.config().unwrap();
    f.daemon.promote_attempt_with_approvals(
        &info,
        &attempt,
        &attempt_record.candidate,
        &cfg,
        ticket.approvals,
    );
    assert_eq!(f.version(), base_version);
    let ticket = f.ticket();
    assert!(matches!(&ticket.gate, PromotionGate::Holdout(_)));
    f.daemon.clone().resume_promotion(ticket, true).await;
    assert_eq!(
        f.version(),
        base_version + 1,
        "attempt status {}: {}",
        f.status(&attempt),
        f.detail(&attempt)
    );
    assert_eq!(f.status(&attempt), "promoted");
    assert_eq!(
        f.daemon
            .with_store(|st| st.get_opt_state(&f.tool.id))
            .unwrap(),
        (Some(cooldown_until), failure_streak)
    );
    assert!(
        !f.daemon
            .with_store(|st| st.get_tool_current(&f.tool.id))
            .unwrap()
            .unwrap()
            .0
            .needs_attention
    );
    assert_eq!(f.detail(&attempt)["holdout"]["manual_acknowledged"], true);
    let detail = f
        .daemon
        .with_store(|st| st.tool_detail(&f.tool.id))
        .unwrap()
        .unwrap();
    assert!(detail
        .versions
        .iter()
        .any(|version| version.version == base_version));
    assert_eq!(
        f.daemon
            .with_store(|st| st.rollback_tool(&f.tool.id, base_version))
            .unwrap()
            .unwrap()
            .current_version,
        base_version
    );
}

#[tokio::test]
async fn narrowing_with_network_requests_replay_limited_consent_before_replay() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::with_codes(
        &env,
        2,
        "function run(){return {ok:true};}",
        "function run(){return {ok:true};}",
    );
    let (base_version, proposal) =
        seed_narrowing_history(&f, "net:api.example.com", "net:api.example.com:443");
    let attempt = f
        .daemon
        .begin_capability_narrowing(&f.tool.id, base_version, &proposal)
        .unwrap();
    wait_for_attempt(&f, &attempt, "awaiting_approval").await;
    assert_eq!(f.version(), base_version);
    let ticket = f.ticket();
    assert!(matches!(ticket.gate, PromotionGate::ReplayLimited));
    assert!(ticket.approvals.evaluation.is_none());
    f.daemon.clone().resume_promotion(ticket, true).await;
    let holdout_ticket = f.ticket();
    assert!(matches!(&holdout_ticket.gate, PromotionGate::Holdout(_)));
    assert_eq!(f.version(), base_version);
    f.daemon
        .clone()
        .resume_promotion(holdout_ticket, true)
        .await;
    assert_eq!(f.version(), base_version + 1);
    assert_eq!(f.status(&attempt), "promoted");
}

#[tokio::test]
async fn successful_network_replay_runs_only_after_replay_limited_consent() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let env = crate::credential_env::EnvGuard::isolated();
    let code = "async function run(i) { return {response: await fetch(i.url)}; }";
    let f = Fixture::with_codes(&env, 20, code, code);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://127.0.0.1:{}/fixture", addr.port());
    let stop = Arc::new(AtomicBool::new(false));
    let stop_server = stop.clone();
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_server = requests.clone();
    let only_get = Arc::new(AtomicBool::new(true));
    let only_get_server = only_get.clone();
    let server = std::thread::spawn(move || {
        while !stop_server.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut method = [0; 4];
                    if stream.read_exact(&mut method).is_err() || &method != b"GET " {
                        only_get_server.store(false, Ordering::SeqCst);
                    }
                    requests_server.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(error) => panic!("local replay fixture failed: {error}"),
            }
        }
    });
    let grant = "net:127.0.0.1".to_string();
    let exercised = format!("net:127.0.0.1:{}", addr.port());
    let (base_version, proposal) = seed_network_narrowing_history(&f, &grant, &exercised, &url);
    assert_eq!(proposal, vec![exercised.clone()]);
    let attempt = f
        .daemon
        .begin_capability_narrowing(&f.tool.id, base_version, &proposal)
        .unwrap();
    wait_for_attempt(&f, &attempt, "awaiting_approval").await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    let ticket = f.ticket();
    assert!(matches!(&ticket.gate, PromotionGate::ReplayLimited));
    assert!(ticket.approvals.evaluation.is_none());
    f.daemon.clone().resume_promotion(ticket, true).await;
    let holdout_ticket = f.ticket();
    assert!(matches!(&holdout_ticket.gate, PromotionGate::Holdout(_)));
    assert_eq!(f.version(), base_version);
    assert_eq!(
        f.detail(&attempt)["holdout"]["paired"]["reason"],
        "insufficient_holdout"
    );
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();

    assert!(requests.load(Ordering::SeqCst) > 0);
    assert!(only_get.load(Ordering::SeqCst));
    let detail = f.detail(&attempt);
    assert_eq!(detail["holdout"]["recorded_success_regressions"], 0);
    f.daemon
        .clone()
        .resume_promotion(holdout_ticket, true)
        .await;
    assert_eq!(f.version(), base_version + 1);
}

#[tokio::test]
async fn replay_limited_nested_get_runs_only_after_explicit_consent() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut server = LoopbackGetServer::start();
    let parent_code =
        "async function run(i) { return {response: await tools.call('nested_get', i)}; }";
    let baseline_caps = Capabilities::parse(&["net:127.0.0.1".into()]).unwrap();
    let candidate_scope = format!("net:127.0.0.1:{}", server.port);
    let f = Fixture::with_capabilities(
        &env,
        20,
        parent_code,
        parent_code,
        &baseline_caps,
        vec![candidate_scope.clone()],
    );
    let nested_caps = Capabilities::parse(&[candidate_scope]).unwrap();
    let nested_code = "async function run(i) { await fetch(i.url); return {ok:true}; }";
    let server_url = server.url.clone();
    f.daemon
        .with_store(|st| {
            st.create_tool_version(
                "nested_get",
                "ReplayLimited nested GET fixture",
                r#"{"type":"object"}"#,
                r#"{"type":"object"}"#,
                nested_code,
                &nested_caps,
                64,
                "test",
            )?;
            for index in 0..12 {
                let input = json!({
                    "case": format!("nested-network-replay-{index}"),
                    "optional": 1,
                    "url": server_url.clone(),
                })
                .to_string();
                st.record_invocation(
                    &f.tool.id,
                    1,
                    None,
                    None,
                    None,
                    "failure",
                    "js",
                    &input,
                    "",
                    "synthetic replay input",
                    1,
                    1000,
                )?;
            }
            Ok(())
        })
        .unwrap();

    let (attempt, snapshot) = f.attempt();
    assert!(!snapshot.holdout.is_empty());
    f.daemon
        .with_store(|st| st.set_attempt_kind(&attempt, "capability_narrowing"))
        .unwrap();
    f.daemon
        .replay_and_maybe_promote(
            attempt.clone(),
            &f.daemon.config().unwrap(),
            PromotionApprovals {
                capability_narrowing: true,
                ..PromotionApprovals::default()
            },
        )
        .await;
    assert_eq!(f.status(&attempt), "awaiting_approval");
    assert_eq!(server.requests.load(std::sync::atomic::Ordering::SeqCst), 0);
    let ticket = f.ticket();
    assert!(matches!(&ticket.gate, PromotionGate::ReplayLimited));
    f.daemon.clone().resume_promotion(ticket, true).await;
    let holdout_ticket = f.ticket();
    assert!(matches!(&holdout_ticket.gate, PromotionGate::Holdout(_)));
    assert_eq!(f.version(), 1);

    let (requests, only_get) = server.stop();
    assert!(requests > 0);
    assert!(only_get);
}

#[tokio::test]
async fn replay_limited_nested_get_outside_parent_ceiling_never_connects() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut server = LoopbackGetServer::start();
    let parent_port = if server.port == 1 { 2 } else { 1 };
    let parent_caps = Capabilities::parse(&[format!("net:127.0.0.1:{parent_port}")]).unwrap();
    let nested_caps = Capabilities::parse(&[format!("net:127.0.0.1:{}", server.port)]).unwrap();
    assert!(!parent_caps.covers(&nested_caps));

    let parent_code =
        "async function run(i) { return {response: await tools.call('nested_outside', i)}; }";
    let nested_code = "async function run(i) { await fetch(i.url); return {ok:true}; }";
    let f = Fixture::with_capabilities(&env, 2, parent_code, parent_code, &parent_caps, vec![]);
    f.daemon
        .with_store(|st| {
            st.create_tool_version(
                "nested_outside",
                "out-of-ceiling nested GET fixture",
                r#"{"type":"object"}"#,
                r#"{"type":"object"}"#,
                nested_code,
                &nested_caps,
                64,
                "test",
            )?;
            Ok(())
        })
        .unwrap();

    let result = f
        .daemon
        .replay_exec_with_mode(
            &f.tool.name,
            parent_code,
            r#"{"type":"object"}"#,
            &parent_caps,
            64,
            json!({"url":server.url.clone()}),
            &f.tool.name,
            None,
            0,
            Overlay::default(),
            HostMode::ReplayLimited,
        )
        .await;
    let (requests, _) = server.stop();
    let error = result.expect_err("nested GET outside its parent's ceiling must be rejected");
    assert!(
        error.contains("exceeds the approved ReplayLimited capability scope"),
        "{error}"
    );
    assert_eq!(requests, 0);
}

#[tokio::test]
async fn retired_tool_rejects_previous_replay_limited_consent() {
    let env = crate::credential_env::EnvGuard::isolated();
    let caps = Capabilities::parse(&["net:example.com".into()]).unwrap();
    let code = "function run(){return {ok:true};}";
    let f = Fixture::with_capabilities(&env, 2, code, code, &caps, vec!["net:example.com".into()]);
    f.seed(6);
    let (attempt, _) = f.attempt();
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        f.daemon.replay_and_maybe_promote(
            attempt.clone(),
            &f.daemon.config().unwrap(),
            PromotionApprovals {
                capability_narrowing: true,
                ..PromotionApprovals::default()
            },
        ),
    )
    .await
    .unwrap();
    let ticket = f.ticket();
    assert!(matches!(&ticket.gate, PromotionGate::ReplayLimited));
    f.daemon
        .with_store(|st| st.set_tool_retired(&f.tool.id, true))
        .unwrap()
        .unwrap();
    f.daemon.clone().resume_promotion(ticket, true).await;
    assert_eq!(f.status(&attempt), "discarded");
    assert_eq!(f.version(), 1);
}

#[test]
fn replay_limited_nested_scope_requires_parent_exact_private_scope() {
    let broad = Capabilities::parse(&["net".into()]).unwrap();
    let wildcard = Capabilities::parse(&["net:*.example.com".into()]).unwrap();
    let exact = Capabilities::parse(&["net:api.example.com".into()]).unwrap();
    assert!(!nested_private_network_scopes_within_ceiling(
        &broad, &exact
    ));
    assert!(!nested_private_network_scopes_within_ceiling(
        &wildcard, &exact
    ));
    assert!(nested_private_network_scopes_within_ceiling(&exact, &exact));
}

#[test]
fn replay_limited_prompts_report_real_scope_and_distinguish_offline_repairs() {
    let narrowing =
        replay_limited_approval_reason(true, "net (unscoped)", "net:api.example.com:443");
    assert!(narrowing.contains("baseline uses its original network scope (net (unscoped))"));
    assert!(
        narrowing.contains("Candidate uses its proposed network scope (net:api.example.com:443)")
    );

    let repair = replay_limited_approval_reason(false, "none", "net:api.example.com");
    assert!(repair.contains("replay was offline"));
    assert!(repair.contains("approval is for promotion only"));
    assert!(!repair.contains("consent is required before held-out replay"));
}

#[tokio::test]
async fn narrowing_request_envelopes_reach_daemon_decision_handler() {
    fn request(
        id: &str,
        version: i64,
        proposal: Vec<String>,
        action: formless_protocol::CapabilityNarrowingAction,
    ) -> Request {
        let envelope = RequestEnvelope {
            id: 77,
            protocol: PROTOCOL_VERSION,
            request: Request::DecideCapabilityNarrowing {
                id: id.into(),
                version,
                proposal,
                action,
            },
        };
        let wire = serde_json::to_vec(&envelope).unwrap();
        serde_json::from_slice::<RequestEnvelope>(&wire)
            .unwrap()
            .request
    }

    let env = crate::credential_env::EnvGuard::isolated();
    for (action, decision) in [
        (
            formless_protocol::CapabilityNarrowingAction::Reject,
            "rejected",
        ),
        (
            formless_protocol::CapabilityNarrowingAction::Ignore,
            "dismissed",
        ),
    ] {
        let f = Fixture::with_codes(
            &env,
            20,
            "function run(){return {ok:true};}",
            "function run(){return {ok:true};}",
        );
        let (version, proposal) =
            seed_narrowing_history(&f, "fs:read:/tmp/root", "fs:read:/tmp/root/file");
        let result = f
            .daemon
            .handle(request(&f.tool.id, version, proposal, action))
            .await
            .unwrap();
        assert_eq!(result["decision"], decision);
        let (tool, current) = f
            .daemon
            .with_store(|st| st.get_tool_current(&f.tool.id))
            .unwrap()
            .unwrap();
        let audit = f
            .daemon
            .with_store(|st| st.capability_audit(&tool.id, current.version, &tool.capabilities, 30))
            .unwrap();
        assert_eq!(audit.suggestion_decision.as_deref(), Some(decision));
        assert!(audit.suggested_narrowing.is_none());
    }

    let f = Fixture::with_codes(
        &env,
        20,
        "function run(){return {ok:true};}",
        "function run(){return {ok:true};}",
    );
    let (version, proposal) =
        seed_narrowing_history(&f, "fs:read:/tmp/root", "fs:read:/tmp/root/file");
    let result = f
        .daemon
        .handle(request(
            &f.tool.id,
            version,
            proposal,
            formless_protocol::CapabilityNarrowingAction::Accept,
        ))
        .await
        .unwrap();
    assert_eq!(result["started"], true);
    let attempt = result["attempt_id"].as_str().unwrap();
    wait_for_attempt(&f, attempt, "awaiting_approval").await;
    assert_eq!(f.version(), version);
}

#[tokio::test]
async fn malformed_candidate_output_schema_never_becomes_an_any_schema_replay_success() {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env, 2);
    f.seed(10);
    f.candidate.output_schema = "{not-json".into();
    let (id, _) = f.attempt();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.status(&id), "discarded");
    assert!(f.daemon.promotions.locked().is_empty());
    let report = f.detail(&id);
    assert_eq!(report["holdout"]["paired"]["candidate_passes"], 0);
    assert_eq!(report["holdout"]["paired_counts"]["both_fail"], 5);
    assert_eq!(report["holdout"]["paired"]["eligible_auto"], false);
}

#[tokio::test]
async fn shared_network_denials_leave_real_improvements_awaiting_replay_limited_approval() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::with_capabilities(&env, 2,
        "function run(i){if(i.live)return fetch('http://127.0.0.1:9/'); throw new Error('old failure');}",
        "function run(i){if(i.live)return fetch('http://127.0.0.1:9/'); return {ok:true};}",
        &Capabilities::parse(&["net:127.0.0.1".into()]).unwrap(),
        vec!["net:127.0.0.1".into()]);
    let id = f
        .daemon
        .with_store(|st| {
            for live in [false, true] {
                for index in 0..20 {
                    st.record_invocation(
                        &f.tool.id,
                        1,
                        None,
                        None,
                        None,
                        if live { "success" } else { "failure" },
                        if live { "" } else { "js" },
                        &json!({"live":live,"index":index}).to_string(),
                        "{}",
                        "",
                        1,
                        1000,
                    )?;
                }
            }
            // Each half exceeds the four generation slots, guaranteeing both kinds
            // appear in the holdout regardless of the randomly assigned Tool ID.
            let snapshot = st.create_replay_snapshot(&f.tool.id, 1, 200, 90)?;
            st.create_attempt_with_replay_snapshot(&f.tool.id, 1, &f.candidate, 0, &snapshot.id)
        })
        .unwrap();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.status(&id), "awaiting_approval");
    assert!(matches!(f.ticket().gate, PromotionGate::ReplayLimited));
    let report = f.detail(&id);
    assert!(
        report["holdout"]["paired_counts"]["both_fail"]
            .as_u64()
            .unwrap()
            >= 16
    );
    assert_eq!(report["holdout"]["recorded_success_regressions"], 0);
    assert_eq!(
        f.daemon
            .with_store(|st| st.get_opt_state(&f.tool.id))
            .unwrap()
            .1,
        0
    );
}

#[tokio::test]
async fn removing_a_live_capability_does_not_establish_an_offline_improvement() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::with_capabilities(
        &env,
        2,
        "function run(){return fetch('http://127.0.0.1:9/');}",
        "function run(){return {ok:true};}",
        &Capabilities::parse(&["net:127.0.0.1".into()]).unwrap(),
        vec![],
    );
    f.seed(20);
    let (id, _) = f.attempt();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.status(&id), "awaiting_approval");
    assert!(matches!(f.ticket().gate, PromotionGate::ReplayLimited));
}

#[tokio::test]
async fn narrowing_a_stubbed_grant_requires_promotion_consent_after_offline_replay() {
    let env = crate::credential_env::EnvGuard::isolated();
    let caps = Capabilities::parse(&["env:EXAMPLE".into()]).unwrap();
    let code = "function run(){return {ok:true};}";
    let f = Fixture::with_capabilities(&env, 2, code, code, &caps, vec![]);
    f.seed(20);
    let (id, _) = f.attempt();
    f.daemon
        .replay_and_maybe_promote(
            id.clone(),
            &f.daemon.config().unwrap(),
            PromotionApprovals {
                capability_narrowing: true,
                ..PromotionApprovals::default()
            },
        )
        .await;
    let holdout = f.ticket();
    assert!(matches!(&holdout.gate, PromotionGate::Holdout(_)));
    f.daemon.clone().resume_promotion(holdout, true).await;
    let ticket = f.ticket();
    assert!(matches!(&ticket.gate, PromotionGate::ReplayLimited));
    assert!(ticket.approvals.evaluation.is_some());
    assert_eq!(f.version(), 1);
    f.daemon.clone().resume_promotion(ticket, true).await;
    assert_eq!(f.version(), 2);
}

#[test]
fn offline_or_emulated_capabilities_require_replay_limited_approval() {
    for raw in [
        "net",
        "process",
        "llm",
        "agent",
        "env:TEST_FLAG",
        "clipboard:read",
        "clipboard:write",
        "notify",
        "mcp:example",
        "harness:read",
    ] {
        assert!(
            replay_limited(&Capabilities::parse(&[raw.to_string()]).unwrap()),
            "{raw}"
        );
    }
    assert!(!replay_limited(&Capabilities::default()));
}

#[tokio::test]
async fn recorded_success_regressions_preserve_failure_credit_and_never_offer_manual_override() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::with_codes(
        &env,
        2,
        "function run(){return {ok:true};}",
        "function run(){throw new Error('candidate regresses');}",
    );
    f.daemon
        .with_store(|st| {
            for index in 0..10 {
                st.record_invocation(
                    &f.tool.id,
                    1,
                    None,
                    None,
                    None,
                    "success",
                    "",
                    &json!({"case":index,"optional":1}).to_string(),
                    "{\"ok\":true}",
                    "",
                    1,
                    1000,
                )?;
            }
            st.set_consecutive_failures(&f.tool.id, 2)
        })
        .unwrap();
    let (id, _) = f.attempt();
    f.replay(&id).await;
    assert_eq!(f.version(), 1);
    assert_eq!(f.status(&id), "discarded");
    assert!(f.daemon.promotions.locked().is_empty());
    assert_eq!(
        f.detail(&id)["holdout"]["paired_counts"]["baseline_only"],
        5
    );
    assert_eq!(f.detail(&id)["holdout"]["recorded_success_regressions"], 5);
    assert_eq!(
        f.daemon
            .with_store(|st| st.get_opt_state(&f.tool.id))
            .unwrap()
            .1,
        3
    );
}

#[tokio::test]
async fn mixed_validation_context_keeps_prior_success_guards_without_hiding_the_latest_failure_warning(
) {
    let env = crate::credential_env::EnvGuard::isolated();
    let mut f = Fixture::new(&env, 2);
    f.mixed(12, "validation");
    let mut schema: Value = serde_json::from_str(&f.candidate.input_schema).unwrap();
    schema["required"] = json!(["optional"]);
    f.candidate.input_schema = schema.to_string();
    let (id, snapshot) = f.attempt();
    assert!(snapshot.generation.iter().all(|item| item.recorded_success));
    assert!(snapshot.holdout.iter().all(|item| item.recorded_success));
    let latest = generation_context(&snapshot).unwrap();
    assert!(latest
        .iter()
        .all(|item| !item.recorded_success && item.tag == "validation"));
    assert!(
        matches!(fix_plan(&latest),FixPlan::Rewrite(strategy) if strategy.contains("validation"))
    );
    let detail = f.detail(&id);
    assert_eq!(detail["validation_fix_context"], true);
    assert!(detail["validation_schema_warning"].is_string());
    assert_eq!(
        detail["schema_compatibility"]["compatibility"]["verdict"],
        "breaking"
    );
}

#[tokio::test]
async fn mixed_prior_success_and_latest_capability_denials_make_zero_provider_requests_and_no_attempt(
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("FORMLESS_API_KEY", "private-capability-preflight-key");
    let f = Fixture::new(&env, 2);
    f.mixed(12, "denied-capability");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let mut cfg = f.daemon.config().unwrap();
    cfg.provider.base_url = endpoint.clone();
    cfg.save(&f.paths).unwrap();
    assert_eq!(f.daemon.config().unwrap().provider.base_url, endpoint);
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = requests.clone();
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {_=&mut stopped=>break,accepted=listener.accept()=>{let(stream,_)=accepted.unwrap();counted.fetch_add(1,Ordering::SeqCst);drop(stream);}}
        }
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        f.daemon.optimise_tool(&f.tool.id, &cfg),
    )
    .await;
    let _ = stop.send(());
    task.await.unwrap();
    result.unwrap();
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "known capability-only failures must not pay for model rewrite"
    );
    assert!(f
        .daemon
        .with_store(|st| st.list_attempts(&f.tool.id, 10))
        .unwrap()
        .is_empty());
    assert!(f
        .daemon
        .with_store(|st| st.replay_set(&f.tool.id))
        .unwrap()
        .iter()
        .all(|item| !item.recorded_success && item.tag == "denied-capability"));
    assert_eq!(f.version(), 1);
    assert_eq!(
        f.daemon
            .with_store(|st| st.internal_tokens_today("optimiser"))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn promotion_starts_new_trigger_and_replay_windows() {
    let env = crate::credential_env::EnvGuard::isolated();
    let f = Fixture::new(&env, 2);
    let mut cfg = f.daemon.config().unwrap();
    cfg.metrics.trigger_min_invocations = 5;
    f.seed(32);
    assert!(f.daemon.scan_triggers(&cfg).unwrap().contains(&f.tool.id));
    let (attempt, _) = f.attempt();
    f.replay(&attempt).await;
    assert_eq!(f.version(), 2);
    assert!(!f.daemon.scan_triggers(&cfg).unwrap().contains(&f.tool.id));
    f.daemon
        .with_store(|st| {
            assert_eq!(st.windowed_success(&f.tool.id, 100)?, (0, None));
            assert!(st.replay_set(&f.tool.id)?.is_empty());
            let fresh = st.create_replay_snapshot(&f.tool.id, 2, 20, 50)?;
            assert_eq!(fresh.source_count, 0);
            st.record_invocation(
                &f.tool.id,
                2,
                None,
                None,
                None,
                "success",
                "",
                r#"{"current":true}"#,
                "{}",
                "",
                1,
                1000,
            )?;
            assert_eq!(st.windowed_success(&f.tool.id, 100)?, (1, Some(1.0)));
            let replay = st.replay_set(&f.tool.id)?;
            assert_eq!(replay.len(), 1);
            assert_eq!(replay[0].input, r#"{"current":true}"#);
            Ok(())
        })
        .unwrap();
}
