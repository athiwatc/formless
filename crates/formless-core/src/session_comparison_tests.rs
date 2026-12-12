use super::*;
use crate::provider::Usage;

#[allow(clippy::too_many_arguments)]
fn usage(
    st: &Store,
    session: &str,
    run: &str,
    provider: &str,
    model: &str,
    source: &str,
    prompt: u64,
    cost: Option<f64>,
) {
    st.record_forecast_request(run, source).unwrap();
    st.record_usage_full(
        session,
        run,
        provider,
        model,
        &Usage {
            prompt_tokens: prompt,
            completion_tokens: 1,
            cost,
            reported: 3,
            ..Default::default()
        },
        source,
    )
    .unwrap();
}
fn paid_turn(st: &Store, session: &str, content: &str, cost: f64) -> String {
    st.append_message(session, "user", "new task").unwrap();
    let run = st.create_run(session).unwrap();
    usage(st, session, &run, "default", "model", "run", 10, Some(cost));
    st.append_message(session, "assistant", content).unwrap();
    st.set_run_status(&run, "completed").unwrap();
    run
}

#[test]
fn batched_request_coverage_matches_the_single_run_checks() {
    let st = Store::open_in_memory().unwrap();
    let session = st.create_session(None).unwrap().id;
    let other = st.create_session(None).unwrap().id;
    let complete = paid_turn(&st, &session, "complete", 1.0);
    st.bump_run_steps(&complete).unwrap();
    // A Run's coverage keys by Run ID, including non-main requests and
    // records attached to a different Session in older or imported data.
    usage(
        &st,
        &other,
        &complete,
        "alternate",
        "tool-model",
        "tool",
        5,
        Some(1.0),
    );
    let missing = paid_turn(&st, &session, "missing request", 1.0);
    st.record_forecast_request(&missing, "run").unwrap();
    let unobserved = paid_turn(&st, &session, "unobserved usage", 1.0);
    st.ex(
        "UPDATE run_usage SET usage_complete=0 WHERE run_id=?1",
        [&unobserved],
    )
    .unwrap();
    let too_many_steps = paid_turn(&st, &session, "missing main step", 1.0);
    st.bump_run_steps(&too_many_steps).unwrap();
    st.bump_run_steps(&too_many_steps).unwrap();
    let no_usage = st.create_run(&session).unwrap();
    let invalid_steps = paid_turn(&st, &session, "invalid steps", 1.0);
    st.ex(
        "UPDATE runs SET steps='unknown' WHERE id=?1",
        [&invalid_steps],
    )
    .unwrap();

    let checks = [
        (complete, true),
        (missing, false),
        (unobserved, false),
        (too_many_steps, false),
        (no_usage, false),
    ];
    assert!(st.forecast_usage_complete_for_runs(&[]).unwrap());
    for (run, expected) in &checks {
        assert_eq!(st.forecast_usage_complete(run).unwrap(), *expected);
        assert_eq!(
            st.forecast_usage_complete_for_runs(std::slice::from_ref(run))
                .unwrap(),
            *expected,
        );
    }
    let batch = checks.map(|(run, _)| run);
    assert!(!st.forecast_usage_complete_for_runs(&batch).unwrap());
    for run in [invalid_steps, "missing-run".to_owned()] {
        assert!(st.forecast_usage_complete(&run).is_err());
        assert!(st
            .forecast_usage_complete_for_runs(&[batch[1].clone(), run])
            .is_err());
    }
}

#[test]
fn comparison_checks_coverage_only_for_allocated_nonrunning_runs() {
    let st = Store::open_in_memory().unwrap();
    let parent = st.create_session(None).unwrap();
    let shared = paid_turn(&st, &parent.id, "shared", 5.0);
    let child = st.fork_session(&parent.id, None, None).unwrap().unwrap();
    let owned = paid_turn(&st, &parent.id, "allocatable", 1.0);
    let running = st.create_run(&parent.id).unwrap();
    st.record_forecast_request(&running, "run").unwrap();
    st.ex(
        "UPDATE forecast_request_counts SET expected='invalid' WHERE run_id IN (?1, ?2)",
        [&shared, &running],
    )
    .unwrap();
    let partial = st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .unwrap();
    assert_eq!(partial.left.usage.requests, 1);
    assert_eq!(partial.left.usage.unknown_runs, 0);
    assert_eq!(partial.left.usage.priced_cost_subtotal, 1.0);
    assert!(!partial.left.usage.usage_complete);
    assert!(partial.right.usage.usage_complete);

    // A decode error in an allocated Run is still returned even when the
    // running Run has already made complete coverage impossible.
    st.ex(
        "UPDATE forecast_request_counts SET expected='invalid' WHERE run_id=?1",
        [&owned],
    )
    .unwrap();
    assert!(st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .is_err());
}

