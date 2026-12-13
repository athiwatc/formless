use super::*;
use crate::approvals::{
    fixture_inventory, Action as Decision, Dispatch, Ledger, Outcome, Prompt, Status,
};
use serde_json::json;
fn setup(allow: bool) -> (Engine, Arc<Ledger>, Dispatch) {
    let l = Arc::new(Ledger::default());
    let a = Decision {
        client: uuid::Uuid::new_v4(),
        connection: 2,
        epoch: 3,
        operation: uuid::Uuid::new_v4(),
        prompt: Prompt::from_list(&fixture_inventory()).unwrap().unwrap(),
        allow,
    };
    let mut e = Engine {
        instance: a.client,
        connection: 2,
        epoch: 3,
        ready: true,
        active: Some("another-selected-session".into()),
        ..Default::default()
    };
    let d = l.reserve(a).unwrap();
    e.command(Command::DecideApproval(d.clone()));
    (e, l, d)
}
fn inspect(e: &mut Engine, value: Value) {
    let r = e.outgoing.pop_front().unwrap();
    assert!(matches!(r.request, Request::PendingApprovals));
    e.receive(ServerMessage::ok(r.id, value)).unwrap();
}
#[test]
fn exact_profile_approval_revalidates_once_and_never_writes_persistent_authority() {
    for allow in [false, true] {
        let (mut e, l, d) = setup(allow);
        e.command(Command::DecideApproval(d.clone()));
        assert_eq!(e.outgoing.len(), 1);
        inspect(&mut e, fixture_inventory());
        e.before_approval_writes().unwrap();
        let revision = e.approval_revision;
        e.before_approval_writes().unwrap();
        assert_eq!(e.approval_revision, revision);
        let r = e.outgoing.pop_front().unwrap();
        assert!(
            matches!(r.request,Request::ApprovalDecision{approval_id,approved,scope:formless_protocol::ApprovalScope::Once,paths,remember_denial:false}if approval_id==d.action().prompt.id()&&approved==allow&&paths.is_empty())
        );
        e.command(Command::DecideApproval(d.clone()));
        assert!(e.outgoing.is_empty());
        e.receive(ServerMessage::ok(
            r.id,
            json!({"resolved":true,"audit_recorded":true}),
        ))
        .unwrap();
        assert!(matches!(
            l.status(),
            Status::Finished {
                outcome: Outcome::Accepted {
                    audit_recorded: true
                },
                ..
            }
        ));
        e.command(Command::DecideApproval(d));
        assert!(e.outgoing.is_empty());
    }
}
#[test]
fn missing_changed_or_duplicate_authority_never_reaches_a_decision_write() {
    for mode in 0..6 {
        let (mut e, l, _d) = setup(true);
        let mut v = fixture_inventory();
        match mode {
            0 => v = json!([]),
            1 => v[0]["session_id"] = json!("foreign"),
            2 => v[0]["capabilities"] = json!(["net:*"]),
            3 => v[0]["context"]["call"]["arguments"] = json!({"changed":true}),
            4 => v[0]["context"]["call"]["truncated"] = json!(true),
            _ => {
                let other = v[0].clone();
                v.as_array_mut().unwrap().push(other);
            }
        }
        inspect(&mut e, v);
        assert!(e.outgoing.is_empty(), "{mode}");
        assert!(matches!(
            l.status(),
            Status::Finished {
                outcome: Outcome::Rejected(_),
                ..
            }
        ));
    }
}
#[test]
fn every_changed_connection_or_review_owner_retires_before_write() {
    for before_read in [false, true] {
        for mode in 0..4 {
            let (mut e, l, _d) = setup(true);
            if !before_read {
                inspect(&mut e, fixture_inventory());
            }
            match mode {
                0 => e.instance = uuid::Uuid::new_v4(),
                1 => e.connection += 1,
                2 => e.epoch += 1,
                _ => e.ready = false,
            }
            e.before_approval_writes().unwrap();
            assert!(e.outgoing.is_empty());
            assert!(matches!(
                l.status(),
                Status::Finished {
                    outcome: Outcome::Rejected(_),
                    ..
                }
            ));
        }
    }
}
#[test]
fn observed_approval_resolution_and_inventory_replacement_retire_unsent_but_preserve_sent_receipts()
{
    for sent in [false, true] {
        for event in [
            Event::ApprovalClosed {
                approval_id: "approval-fixture".into(),
            },
            Event::ApprovalAnswered {
                approval_id: "approval-fixture".into(),
                approved: false,
                by: Some("other client".into()),
            },
            serde_json::from_value::<Event>(fixture_inventory()[0].clone()).unwrap(),
        ] {
            let (mut e, l, _d) = setup(true);
            inspect(&mut e, fixture_inventory());
            let id = e.outgoing.front().unwrap().id;
            if sent {
                e.before_approval_writes().unwrap();
                e.outgoing.clear();
            }
            e.receive(ServerMessage::Event(event)).unwrap();
            if sent {
                assert!(matches!(l.status(), Status::Sent(_)));
                e.receive(ServerMessage::ok(
                    id,
                    json!({"resolved":false,"audit_recorded":null}),
                ))
                .unwrap();
                assert!(matches!(
                    l.status(),
                    Status::Finished {
                        outcome: Outcome::Rejected(_),
                        ..
                    }
                ));
            } else {
                assert!(e.outgoing.is_empty());
                assert!(matches!(
                    l.status(),
                    Status::Finished {
                        outcome: Outcome::Rejected(_),
                        ..
                    }
                ));
            }
        }
    }
}
#[test]
fn read_slots_retire_with_a_result_at_both_possible_write_and_receipt_boundaries() {
    let (mut e, _l, _d) = setup(true);
    let old = uuid::Uuid::new_v4();
    e.command(Command::ReadApprovals {
        connection: 2,
        operation: old,
    });
    let old_id = e.outgoing.back().unwrap().id;
    inspect(&mut e, fixture_inventory());
    e.before_approval_writes().unwrap();
    assert!(e.updates.iter().any(
        |u| matches!(u,Update::ApprovalInventory{operation,result:Err(_),..}if *operation==old)
    ));
    let setter = e.outgoing.pop_front().unwrap();
    assert!(matches!(setter.request, Request::ApprovalDecision { .. }));
    let middle = uuid::Uuid::new_v4();
    e.command(Command::ReadApprovals {
        connection: 2,
        operation: middle,
    });
    let middle_id = e.outgoing.back().unwrap().id;
    e.receive(ServerMessage::ok(
        setter.id,
        json!({"resolved":true,"audit_recorded":true}),
    ))
    .unwrap();
    assert!(e.updates.iter().any(
        |u| matches!(u,Update::ApprovalInventory{operation,result:Err(_),..}if *operation==middle)
    ));
    e.receive(ServerMessage::ok(old_id, fixture_inventory()))
        .unwrap();
    e.receive(ServerMessage::ok(middle_id, fixture_inventory()))
        .unwrap();
    let fresh = uuid::Uuid::new_v4();
    e.command(Command::ReadApprovals {
        connection: 2,
        operation: fresh,
    });
    let r = e.outgoing.pop_front().unwrap();
    e.receive(ServerMessage::ok(r.id, json!([]))).unwrap();
    assert!(e.updates.iter().any(|u|matches!(u,Update::ApprovalInventory{operation,revision,result:Ok(inventory),..}if *operation==fresh&&*revision==e.approval_revision&&inventory.is_empty())));
}
#[test]
fn lost_possible_write_owner_is_unknown_and_blocks_explicit_retry() {
    let (mut e, l, d) = setup(true);
    inspect(&mut e, fixture_inventory());
    e.before_approval_writes().unwrap();
    e.pending.clear();
    e.outgoing.clear();
    drop(d);
    assert!(matches!(
        l.status(),
        Status::Finished {
            outcome: Outcome::Unknown,
            ..
        }
    ));
    let mut a = Decision {
        client: e.instance,
        connection: 2,
        epoch: 3,
        operation: uuid::Uuid::new_v4(),
        prompt: Prompt::from_list(&fixture_inventory()).unwrap().unwrap(),
        allow: false,
    };
    a.connection += 1;
    assert!(l.reserve(a).is_err());
}
#[test]
fn readonly_inventory_is_bounded_and_cannot_fabricate_empty_success_while_unready() {
    let mut e = Engine {
        instance: uuid::Uuid::new_v4(),
        ready: true,
        connection: 2,
        ..Default::default()
    };
    for _ in 0..3 {
        e.command(Command::ReadApprovals {
            connection: 2,
            operation: uuid::Uuid::new_v4(),
        });
    }
    assert_eq!(e.outgoing.len(), 2);
    assert!(e
        .updates
        .iter()
        .any(|u| matches!(u, Update::ApprovalInventory { result: Err(_), .. })));
    e.ready = false;
    e.command(Command::ReadApprovals {
        connection: 2,
        operation: uuid::Uuid::new_v4(),
    });
    assert_eq!(e.outgoing.len(), 2);
}

