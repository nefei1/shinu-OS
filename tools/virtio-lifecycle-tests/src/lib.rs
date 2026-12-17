#![cfg(test)]

#[path = "../../../src/virtio_lifecycle.rs"]
mod virtio_lifecycle;

use virtio_lifecycle::{RequestFailure, RequestProgress, VirtioLifecycle, reset_device};

#[test]
fn notification_timeout_and_device_status_failures_are_sticky() {
    for failure in [
        RequestFailure::Notification,
        RequestFailure::Timeout,
        RequestFailure::DeviceStatus,
    ] {
        let mut lifecycle = VirtioLifecycle::new();
        assert!(lifecycle.is_ready());
        lifecycle.record_failure(failure);
        assert_eq!(lifecycle.failure(), Some(failure));
        assert_eq!(lifecycle.record_completion(0), Err(failure));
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
        Err(RequestFailure::InvalidCompletionId(7))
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

#[test]
fn reset_requires_status_zero_readback() {
    let mut reads = 0usize;
    assert!(reset_device(
        || true,
        || {
            reads += 1;
            if reads == 3 { 0 } else { 4 }
        },
        5,
    ));
    assert_eq!(reads, 3);
}

#[test]
fn reset_timeout_and_failed_status_write_are_not_success() {
    let mut reads = 0usize;
    assert!(!reset_device(
        || true,
        || {
            reads += 1;
            4
        },
        3,
    ));
    assert_eq!(reads, 3);

    let mut read_after_failed_write = false;
    assert!(!reset_device(
        || false,
        || {
            read_after_failed_write = true;
            0
        },
        3,
    ));
    assert!(!read_after_failed_write);
}

#[test]
fn first_failure_cause_is_preserved() {
    let mut lifecycle = VirtioLifecycle::new();
    lifecycle.record_failure(RequestFailure::Timeout);
    lifecycle.record_failure(RequestFailure::DeviceStatus);
    assert_eq!(lifecycle.failure(), Some(RequestFailure::Timeout));
    assert_eq!(lifecycle.record_completion(0), Err(RequestFailure::Timeout));
}

#[test]
fn notification_failure_uses_the_driver_lifecycle_seam() {
    let mut healthy = VirtioLifecycle::new();
    assert_eq!(healthy.record_notification(true), Ok(()));
    assert!(healthy.is_ready());

    let mut lifecycle = VirtioLifecycle::new();
    assert_eq!(
        lifecycle.record_notification(false),
        Err(RequestFailure::Notification)
    );
    assert!(!lifecycle.is_ready());
    assert_eq!(
        lifecycle.record_notification(true),
        Err(RequestFailure::Notification)
    );
}

#[test]
fn device_status_change_while_request_is_pending_fails_closed() {
    let mut lifecycle = VirtioLifecycle::new();
    assert_eq!(
        lifecycle.observe_request_progress(true, false, false),
        Ok(RequestProgress::Pending)
    );
    assert_eq!(
        lifecycle.observe_request_progress(false, false, false),
        Err(RequestFailure::DeviceStatus)
    );
    assert_eq!(
        lifecycle.observe_request_progress(true, true, false),
        Err(RequestFailure::DeviceStatus)
    );
}

#[test]
fn completion_and_timeout_are_classified_by_the_driver_lifecycle_seam() {
    let mut completed = VirtioLifecycle::new();
    assert_eq!(
        completed.observe_request_progress(true, true, true),
        Ok(RequestProgress::Completed)
    );
    assert!(completed.is_ready());

    let mut timed_out = VirtioLifecycle::new();
    assert_eq!(
        timed_out.observe_request_progress(true, false, true),
        Err(RequestFailure::Timeout)
    );
    assert!(!timed_out.is_ready());

    let mut failed_device = VirtioLifecycle::new();
    assert_eq!(
        failed_device.observe_request_progress(false, true, false),
        Err(RequestFailure::DeviceStatus)
    );
}
