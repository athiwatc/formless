use super::*;

fn measured_memory_proposal(store: &Store, text: &str) -> PromptProposalInfo {
    let proposal = store
        .create_proposal("memory", text, "proposal", 10)
        .unwrap();
    store
        .update_proposal_eval(&proposal.id, 0.0, 1.0, 1)
        .unwrap()
        .unwrap()
}

fn proposal_memory_id(store: &Store, proposal_id: &str) -> Option<String> {
    store
        .conn
        .query_row(
            "SELECT id FROM memories WHERE proposal_id=?1",
            [proposal_id],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

fn insert_v18_migrated_memory(store: &Store, proposal: &PromptProposalInfo) -> (String, String) {
    let (text, legacy_key): (String, String) = store
        .conn
        .query_row(
            "SELECT trim(?1), lower(trim(?1))",
            [&proposal.content],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    store
        .conn
        .execute(
            "UPDATE prompt_proposals SET status='applied', applied_at='migration' WHERE id=?1",
            [&proposal.id],
        )
        .unwrap();
    let (memory, created) = store
        .add_memory(&proposal.content, "global", "optimiser", None)
        .unwrap();
    assert!(created);
    store
        .conn
        .execute(
            "UPDATE memories SET text=?1, dedup_key=?2, proposal_id=?3 WHERE id=?4",
            params![text, legacy_key, proposal.id, memory.id],
        )
        .unwrap();
    (memory.id, legacy_key)
}

#[test]
fn rolling_back_deduplicated_proposals_in_either_order_preserves_memory_until_last_rollback() {
    for rollback_creator_first in [true, false] {
        let store = Store::open_in_memory().unwrap();
        let first = measured_memory_proposal(&store, " Remember   the project uses Rust ");
        let second = measured_memory_proposal(&store, "remember the project uses rust");

        store
            .set_proposal_status(&first.id, "applied")
            .unwrap()
            .unwrap();
        store
            .set_proposal_status(&second.id, "applied")
            .unwrap()
            .unwrap();
        assert_eq!(store.list_memories().unwrap().len(), 1);
        assert!(proposal_memory_id(&store, &first.id).is_some());
        assert!(proposal_memory_id(&store, &second.id).is_none());

        let (rolled_back, remaining) = if rollback_creator_first {
            (&first, &second)
        } else {
            (&second, &first)
        };
        store
            .set_proposal_status(&rolled_back.id, "rolled_back")
            .unwrap()
            .unwrap();
        assert_eq!(store.list_memories().unwrap().len(), 1);
        assert_eq!(
            store.get_proposal(&remaining.id).unwrap().unwrap().status,
            "applied"
        );

        store
            .set_proposal_status(&remaining.id, "rolled_back")
            .unwrap()
            .unwrap();
        assert!(store.list_memories().unwrap().is_empty());
    }
}

#[test]
fn proposal_application_preserves_duplicate_user_memory_state() {
    for enabled in [true, false] {
        let store = Store::open_in_memory().unwrap();
        let user_memory = store
            .add_memory("Remember the project uses Rust", "global", "user", None)
            .unwrap()
            .0;
        let user_memory = if enabled {
            user_memory
        } else {
            store
                .update_memory(&user_memory.id, None, None, Some(false))
                .unwrap()
                .unwrap()
        };
        let proposal = measured_memory_proposal(&store, "remember  the project uses rust");

        if enabled {
            store
                .set_proposal_status(&proposal.id, "applied")
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(store.get_memory(&user_memory.id).unwrap().unwrap()).unwrap(),
                serde_json::to_value(&user_memory).unwrap()
            );
            assert_eq!(proposal_memory_id(&store, &proposal.id), None);

            store
                .set_proposal_status(&proposal.id, "rolled_back")
                .unwrap()
                .unwrap();
        } else {
            let error = store
                .set_proposal_status(&proposal.id, "applied")
                .unwrap_err()
                .to_string();
            assert!(error.contains("disabled note"), "{error}");
            assert_eq!(
                store.get_proposal(&proposal.id).unwrap().unwrap().status,
                "measured"
            );
        }
        assert_eq!(
            serde_json::to_value(store.get_memory(&user_memory.id).unwrap().unwrap()).unwrap(),
            serde_json::to_value(&user_memory).unwrap()
        );
        assert_eq!(proposal_memory_id(&store, &proposal.id), None);
    }
}

#[test]
fn rolling_back_an_edited_proposal_memory_preserves_it_while_its_creator_is_applied() {
    let store = Store::open_in_memory().unwrap();
    let creator = measured_memory_proposal(&store, "alpha");
    store
        .set_proposal_status(&creator.id, "applied")
        .unwrap()
        .unwrap();
    let memory_id = proposal_memory_id(&store, &creator.id).unwrap();
    store
        .update_memory(&memory_id, Some("beta"), None, None)
        .unwrap()
        .unwrap();
    assert_eq!(proposal_memory_id(&store, &creator.id), None);
    let duplicate = measured_memory_proposal(&store, "beta");
    store
        .set_proposal_status(&duplicate.id, "applied")
        .unwrap()
        .unwrap();

    store
        .set_proposal_status(&duplicate.id, "rolled_back")
        .unwrap()
        .unwrap();

    assert_eq!(
        store.get_proposal(&creator.id).unwrap().unwrap().status,
        "applied"
    );
    let edited = store.get_memory(&memory_id).unwrap().unwrap();
    assert_eq!(edited.text, "beta");
    assert!(edited.enabled);
    assert_eq!(proposal_memory_id(&store, &creator.id), None);
}

#[test]
fn toggling_proposal_memory_detaches_it_from_rollback() {
    let store = Store::open_in_memory().unwrap();
    let proposal = measured_memory_proposal(&store, "Remember the project uses Rust");
    store
        .set_proposal_status(&proposal.id, "applied")
        .unwrap()
        .unwrap();
    let memory_id = proposal_memory_id(&store, &proposal.id).unwrap();

    store
        .update_memory(&memory_id, None, None, Some(false))
        .unwrap()
        .unwrap();
    assert_eq!(proposal_memory_id(&store, &proposal.id), None);
    store
        .set_proposal_status(&proposal.id, "rolled_back")
        .unwrap()
        .unwrap();

    let memory = store.get_memory(&memory_id).unwrap().unwrap();
    assert!(!memory.enabled);
    assert_eq!(memory.text, "Remember the project uses Rust");
}

#[test]
fn no_op_enabled_update_preserves_proposal_ownership_for_rollback_cleanup() {
    let store = Store::open_in_memory().unwrap();
    let proposal = measured_memory_proposal(&store, "Remember the project uses Rust");
    store
        .set_proposal_status(&proposal.id, "applied")
        .unwrap()
        .unwrap();
    let memory_id = proposal_memory_id(&store, &proposal.id).unwrap();

    store
        .update_memory(&memory_id, None, None, Some(true))
        .unwrap()
        .unwrap();
    assert_eq!(
        proposal_memory_id(&store, &proposal.id),
        Some(memory_id.clone())
    );
    store
        .set_proposal_status(&proposal.id, "rolled_back")
        .unwrap()
        .unwrap();

    assert!(store.get_memory(&memory_id).unwrap().is_none());
}

#[test]
fn rolling_back_v18_migrated_memory_ignores_its_legacy_dedup_key() {
    let store = Store::open_in_memory().unwrap();
    let proposal = measured_memory_proposal(&store, "  Élan   uses  Rust  ");
    let (memory_id, legacy_key) = insert_v18_migrated_memory(&store, &proposal);
    assert_ne!(legacy_key, crate::memory::dedup_key(&proposal.content));

    store
        .set_proposal_status(&proposal.id, "rolled_back")
        .unwrap()
        .unwrap();

    assert!(store.get_memory(&memory_id).unwrap().is_none());
}

#[test]
fn applying_normalized_duplicate_of_v18_migrated_memory_does_not_insert_another_note() {
    let store = Store::open_in_memory().unwrap();
    let migrated = measured_memory_proposal(&store, "  Élan   uses  Rust  ");
    let (_, legacy_key) = insert_v18_migrated_memory(&store, &migrated);
    let duplicate = measured_memory_proposal(&store, "élan uses rust");
    assert_ne!(legacy_key, crate::memory::dedup_key(&duplicate.content));

    store
        .set_proposal_status(&duplicate.id, "applied")
        .unwrap()
        .unwrap();

    assert_eq!(store.list_memories().unwrap().len(), 1);
    assert_eq!(proposal_memory_id(&store, &duplicate.id), None);
}

#[test]
fn memory_link_failure_rolls_back_proposal_application() {
    let store = Store::open_in_memory().unwrap();
    let proposal = measured_memory_proposal(&store, "Remember the project uses Rust");
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER reject_proposal_memory_link BEFORE UPDATE OF proposal_id ON memories
             WHEN NEW.proposal_id IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'controlled proposal memory link failure'); END;",
        )
        .unwrap();

    assert!(store.set_proposal_status(&proposal.id, "applied").is_err());
    assert_eq!(
        store.get_proposal(&proposal.id).unwrap().unwrap().status,
        "measured"
    );
    assert!(store.list_memories().unwrap().is_empty());
}

#[test]
fn memory_delete_failure_rolls_back_proposal_rollback() {
    let store = Store::open_in_memory().unwrap();
    let proposal = measured_memory_proposal(&store, "Remember the project uses Rust");
    store
        .set_proposal_status(&proposal.id, "applied")
        .unwrap()
        .unwrap();
    let memory_id = proposal_memory_id(&store, &proposal.id).unwrap();
    store
        .conn
        .execute_batch(
            "CREATE TRIGGER reject_proposal_memory_delete BEFORE DELETE ON memories
             WHEN OLD.proposal_id IS NOT NULL
             BEGIN SELECT RAISE(ABORT, 'controlled proposal memory delete failure'); END;",
        )
        .unwrap();

    assert!(store
        .set_proposal_status(&proposal.id, "rolled_back")
        .is_err());
    assert_eq!(
        store.get_proposal(&proposal.id).unwrap().unwrap().status,
        "applied"
    );
    assert_eq!(
        proposal_memory_id(&store, &proposal.id).as_deref(),
        Some(memory_id.as_str())
    );
}
