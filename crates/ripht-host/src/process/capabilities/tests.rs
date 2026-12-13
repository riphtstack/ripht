use super::*;

use static_assertions::assert_not_impl_any;

assert_not_impl_any!(CapabilityScope: Send, Sync);
assert_not_impl_any!(State: Send, Sync);
assert_not_impl_any!(Lease: Clone);
static_assertions::assert_impl_all!(CapabilityRuntime: Send, Sync);
static_assertions::assert_impl_all!(SenderState: Send, Sync);

#[test]
fn owner_local_identity_sequence_is_checked() {
    let runtime = CapabilityRuntime::default();

    runtime.inner.next_id.store(u64::MAX, Ordering::Relaxed);

    assert_eq!(runtime.enter().err().unwrap().reason(), "token_exhausted");
    assert!(runtime.inner.senders.lock().unwrap().is_none());
    assert!(runtime.inner.state.load(Ordering::Acquire).is_null());
}

#[test]
fn nested_owner_state_access_is_refused_as_reentrant() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();

    let error = runtime
        .with_state(|_| runtime.with_state(|_| Ok(())))
        .unwrap_err();

    assert_eq!(error.reason(), "reentrant_call");
}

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
    let runtime = CapabilityRuntime::default();
    let scope = runtime.enter().unwrap();
    let (sender, receiver) = scope.create_channel().unwrap();
    scope.close(&sender).unwrap();
    assert_eq!(scope.close(&sender).unwrap_err().reason(), "closed");
    let (next, other_receiver) = scope.create_channel().unwrap();
    assert_eq!(
        Id::parse(&sender).unwrap().slot,
        Id::parse(&next).unwrap().slot
    );
    assert_eq!(
        runtime.notify(&sender).unwrap_err().reason(),
        "stale_handle"
    );
    assert_ne!(sender, next);
    scope.close(&receiver).unwrap();
    scope.close(&next).unwrap();
    scope.close(&other_receiver).unwrap();
}

#[test]
fn malformed_wrong_kind_and_parent_claim_preserve_receiver() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let (sender, receiver) = runtime.create_channel().unwrap();
    assert_eq!(
        runtime.notify(&receiver).unwrap_err().reason(),
        "wrong_kind"
    );
    assert_eq!(
        runtime.notify("bad").unwrap_err().reason(),
        "invalid_handle"
    );
    let error = runtime
        .after_fork(&receiver, ProcessEventOptions::default())
        .unwrap_err();
    assert_eq!(error.reason(), "parent_process");
    assert!(!error.receiver_consumed());
    runtime.close(&receiver).unwrap();
    assert_eq!(
        runtime.notify(&sender).unwrap_err().reason(),
        "receiver_closed"
    );
}

#[test]
fn another_thread_uses_senders_but_cannot_claim_or_initialize() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let (sender, receiver) = runtime.create_channel().unwrap();
    let other_thread = runtime.clone();
    std::thread::spawn(move || {
        assert!(other_thread.notify(&sender).is_ok());
        let duplicate = other_thread.clone_sender(&sender).unwrap();
        assert!(other_thread.notify(&duplicate).is_ok());
        other_thread.close(&duplicate).unwrap();
        assert_eq!(
            other_thread
                .after_fork(&receiver, ProcessEventOptions::default())
                .unwrap_err()
                .reason(),
            "wrong_thread"
        );
        assert_eq!(
            other_thread.close(&receiver).unwrap_err().reason(),
            "wrong_thread"
        );
        assert_eq!(
            other_thread.create_channel().unwrap_err().reason(),
            "wrong_thread"
        );
        assert_eq!(other_thread.enter().err().unwrap().reason(), "scope_active");
    })
    .join()
    .unwrap();
}

#[test]
fn scope_cleanup_rejects_abandoned_and_previous_request_handles() {
    let runtime = CapabilityRuntime::default();
    let sender = {
        let _scope = runtime.enter().unwrap();
        assert_eq!(runtime.enter().err().unwrap().reason(), "scope_active");
        runtime.create_channel().unwrap().0
    };
    assert_eq!(
        runtime.notify(&sender).unwrap_err().reason(),
        "wrong_thread"
    );
    let _next_scope = runtime.enter().unwrap();
    assert_eq!(
        runtime.notify(&sender).unwrap_err().reason(),
        "stale_handle"
    );
}

#[test]
fn delivery_failure_closes_both_unpublished_endpoints() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let (sender, receiver) = runtime.create_channel().unwrap();
    let mut guard = DeliveryGuard::new(&runtime);
    let index = guard.protect_owned(sender.clone());
    assert_eq!(guard.id(index), sender);
    guard.protect_owned(receiver.clone());
    drop(guard);
    assert_eq!(runtime.notify(&sender).unwrap_err().reason(), "closed");
    assert_eq!(runtime.close(&receiver).unwrap_err().reason(), "closed");
}

#[test]
fn panic_unwind_closes_unpublished_capabilities() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let (sender, receiver) = runtime.create_channel().unwrap();
    let guarded = runtime.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut guard = DeliveryGuard::new(&guarded);
        guard.protect(&sender);
        guard.protect(&receiver);
        panic!("fixture delivery failure");
    }));
    assert!(result.is_err());
    assert_eq!(runtime.close(&sender).unwrap_err().reason(), "closed");
    assert_eq!(runtime.close(&receiver).unwrap_err().reason(), "closed");
}

