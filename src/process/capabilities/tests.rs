use super::*;

use static_assertions::assert_not_impl_any;

assert_not_impl_any!(CapabilityScope: Send, Sync);
assert_not_impl_any!(State: Send, Sync);
assert_not_impl_any!(Lease: Clone);
static_assertions::assert_impl_all!(SenderState: Send, Sync);

#[test]
fn malformed_identifiers_are_rejected() {
    for id in [
        "",
        "1",
        "pe1-s",
        "pe1-s-1-1-1-0-0-0-0",
        "pe1-s-01-1-1-0-0-0-1",
    ] {
        assert_eq!(Id::parse(id).unwrap_err().reason(), "invalid_handle");
    }
}

#[test]
fn close_and_slot_reuse_never_alias() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, receiver) = create_channel().unwrap();
    close(&sender).unwrap();
    assert_eq!(close(&sender).unwrap_err().reason(), "closed");
    let (next, other_receiver) = create_channel().unwrap();
    assert_eq!(
        Id::parse(&sender).unwrap().slot,
        Id::parse(&next).unwrap().slot
    );
    assert_eq!(notify(&sender).unwrap_err().reason(), "stale_handle");
    assert_ne!(sender, next);
    close(&receiver).unwrap();
    close(&next).unwrap();
    close(&other_receiver).unwrap();
}

#[test]
fn malformed_wrong_kind_and_parent_claim_preserve_receiver() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, receiver) = create_channel().unwrap();
    assert_eq!(notify(&receiver).unwrap_err().reason(), "wrong_kind");
    assert_eq!(notify("bad").unwrap_err().reason(), "invalid_handle");
    let error = after_fork(&receiver, ProcessEventOptions::default()).unwrap_err();
    assert_eq!(error.reason(), "parent_process");
    assert!(!error.receiver_consumed());
    close(&receiver).unwrap();
    assert_eq!(notify(&sender).unwrap_err().reason(), "receiver_closed");
}

#[test]
fn foreign_callback_carrier_uses_senders_but_cannot_claim_or_initialize() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, receiver) = create_channel().unwrap();
    std::thread::spawn(move || {
        assert!(notify(&sender).is_ok());
        let duplicate = clone_sender(&sender).unwrap();
        assert!(notify(&duplicate).is_ok());
        close(&duplicate).unwrap();
        assert_eq!(
            after_fork(&receiver, ProcessEventOptions::default())
                .unwrap_err()
                .reason(),
            "wrong_thread"
        );
        assert_eq!(close(&receiver).unwrap_err().reason(), "wrong_thread");
        assert_eq!(create_channel().unwrap_err().reason(), "wrong_thread");
        assert_eq!(
            CapabilityScope::enter().err().unwrap().reason(),
            "scope_active"
        );
    })
    .join()
    .unwrap();
}

#[test]
fn scope_cleanup_rejects_abandoned_and_previous_request_handles() {
    let sender = {
        let _scope = CapabilityScope::enter().unwrap();
        assert_eq!(
            CapabilityScope::enter().err().unwrap().reason(),
            "scope_active"
        );
        create_channel().unwrap().0
    };
    assert_eq!(notify(&sender).unwrap_err().reason(), "wrong_thread");
    let _next_scope = CapabilityScope::enter().unwrap();
    assert_eq!(notify(&sender).unwrap_err().reason(), "stale_handle");
}

#[test]
fn delivery_failure_closes_both_unpublished_endpoints() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, receiver) = create_channel().unwrap();
    let mut guard = DeliveryGuard::new();
    let index = guard.protect_owned(sender.clone());
    assert_eq!(guard.id(index), sender);
    guard.protect_owned(receiver.clone());
    drop(guard);
    assert_eq!(notify(&sender).unwrap_err().reason(), "closed");
    assert_eq!(close(&receiver).unwrap_err().reason(), "closed");
}

#[test]
fn panic_unwind_closes_unpublished_capabilities() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, receiver) = create_channel().unwrap();
    let result = std::panic::catch_unwind(|| {
        let mut guard = DeliveryGuard::new();
        guard.protect(&sender);
        guard.protect(&receiver);
        panic!("fixture delivery failure");
    });
    assert!(result.is_err());
    assert_eq!(close(&sender).unwrap_err().reason(), "closed");
    assert_eq!(close(&receiver).unwrap_err().reason(), "closed");
}

#[test]
fn delivery_commit_keeps_published_endpoints_live() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, _) = create_channel().unwrap();
    let mut guard = DeliveryGuard::new();
    guard.protect(&sender);
    guard.commit();
    assert!(notify(&sender).is_ok());
}

#[test]
fn endpoint_slots_are_bounded_by_peak_live_handles() {
    let _scope = CapabilityScope::enter().unwrap();
    for _ in 0..128 {
        let (sender, receiver) = create_channel().unwrap();
        let duplicate = clone_sender(&sender).unwrap();
        close(&sender).unwrap();
        close(&duplicate).unwrap();
        close(&receiver).unwrap();
    }
    with_senders(|state| {
        assert_eq!(state.senders.slots.len(), 2);
        assert!(state.senders.slots.iter().all(|slot| slot.value.is_none()));
        Ok(())
    })
    .unwrap();
    with_state(|state| {
        assert_eq!(state.endpoints.slots.len(), 1);
        assert!(
            state
                .endpoints
                .slots
                .iter()
                .all(|slot| slot.value.is_none())
        );
        assert!(state.waiters.slots.is_empty());
        Ok(())
    })
    .unwrap();
}

