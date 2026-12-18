//! Small, hardware-independent VirtIO request and DMA ownership contract.
//!
//! The driver uses this state to latch request failures and to decide whether
//! DMA backing may be returned to the physical allocator after teardown.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestFailure {
    Notification,
    Timeout,
    DeviceStatus,
    InvalidCompletionId(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestProgress {
    Pending,
    Completed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VirtioLifecycle {
    failure: Option<RequestFailure>,
}

impl VirtioLifecycle {
    pub const fn new() -> Self {
        Self { failure: None }
    }

    pub const fn is_ready(&self) -> bool {
        self.failure.is_none()
    }

    pub fn record_failure(&mut self, failure: RequestFailure) {
        if self.failure.is_none() {
            self.failure = Some(failure);
        }
    }

    /// Records the result of the transport notification used to publish a request.
    pub fn record_notification(&mut self, notified: bool) -> Result<(), RequestFailure> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if !notified {
            self.record_failure(RequestFailure::Notification);
            return Err(RequestFailure::Notification);
        }
        Ok(())
    }

    /// Observes the same status/completion/deadline conditions used by the driver.
    /// Device failure takes precedence over a visible completion, matching the
    /// driver's fail-closed polling order.
    pub fn observe_request_progress(
        &mut self,
        device_operational: bool,
        completion_ready: bool,
        timed_out: bool,
    ) -> Result<RequestProgress, RequestFailure> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if !device_operational {
            self.record_failure(RequestFailure::DeviceStatus);
            return Err(RequestFailure::DeviceStatus);
        }
        if completion_ready {
            return Ok(RequestProgress::Completed);
        }
        if timed_out {
            self.record_failure(RequestFailure::Timeout);
            return Err(RequestFailure::Timeout);
        }
        Ok(RequestProgress::Pending)
    }

    #[cfg(test)]
    pub const fn failure(&self) -> Option<RequestFailure> {
        self.failure
    }

    /// Records a used-ring completion. Only descriptor zero is valid for the
    /// driver's currently serialized single-request queue contract.
    pub fn record_completion(&mut self, completed_id: u32) -> Result<(), RequestFailure> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        if completed_id != 0 {
            let failure = RequestFailure::InvalidCompletionId(completed_id);
            self.failure = Some(failure);
            return Err(failure);
        }
        Ok(())
    }

    /// DMA may be reclaimed only after the transport has observed reset
    /// completion (device status read back as zero).
    pub const fn may_reclaim_dma(reset_acknowledged: bool) -> bool {
        reset_acknowledged
    }
}

/// Runs the bounded reset handshake shared by the hardware driver and host tests.
/// A write alone is never sufficient: success requires an observed zero status.
pub fn reset_device<W, R>(write_reset: W, mut read_status: R, poll_limit: usize) -> bool
where
    W: FnOnce() -> bool,
    R: FnMut() -> u8,
{
    if !write_reset() {
        return false;
    }
    for _ in 0..poll_limit {
        if read_status() == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}