#[test]
fn related_comparison_diff_and_cost_exclude_shared_runs_and_copied_history() {
    let st = Store::open_in_memory().unwrap();
    let parent = st.create_session(Some("Parent".into())).unwrap();
    paid_turn(&st, &parent.id, "shared response", 7.0);
    let child = st.fork_session(&parent.id, None, None).unwrap().unwrap();
    paid_turn(&st, &parent.id, "left response", 0.2);
    paid_turn(&st, &child.id, "right response", 0.3);
    let result = st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .unwrap();
    assert_eq!(result.common_ancestor.as_deref(), Some(parent.id.as_str()));
    assert_eq!(result.fork_point_seq, Some(2));
    assert_eq!(result.diff_from_seq, 2);
    assert!(!result.prefix_changed);
    assert!(result.messages.iter().all(|row| row
        .left
        .as_ref()
        .or(row.right.as_ref())
        .unwrap()
        .seq
        > 2));
    assert!(result.messages.iter().any(
        |row| row.kind == "left_only" && row.left.as_ref().unwrap().content == "left response"
    ));
    assert!(result
        .messages
        .iter()
        .any(|row| row.kind == "right_only"
            && row.right.as_ref().unwrap().content == "right response"));
    assert_eq!(result.left.usage.requests, 1);
    assert_eq!(result.left.usage.cost, Some(0.2));
    assert_eq!(result.right.usage.requests, 1);
    assert_eq!(result.right.usage.cost, Some(0.3));
    assert!(result.left.usage.usage_complete && result.right.usage.usage_complete);
    assert_eq!(
        st.list_sessions().unwrap().len(),
        2,
        "comparison cannot create paid model-comparison forks"
    );
}

#[test]
fn deleted_parent_and_nested_siblings_keep_recorded_lineage_without_copying_costs() {
    let st = Store::open_in_memory().unwrap();
    let parent = st.create_session(None).unwrap();
    paid_turn(&st, &parent.id, "original", 8.0);
    let a = st.fork_session(&parent.id, None, Some(1)).unwrap().unwrap();
    let b = st.fork_session(&parent.id, None, None).unwrap().unwrap();
    st.append_message(&a.id, "assistant", "branch a").unwrap();
    let nested = st.fork_session(&a.id, None, None).unwrap().unwrap();
    st.delete_session(&parent.id).unwrap();
    let result = st
        .compare_sessions(&nested.id, &b.id, &crate::Config::default())
        .unwrap();
    assert_eq!(result.common_ancestor.as_deref(), Some(parent.id.as_str()));
    assert_eq!(result.fork_point_seq, Some(1));
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("deleted")));
    assert_eq!(result.left.usage.cost, Some(0.0));
    assert_eq!(result.right.usage.cost, Some(0.0));
    assert_eq!(
        result.right.usage.requests, 0,
        "copied paid response is not a second request"
    );
}

#[test]
fn edited_prefix_and_unknown_roots_compare_full_history_with_explicit_warnings() {
    let st = Store::open_in_memory().unwrap();
    let parent = st.create_session(None).unwrap();
    let original = st
        .append_message(&parent.id, "user", "original prompt")
        .unwrap();
    let child = st.fork_session(&parent.id, None, None).unwrap().unwrap();
    st.edit_message(&parent.id, &original.id, "changed prompt")
        .unwrap();
    let result = st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .unwrap();
    assert!(result.prefix_changed);
    assert_eq!(result.diff_from_seq, 0);
    assert!(result.messages.iter().any(|row| row
        .left
        .as_ref()
        .is_some_and(|m| m.content == "changed prompt")));
    let imported = st
        .import_session(
            "Imported",
            None,
            None,
            &[("user".into(), "unknown past".into(), None)],
            &[],
        )
        .unwrap();
    let unknown = st
        .compare_sessions(&imported.id, &child.id, &crate::Config::default())
        .unwrap();
    assert_eq!(unknown.common_ancestor, None);
    assert_eq!(unknown.fork_point_seq, None);
    assert!(unknown.left.usage.cost.is_none());
    assert!(!unknown.left.usage.usage_complete);
    assert!(unknown
        .warnings
        .iter()
        .any(|warning| warning.contains("No recorded common ancestor")));
}