#[test]
fn exhausted_slot_generations_are_retired_instead_of_wrapped() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, _) = create_channel().unwrap();
    let old_slot = Id::parse(&sender).unwrap().slot;
    close(&sender).unwrap();
    with_senders(|state| {
        state.senders.slots[old_slot].id.generation = u64::MAX;
        Ok(())
    })
    .unwrap();
    let (next, _) = create_channel().unwrap();
    assert_ne!(Id::parse(&next).unwrap().slot, old_slot);
}

#[test]
fn relative_deadlines_are_checked_without_wall_clock_conversion() {
    let now = Instant::now();
    assert_eq!(deadline(None, now).unwrap(), None);
    assert_eq!(deadline(Some(0), now).unwrap(), Some(now));
    assert_eq!(
        deadline(Some(1), now).unwrap(),
        now.checked_add(Duration::from_nanos(1))
    );
    assert_eq!(
        deadline(Some(-1), now).unwrap_err().reason(),
        "invalid_timeout"
    );
    let expected = now.checked_add(Duration::from_nanos(i64::MAX as u64));
    assert_eq!(deadline(Some(i64::MAX), now).ok().flatten(), expected);
}

#[test]
fn panic_between_channel_insertions_rolls_back_the_first_endpoint() {
    let _scope = CapabilityScope::enter().unwrap();
    let result = std::panic::catch_unwind(|| {
        create_with_claim(
            || Lease::create().map(Claim::Recoverable),
            || panic!("fixture failure between registrations"),
        )
        .unwrap();
    });
    assert!(result.is_err());
    with_senders(|state| {
        assert!(state.senders.slots.iter().all(|slot| slot.value.is_none()));
        Ok(())
    })
    .unwrap();
    with_state(|state| {
        assert!(
            state
                .endpoints
                .slots
                .iter()
                .all(|slot| slot.value.is_none())
        );
        Ok(())
    })
    .unwrap();
    // Containment may poison the sender mutex, but rollback preserves its invariants.
    assert!(create_recoverable_channel().is_ok());
}

#[test]
fn forged_process_provenance_cannot_alias_an_endpoint() {
    let _scope = CapabilityScope::enter().unwrap();
    let (sender, _) = create_channel().unwrap();
    let mut forged = Id::parse(&sender).unwrap();
    forged.pid = forged.pid.checked_add(1).unwrap();
    assert_eq!(
        notify(&forged.encode()).unwrap_err().reason(),
        "wrong_process"
    );
    forged = Id::parse(&sender).unwrap();
    forged.birth = forged.birth.wrapping_add(1);
    assert_eq!(
        notify(&forged.encode()).unwrap_err().reason(),
        "wrong_process"
    );
    assert!(notify(&sender).is_ok());
}

#[test]
fn representational_deadline_overflow_has_a_typed_error() {
    let now = Instant::now();
    let mut low = 0;
    let mut high = u64::MAX;
    while low < high {
        let middle = low + (high - low).div_ceil(2);
        if now.checked_add(Duration::from_secs(middle)).is_some() {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let last = now.checked_add(Duration::from_secs(low)).unwrap();
    assert_eq!(
        deadline(Some(i64::MAX), last).unwrap_err().reason(),
        "timeout_out_of_range"
    );
}

#[test]
fn carrier_abandonment_and_panic_are_cleaned_by_execution_scope() {
    let escaped;
    {
        let _scope = CapabilityScope::enter().unwrap();
        let (sender, _) = create_recoverable_channel().unwrap();
        escaped = std::thread::spawn(move || {
            let duplicate = clone_sender(&sender).unwrap();
            let result = std::panic::catch_unwind(|| {
                let mut delivery = DeliveryGuard::new();
                delivery.protect(&duplicate);
                panic!("carrier delivery fixture");
            });
            assert!(result.is_err());
            assert_eq!(notify(&duplicate).unwrap_err().reason(), "closed");
            clone_sender(&sender).unwrap()
        })
        .join()
        .unwrap();
    }
    let _scope = CapabilityScope::enter().unwrap();
    assert_eq!(notify(&escaped).unwrap_err().reason(), "stale_handle");
    with_senders(|state| {
        assert!(state.senders.slots.is_empty());
        Ok(())
    })
    .unwrap();
}

#[test]
fn receiver_kind_forgery_cannot_close_another_claim_kind() {
    let _scope = CapabilityScope::enter().unwrap();
    type ChannelFactory = fn() -> Result<(String, String), CapabilityError>;
    let factories: [(ChannelFactory, Kind); 2] = [
        (create_channel, Kind::RecoverableReceiver),
        (create_recoverable_channel, Kind::Receiver),
    ];
    for (factory, wrong_kind) in factories {
        let (_, receiver) = factory().unwrap();
        let mut forged = Id::parse(&receiver).unwrap();
        forged.kind = wrong_kind;
        assert_eq!(close(&forged.encode()).unwrap_err().reason(), "wrong_kind");
        close(&receiver).unwrap();
    }
}