#[test]
fn client_queue_failure_foreign_ownership_and_synchronous_context_cancel_are_distinct() {
    let (commands, mut received) = queue::channel(1);
    let (_, updates) = mpsc::sync_channel(1);
    let (stop, _) = watch::channel(false);
    let c = Client {
        reference_ledger: Arc::new(crate::reference_detach::Ledger::default()),
        step_ledger: Arc::new(crate::step_decision::Ledger::default()),
        mode_ledger: Arc::new(crate::step_mode::Ledger::default()),
        approval_ledger: Arc::new(Ledger::default()),
        commands,
        updates,
        stop,
        ready: Arc::new(AtomicBool::new(true)),
        epoch: Arc::new(AtomicU64::new(0)),
        connection: Arc::new(AtomicU64::new(0)),
        forks: Arc::new(session_fork::Ledger::default()),
        stream_epoch: Arc::new(AtomicU64::new(0)),
        instance: uuid::Uuid::new_v4(),
        future_attempts: false,
        #[cfg(feature = "test-support")]
        recorded: None,
    };
    let action = || Decision {
        client: c.instance(),
        connection: c.connection(),
        epoch: c.epoch(),
        operation: uuid::Uuid::new_v4(),
        prompt: Prompt::from_list(&fixture_inventory()).unwrap().unwrap(),
        allow: true,
    };
    c.send(Command::Refresh).unwrap();
    assert!(c.decide_approval(action()).is_err());
    assert!(matches!(
        c.approval_status(),
        Status::Finished {
            outcome: Outcome::Rejected(_),
            ..
        }
    ));
    received.try_recv().unwrap();
    let foreign = Arc::new(Ledger::default());
    let d = foreign.reserve(action()).unwrap();
    assert!(c.send(Command::DecideApproval(d)).is_err());
    assert!(received.try_recv().is_err());
    let d = c.approval_ledger.reserve(action()).unwrap();
    c.invalidate_context();
    assert!(!d.before_write());
    assert!(matches!(
        c.approval_status(),
        Status::Finished {
            outcome: Outcome::Rejected(_),
            ..
        }
    ));
    let sent = c.approval_ledger.reserve(action()).unwrap();
    assert!(sent.before_write());
    c.invalidate_context();
    assert!(sent.sent());
    drop(sent);
    assert!(matches!(
        c.approval_status(),
        Status::Finished {
            outcome: Outcome::Unknown,
            ..
        }
    ));
    assert!(c.decide_approval(action()).is_err());
}

