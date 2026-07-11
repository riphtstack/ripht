use std::time::Duration;

use super::{AdmissionCapacity, reserve_admission};
use crate::runtime::RuntimeError;

#[test]
fn unavailable_worker_reduces_capacity_before_released_permits_can_be_reused() {
    let capacity = AdmissionCapacity::new(3);
    let first = capacity.try_acquire().expect("first permit");
    let second = capacity.try_acquire().expect("second permit");
    let third = capacity.try_acquire().expect("third permit");

    capacity.reconcile(1);
    drop(first);
    assert!(matches!(
        capacity.try_acquire(),
        Err(RuntimeError::Admission(crate::AdmissionError::QueueFull))
    ));
    drop(second);
    let replacement = capacity.try_acquire().expect("adjusted capacity");
    drop(third);
    drop(replacement);
}

#[test]
fn request_deadline_overflow_releases_admission_permit() {
    let capacity = AdmissionCapacity::new(1);

    assert!(matches!(
        reserve_admission(&capacity, Duration::MAX),
        Err(RuntimeError::DeadlineOverflow(crate::TimeoutPhase::Request))
    ));
    assert!(capacity.try_acquire().is_ok());
}