#[test]
fn straddling_legacy_and_missing_request_coverage_never_become_exact_zero_bills() {
    let st = Store::open_in_memory().unwrap();
    let parent = st.create_session(None).unwrap();
    st.append_message(&parent.id, "user", "prompt copied while Run is in flight")
        .unwrap();
    let run = st.create_run(&parent.id).unwrap();
    usage(
        &st,
        &parent.id,
        &run,
        "default",
        "model",
        "run",
        40,
        Some(0.4),
    );
    let child = st.fork_session(&parent.id, None, None).unwrap().unwrap();
    st.append_message(&parent.id, "assistant", "response after fork")
        .unwrap();
    st.set_run_status(&run, "completed").unwrap();
    let result = st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .unwrap();
    assert_eq!(result.left.usage.unallocated_requests, 1);
    assert_eq!(result.left.usage.unallocated_prompt_tokens, 40);
    assert_eq!(result.left.usage.unknown_runs, 1);
    assert_eq!(result.left.usage.cost, None);
    assert_eq!(result.left.usage.known_records_cost_range, Some([0.0, 0.4]));
    assert_eq!(result.right.usage.cost, Some(0.0));
    st.ex("UPDATE runs SET start_message_id=NULL,start_message_seq=NULL,end_message_id=NULL,end_message_seq=NULL WHERE id=?1",params![run]).unwrap();
    let legacy = st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .unwrap();
    assert_eq!(legacy.left.usage.cost, None);
    assert_eq!(legacy.left.usage.unallocated_requests, 1);
    let extra = paid_turn(&st, &child.id, "known work", 0.1);
    st.record_forecast_request(&extra, "run").unwrap(); // observed usage is missing one physical response
    let incomplete = st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .unwrap();
    assert_eq!(incomplete.right.usage.recorded_prompt_tokens, 10);
    assert_eq!(incomplete.right.usage.priced_cost_subtotal, 0.1);
    assert_eq!(incomplete.right.usage.cost, None);
    assert!(!incomplete.right.usage.usage_complete);
    assert!(incomplete
        .right
        .usage
        .warnings
        .iter()
        .any(|warning| warning.contains("not an upper bound")));
}

#[test]
fn physical_rows_keep_reported_cost_precedence_named_provider_and_nested_model_prices() {
    let st = Store::open_in_memory().unwrap();
    let a = st.create_session(None).unwrap();
    let b = st.create_session(None).unwrap();
    let mut cfg = crate::Config::default();
    let price = |input| crate::config::ModelPrice {
        input,
        output: 0.0,
        cached_input: None,
        cache_write_input: None,
        retrieved_at: None,
    };
    cfg.provider.prices.insert("model".into(), price(1.0));
    let mut served = cfg.provider.clone();
    served.prices.clear();
    served.prices.insert("fallback".into(), price(3.0));
    cfg.providers.insert("served".into(), served);
    st.append_message(&a.id, "user", "accounting fixture")
        .unwrap();
    let run = st.create_run(&a.id).unwrap();
    usage(
        &st,
        &a.id,
        &run,
        "default",
        "model",
        "run",
        1_000_000,
        Some(0.7),
    );
    usage(&st, &a.id, &run, "default", "model", "run", 1_000_000, None);
    usage(
        &st, &a.id, &run, "served", "fallback", "llm", 1_000_000, None,
    );
    st.append_message(&a.id, "assistant", "done").unwrap();
    st.set_run_status(&run, "completed").unwrap();
    let result = st.compare_sessions(&a.id, &b.id, &cfg).unwrap();
    assert!(
        (result.left.usage.cost.unwrap() - 4.7).abs() < 1e-9,
        "reported0.7 + currentdefault1 + actualservedfallback3"
    );
    assert_eq!(result.left.usage.requests, 3);
    assert_eq!(result.left.usage.estimated_requests, 2);
    assert_eq!(result.left.usage.recorded_prompt_tokens, 3_000_000);
    usage(
        &st,
        &a.id,
        &run,
        "removed-provider",
        "model",
        "agent",
        1,
        None,
    );
    let unpriced = st.compare_sessions(&a.id, &b.id, &cfg).unwrap();
    assert_eq!(
        unpriced.left.usage.cost, None,
        "removed provider cannot silently borrow the default price"
    );
    assert!(unpriced
        .left
        .usage
        .unpriced
        .contains(&"removed-provider/model".into()));
}

