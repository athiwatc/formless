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
fn applying_and_rolling_back_duplicate_user_memory_does_not_change_the_note() {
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
        assert_eq!(
            serde_json::to_value(store.get_memory(&user_memory.id).unwrap().unwrap()).unwrap(),
            serde_json::to_value(&user_memory).unwrap()
        );
        assert_eq!(proposal_memory_id(&store, &proposal.id), None);
    }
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
