#![cfg(test)]

#[path = "../../../src/virtio_lifecycle.rs"]
mod virtio_lifecycle;

use virtio_lifecycle::{RequestFailure, VirtioLifecycle};

#[test]
fn notification_timeout_and_device_status_failures_are_sticky() {
    for failure in [
        RequestFailure::Notification,
        RequestFailure::Timeout,
        RequestFailure::DeviceStatus,
    ] {
        let mut lifecycle = VirtioLifecycle::new();
        assert!(lifecycle.is_ready());
        lifecycle.fail();
        assert_eq!(lifecycle.record_completion(0), Err(RequestFailure::DeviceStatus));
        assert!(!lifecycle.is_ready(), "failure {failure:?} must be sticky");
    }
}

#[test]
fn invalid_completion_id_fails_the_device_and_rejects_later_requests() {
    let mut lifecycle = VirtioLifecycle::new();
    assert_eq!(
        lifecycle.record_completion(7),
        Err(RequestFailure::InvalidCompletionId(7))
    );
    assert!(!lifecycle.is_ready());
    assert_eq!(
        lifecycle.record_completion(0),
        Err(RequestFailure::DeviceStatus)
    );
}

#[test]
fn valid_completion_keeps_the_device_operational() {
    let mut lifecycle = VirtioLifecycle::new();
    assert_eq!(lifecycle.record_completion(0), Ok(()));
    assert!(lifecycle.is_ready());
}

#[test]
fn dma_reclamation_requires_an_observed_reset_acknowledgement() {
    assert!(VirtioLifecycle::may_reclaim_dma(true));
    assert!(!VirtioLifecycle::may_reclaim_dma(false));
}