#[test]
fn multiple_approval_recheck_finds_the_exact_reviewed_id_after_unrelated_turnover() {
    for allow in [false, true] {
        for turnover in 0..3 {
            let value = crate::approvals::fixture_multiple();
            let inventory = crate::approvals::Inventory::from_list(&value).unwrap();
            let prompt = inventory.prompts()[1].clone();
            let ledger = Arc::new(Ledger::default());
            let client = uuid::Uuid::new_v4();
            let dispatch = ledger
                .reserve(Decision {
                    client,
                    connection: 2,
                    epoch: 3,
                    operation: uuid::Uuid::new_v4(),
                    prompt: prompt.clone(),
                    allow,
                })
                .unwrap();
            let mut e = Engine {
                instance: client,
                connection: 2,
                epoch: 3,
                ready: true,
                ..Default::default()
            };
            e.command(Command::DecideApproval(dispatch.clone()));
            let fresh = match turnover {
                0 => {
                    let mut v = value.clone();
                    v.as_array_mut().unwrap().reverse();
                    v[1]["detail"] = json!("unrelated request changed");
                    v
                }
                1 => json!([value[1].clone()]),
                _ => {
                    let mut v = value.clone();
                    let mut other = value[0].clone();
                    other["approval_id"] = json!("third-unrelated-approval");
                    other["session_id"] = json!("third-session");
                    v.as_array_mut().unwrap().push(other);
                    v
                }
            };
            inspect(&mut e, fresh);
            e.before_approval_writes().unwrap();
            let request = e.outgoing.pop_front().unwrap();
            assert!(
                matches!(request.request,Request::ApprovalDecision{approval_id,approved,scope:formless_protocol::ApprovalScope::Once,paths,remember_denial:false}if approval_id==prompt.id()&&approved==allow&&paths.is_empty())
            );
            assert!(e.outgoing.is_empty());
        }
    }
}