#[test]
fn delivery_commit_keeps_published_endpoints_live() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let (sender, _) = runtime.create_channel().unwrap();
    let mut guard = DeliveryGuard::new(&runtime);
    guard.protect(&sender);
    guard.commit();
    assert!(runtime.notify(&sender).is_ok());
}

#[test]
fn endpoint_slots_are_bounded_by_peak_live_handles() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    for _ in 0..128 {
        let (sender, receiver) = runtime.create_channel().unwrap();
        let duplicate = runtime.clone_sender(&sender).unwrap();
        runtime.close(&sender).unwrap();
        runtime.close(&duplicate).unwrap();
        runtime.close(&receiver).unwrap();
    }
    runtime
        .with_senders(|state| {
            assert_eq!(state.senders.slots.len(), 2);
            assert!(state.senders.slots.iter().all(|slot| slot.value.is_none()));
            Ok(())
        })
        .unwrap();
    runtime
        .with_state(|state| {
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
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let (sender, _) = runtime.create_channel().unwrap();
    let old_slot = Id::parse(&sender).unwrap().slot;
    runtime.close(&sender).unwrap();
    runtime
        .with_senders(|state| {
            state.senders.slots[old_slot].id.generation = u64::MAX;
            Ok(())
        })
        .unwrap();
    let (next, _) = runtime.create_channel().unwrap();
    assert_ne!(Id::parse(&next).unwrap().slot, old_slot);
}

#[test]
fn relative_deadlines_are_checked_without_wall_clock_conversion() {
    let now = Instant::now();
    assert_eq!(CapabilityRuntime::deadline(None, now).unwrap(), None);
    assert_eq!(
        CapabilityRuntime::deadline(Some(0), now).unwrap(),
        Some(now)
    );
    assert_eq!(
        CapabilityRuntime::deadline(Some(1), now).unwrap(),
        now.checked_add(Duration::from_nanos(1))
    );
    assert_eq!(
        CapabilityRuntime::deadline(Some(-1), now)
            .unwrap_err()
            .reason(),
        "invalid_timeout"
    );
    let expected = now.checked_add(Duration::from_nanos(i64::MAX as u64));
    assert_eq!(
        CapabilityRuntime::deadline(Some(i64::MAX), now)
            .ok()
            .flatten(),
        expected
    );
}

#[test]
fn panic_between_channel_insertions_rolls_back_the_first_endpoint() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime
            .create_with_claim(
                || Lease::create().map(Claim::Recoverable),
                || panic!("fixture failure between registrations"),
            )
            .unwrap();
    }));
    assert!(result.is_err());
    runtime
        .with_senders(|state| {
            assert!(state.senders.slots.iter().all(|slot| slot.value.is_none()));
            Ok(())
        })
        .unwrap();
    runtime
        .with_state(|state| {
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
    assert!(runtime.create_recoverable_channel().is_ok());
}

#[test]
fn forged_process_provenance_cannot_alias_an_endpoint() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    let (sender, _) = runtime.create_channel().unwrap();
    let mut forged = Id::parse(&sender).unwrap();
    forged.pid = forged.pid.checked_add(1).unwrap();
    assert_eq!(
        runtime.notify(&forged.encode()).unwrap_err().reason(),
        "wrong_process"
    );
    forged = Id::parse(&sender).unwrap();
    forged.birth = forged.birth.wrapping_add(1);
    assert_eq!(
        runtime.notify(&forged.encode()).unwrap_err().reason(),
        "wrong_process"
    );
    assert!(runtime.notify(&sender).is_ok());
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
        CapabilityRuntime::deadline(Some(i64::MAX), last)
            .unwrap_err()
            .reason(),
        "timeout_out_of_range"
    );
}

#[test]
fn abandonment_and_panic_on_another_thread_are_cleaned_by_execution_scope() {
    let runtime = CapabilityRuntime::default();
    let escaped;
    {
        let _scope = runtime.enter().unwrap();
        let (sender, _) = runtime.create_recoverable_channel().unwrap();
        let other_thread = runtime.clone();
        escaped = std::thread::spawn(move || {
            let duplicate = other_thread.clone_sender(&sender).unwrap();
            let guarded = other_thread.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut delivery = DeliveryGuard::new(&guarded);
                delivery.protect(&duplicate);
                panic!("another-thread delivery fixture");
            }));
            assert!(result.is_err());
            assert_eq!(
                other_thread.notify(&duplicate).unwrap_err().reason(),
                "closed"
            );
            other_thread.clone_sender(&sender).unwrap()
        })
        .join()
        .unwrap();
    }
    let _scope = runtime.enter().unwrap();
    assert_eq!(
        runtime.notify(&escaped).unwrap_err().reason(),
        "stale_handle"
    );
    runtime
        .with_senders(|state| {
            assert!(state.senders.slots.is_empty());
            Ok(())
        })
        .unwrap();
}

#[test]
fn receiver_kind_forgery_cannot_close_another_claim_kind() {
    let runtime = CapabilityRuntime::default();
    let _scope = runtime.enter().unwrap();
    for (recoverable, wrong_kind) in [(false, Kind::RecoverableReceiver), (true, Kind::Receiver)] {
        let (_, receiver) = if recoverable {
            runtime.create_recoverable_channel().unwrap()
        } else {
            runtime.create_channel().unwrap()
        };
        let mut forged = Id::parse(&receiver).unwrap();
        forged.kind = wrong_kind;
        assert_eq!(
            runtime.close(&forged.encode()).unwrap_err().reason(),
            "wrong_kind"
        );
        runtime.close(&receiver).unwrap();
    }
}