#[test]
fn comparison_rejects_hidden_sessions_and_cycles_without_mutating_history() {
    let st = Store::open_in_memory().unwrap();
    let a = st.create_session(None).unwrap();
    let b = st.create_session(None).unwrap();
    st.soft_delete_session(&b.id).unwrap();
    assert!(st
        .compare_sessions(&a.id, &b.id, &crate::Config::default())
        .is_err());
    st.restore_session(&b.id).unwrap();
    st.ex(
        "UPDATE sessions SET forked_from=id,fork_point_seq=0 WHERE id=?1",
        params![a.id],
    )
    .unwrap();
    assert!(st
        .compare_sessions(&a.id, &b.id, &crate::Config::default())
        .unwrap_err()
        .to_string()
        .contains("cyclic"));
    assert!(st.list_messages(&a.id).unwrap().is_empty());
}

#[test]
fn large_message_histories_fall_back_without_omission_or_invented_unchanged_rows() {
    let st = Store::open_in_memory().unwrap();
    let a = st.create_session(None).unwrap();
    let b = st.create_session(None).unwrap();
    st.transaction(|st| {
        for _ in 0..1001 {
            st.append_message(&a.id, "assistant", "identical repeated text")?;
            st.append_message(&b.id, "assistant", "identical repeated text")?;
        }
        Ok(())
    })
    .unwrap();
    let result = st
        .compare_sessions_for_rpc(&a.id, &b.id, &crate::Config::default())
        .unwrap();
    assert_eq!(result.messages.len(), 2002);
    assert_eq!(
        result
            .messages
            .iter()
            .filter(|row| row.kind == "left_only")
            .count(),
        1001
    );
    assert_eq!(
        result
            .messages
            .iter()
            .filter(|row| row.kind == "right_only")
            .count(),
        1001
    );
    assert!(result.messages.iter().all(|row| row.kind != "unchanged"));
    assert_eq!(
        result.messages.last().unwrap().right.as_ref().unwrap().seq,
        1001
    );
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("without quadratic")
            && warning.contains("no messages are omitted")));
}

#[test]
fn repeated_large_bodies_align_exactly_but_rpc_budget_fails_with_a_typed_error() {
    let st = Store::open_in_memory().unwrap();
    let a = st.create_session(None).unwrap();
    let b = st.create_session(None).unwrap();
    let body = "large repeated payload 界\n".repeat(3000);
    for _ in 0..32 {
        st.append_message(&a.id, "assistant", &body).unwrap();
        st.append_message(&b.id, "assistant", &body).unwrap();
    }
    let result = st
        .compare_sessions(&a.id, &b.id, &crate::Config::default())
        .unwrap();
    assert_eq!(result.messages.len(), 32);
    assert!(result.messages.iter().all(|row| row.kind == "unchanged"
        && row.left.as_ref().unwrap().content == body
        && row.right.as_ref().unwrap().content == body));
    let error = st
        .compare_sessions_for_rpc(&a.id, &b.id, &crate::Config::default())
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<SessionComparisonFailure>(),
        Some(SessionComparisonFailure::ReplyTooLarge { .. })
    ));
    assert_eq!(st.list_messages(&a.id).unwrap().len(), 32);
}

#[test]
fn final_rpc_budget_also_covers_metadata_and_missing_sessions_stay_typed() {
    let st = Store::open_in_memory().unwrap();
    let a = st.create_session(Some("A".repeat(2000))).unwrap();
    let b = st.create_session(None).unwrap();
    let error = st
        .compare_sessions_with_budget(&a.id, &b.id, &crate::Config::default(), Some(1024))
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<SessionComparisonFailure>(),
        Some(SessionComparisonFailure::ReplyTooLarge { limit: 1024 })
    ));
    let error = st
        .compare_sessions_for_rpc("not-found", &b.id, &crate::Config::default())
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<SessionComparisonFailure>(),
        Some(SessionComparisonFailure::NotFound)
    ));
}

