use super::*;

#[test]
fn corrections_survive_regeneration_until_explicit_reset() {
    let store = Store::open_in_memory().unwrap();
    let session = store
        .create_session(Some("synthetic resume correction".into()))
        .unwrap();
    let generated = ResumeBriefSections {
        goal: "generated goal".into(),
        ..Default::default()
    };
    store
        .save_resume_brief_generation(&session.id, &generated)
        .unwrap();

    let correction = ResumeBriefSections {
        goal: "user-pinned goal".into(),
        ..Default::default()
    };
    store
        .set_resume_brief_correction(&session.id, Some(&correction), true)
        .unwrap();
    let regenerated = ResumeBriefSections {
        goal: "new generated goal".into(),
        ..Default::default()
    };
    store
        .save_resume_brief_generation(&session.id, &regenerated)
        .unwrap();

    let saved = store.resume_brief(&session.id).unwrap().unwrap();
    assert_eq!(saved.correction.as_ref().unwrap().goal, "user-pinned goal");
    assert_eq!(saved.generated.goal, "new generated goal");
    assert!(saved.pinned);

    store
        .set_resume_brief_correction(&session.id, None, false)
        .unwrap();
    let reset = store.resume_brief(&session.id).unwrap().unwrap();
    assert!(reset.correction.is_none());
    assert_eq!(reset.generated.goal, "new generated goal");
}

#[test]
fn successive_checkpoints_keep_the_session_brief_verbatim_and_isolated() {
    let store = Store::open_in_memory().unwrap();
    let first = store
        .create_session(Some("synthetic topic A".into()))
        .unwrap();
    let second = store
        .create_session(Some("synthetic topic B".into()))
        .unwrap();
    let first_brief = ResumeBriefSections {
        goal: "synthetic-a-generated-goal".into(),
        pending_handles: "synthetic-live-handle".into(),
        ..Default::default()
    };
    let first_correction = ResumeBriefSections {
        goal: "synthetic-a-private-goal".into(),
        pending_handles: "synthetic-stale-handle".into(),
        ..Default::default()
    };
    let second_brief = ResumeBriefSections {
        goal: "synthetic-b-private-goal".into(),
        ..Default::default()
    };
    store
        .save_resume_brief_generation(&first.id, &first_brief)
        .unwrap();
    store
        .set_resume_brief_correction(&first.id, Some(&first_correction), true)
        .unwrap();
    store
        .save_resume_brief_generation(&second.id, &second_brief)
        .unwrap();

    let mut expected_sections = first_correction.clone();
    expected_sections.pending_handles = first_brief.pending_handles.clone();
    let expected =
        crate::provenance::frame("session_resume_brief", &[], &expected_sections.render());
    let mut cache = ContextCache::default();
    for (up_to, summary) in [
        (1, "synthetic checkpoint one"),
        (2, "synthetic checkpoint two"),
    ] {
        store.save_checkpoint(&first.id, summary, up_to).unwrap();
        let (context, _, _) = cache
            .build(&store, &first.id, "Synthetic system prompt", 128_000, 0.8)
            .unwrap();
        let system = context[0]["content"].as_str().unwrap();
        let brief_at = system.find(&expected).expect("brief is passed verbatim");
        let summary_at = system.find(summary).expect("checkpoint summary is passed");
        assert!(
            brief_at < summary_at,
            "brief must precede each checkpoint summary"
        );
        assert!(!system.contains("synthetic-b-private-goal"));
        assert!(!system.contains("synthetic-a-generated-goal"));
        assert!(!system.contains("synthetic-stale-handle"));
    }

    store
        .save_checkpoint(&second.id, "synthetic topic B checkpoint", 1)
        .unwrap();
    let (context, _, _) = ContextCache::default()
        .build(&store, &second.id, "Synthetic system prompt", 128_000, 0.8)
        .unwrap();
    let system = context[0]["content"].as_str().unwrap();
    assert!(system.contains("synthetic-b-private-goal"));
    assert!(!system.contains("synthetic-a-private-goal"));
}