#[test]
fn multiple_approval_recheck_rejects_changed_missing_duplicate_and_unsupported_targets() {
    for mode in 0..5 {
        let (mut e, ledger, _) = setup(true);
        let mut value = crate::approvals::fixture_multiple();
        match mode {
            0 => {
                value.as_array_mut().unwrap().remove(0);
            }
            1 => value[0]["context"]["call"]["arguments"] = json!({"changed":true}),
            2 => value[1]["approval_id"] = value[0]["approval_id"].clone(),
            3 => value[1]["context"]["call"]["truncated"] = json!(true),
            _ => value[1]["new_authority"] = json!(true),
        }
        inspect(&mut e, value);
        assert!(e.outgoing.is_empty());
        assert!(matches!(
            ledger.status(),
            Status::Finished {
                outcome: Outcome::Rejected(_),
                ..
            }
        ));
    }
}
#[test]
fn an_unrelated_complete_pending_request_does_not_turn_one_decision_into_a_batch() {
    let (mut e, ledger, _) = setup(true);
    inspect(&mut e, crate::approvals::fixture_multiple());
    e.before_approval_writes().unwrap();
    let request = e.outgoing.pop_front().unwrap();
    assert!(
        matches!(request.request,Request::ApprovalDecision{approval_id,..}if approval_id=="approval-fixture")
    );
    e.receive(ServerMessage::ok(
        request.id,
        json!({"resolved":true,"audit_recorded":true}),
    ))
    .unwrap();
    assert!(matches!(
        ledger.status(),
        Status::Finished {
            outcome: Outcome::Accepted { .. },
            ..
        }
    ));
    assert!(
        !e.outgoing
            .iter()
            .any(|r| matches!(r.request, Request::ApprovalDecision { .. })),
        "a receipt must not decide the next request"
    );
}

#[test]
fn selected_receipt_survives_engine_retirement_only_after_its_own_ack() {
    for confirmed in [false, true] {
        let (mut engine, ledger, dispatch) = setup(true);
        let selected = dispatch.action().clone();
        drop(dispatch);
        let mut inventory = crate::approvals::fixture_multiple();
        inventory.as_array_mut().unwrap().reverse();
        inspect(&mut engine, inventory);
        engine.before_approval_writes().unwrap();
        let request = engine.outgoing.pop_front().unwrap();
        assert!(
            matches!(&request.request, Request::ApprovalDecision { approval_id, .. }
            if approval_id == selected.prompt.id())
        );
        assert!(engine.outgoing.is_empty());
        engine
            .receive(ServerMessage::Event(Event::ApprovalAnswered {
                approval_id: selected.prompt.id().into(),
                approved: true,
                by: None,
            }))
            .unwrap();
        assert_eq!(ledger.status(), Status::Sent(selected.clone()));
        if confirmed {
            engine
                .receive(ServerMessage::ok(
                    request.id,
                    json!({"resolved":true,"audit_recorded":true}),
                ))
                .unwrap();
        }
        // No UI drain before disconnect. The Client ledger, not the
        // connection's Engine or a fresh inventory, owns the receipt.
        drop(engine);
        let expected = Status::Finished {
            action: selected.clone(),
            outcome: if confirmed {
                Outcome::Accepted {
                    audit_recorded: true,
                }
            } else {
                Outcome::Unknown
            },
        };
        assert_eq!(ledger.status(), expected);
        let mut next = Engine {
            instance: selected.client,
            connection: selected.connection + 1,
            epoch: selected.epoch + 1,
            ready: true,
            ..Default::default()
        };
        next.command(Command::ReadApprovals {
            connection: next.connection,
            operation: uuid::Uuid::new_v4(),
        });
        inspect(&mut next, json!([]));
        assert_eq!(ledger.status(), expected);
        assert!(ledger
            .reserve(Decision {
                connection: next.connection,
                epoch: next.epoch,
                operation: uuid::Uuid::new_v4(),
                ..selected
            })
            .is_err());
        assert_eq!(ledger.status(), expected);
        assert!(next.outgoing.is_empty());
    }
}