#[test]
fn comparison_native_unknown_basis_is_durable_and_reported_usd_still_wins() {
    let root =
        std::env::temp_dir().join(format!("fl-compare-native-cost-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("formless.db");
    let st = Store::open(&file).unwrap();
    let parent = st.create_session(None).unwrap();
    st.append_message(&parent.id, "user", "shared").unwrap();
    let child = st.fork_session(&parent.id, None, None).unwrap().unwrap();
    st.append_message(&parent.id, "user", "native request")
        .unwrap();
    let unknown = st.create_run(&parent.id).unwrap();
    st.record_forecast_request(&unknown, "run").unwrap();
    st.record_usage_full(
        &parent.id,
        &unknown,
        "default",
        "model",
        &Usage {
            prompt_tokens: 10,
            completion_tokens: 1,
            cost_unknown: true,
            reported: 3,
            ..Default::default()
        },
        "run",
    )
    .unwrap();
    st.append_message(&parent.id, "assistant", "native reply")
        .unwrap();
    st.set_run_status(&unknown, "completed").unwrap();
    st.append_message(&child.id, "user", "reported request")
        .unwrap();
    let reported = st.create_run(&child.id).unwrap();
    st.record_forecast_request(&reported, "run").unwrap();
    st.record_usage_full(
        &child.id,
        &reported,
        "default",
        "model",
        &Usage {
            prompt_tokens: 10,
            completion_tokens: 1,
            cost_unknown: true,
            cost: Some(0.4),
            reported: 3,
            ..Default::default()
        },
        "run",
    )
    .unwrap();
    st.append_message(&child.id, "assistant", "reported reply")
        .unwrap();
    st.set_run_status(&reported, "completed").unwrap();
    drop(st);
    let mut cfg = crate::Config::default();
    cfg.provider.prices.insert(
        "model".into(),
        crate::config::ModelPrice {
            input: 1_000_000.0,
            output: 1_000_000.0,
            ..Default::default()
        },
    );
    for price in [1_000_000.0, 0.0] {
        cfg.provider.prices.get_mut("model").unwrap().input = price;
        let st = Store::open(&file).unwrap();
        let result = st.compare_sessions(&parent.id, &child.id, &cfg).unwrap();
        assert_eq!(
            result.left.usage.cost, None,
            "no generic price fallback for persisted native unknown"
        );
        assert_eq!(result.left.usage.estimated_requests, 0);
        assert!(!result.left.usage.unpriced.is_empty());
        assert_eq!(result.right.usage.cost, Some(0.4));
        assert_eq!(result.right.usage.estimated_requests, 0);
        drop(st);
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn internal_physical_work_without_run_is_owned_in_full_scope_but_not_guessed_after_cut() {
    let st = Store::open_in_memory().unwrap();
    let parent = st.create_session(None).unwrap();
    st.append_message(&parent.id, "user", "shared").unwrap();
    let child = st.fork_session(&parent.id, None, None).unwrap().unwrap();
    usage(
        &st,
        &parent.id,
        "summary-parent-no-Run",
        "default",
        "model",
        "branch-summary",
        11,
        Some(0.4),
    );
    usage(
        &st,
        &child.id,
        "summary-child-no-Run",
        "default",
        "model",
        "branch-summary",
        13,
        Some(0.5),
    );
    let result = st
        .compare_sessions(&parent.id, &child.id, &crate::Config::default())
        .unwrap();
    assert_eq!(result.right.usage.requests, 1);
    assert_eq!(result.right.usage.recorded_prompt_tokens, 13);
    assert_eq!(result.right.usage.unallocated_requests, 0);
    assert_eq!(result.right.usage.priced_cost_subtotal, 0.5);
    assert!(
        !result.right.usage.usage_complete,
        "physical row cannot prove no missing internal attempts"
    );
    assert_eq!(result.right.usage.cost, None);
    assert_eq!(result.left.usage.requests, 0);
    assert_eq!(result.left.usage.unallocated_requests, 1);
    assert_eq!(result.left.usage.unallocated_prompt_tokens, 11);
    let full = st
        .compare_sessions(&parent.id, &parent.id, &crate::Config::default())
        .unwrap();
    assert_eq!(full.left.usage.requests, 1);
    assert_eq!(full.left.usage.recorded_prompt_tokens, 11);
    assert_eq!(full.left.usage.unallocated_requests, 0);
}
