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
pub struct VirtioLifecycle {
    failed: bool,
}

impl VirtioLifecycle {
    pub const fn new() -> Self {
        Self { failed: false }
    }

    pub const fn is_ready(&self) -> bool {
        !self.failed
    }

    pub fn fail(&mut self) {
        self.failed = true;
    }

    pub fn record_failure(&mut self, _failure: RequestFailure) {
        self.failed = true;
    }

    /// Records a used-ring completion. Only descriptor zero is valid for the
    /// driver's currently serialized single-request queue contract.
    pub fn record_completion(&mut self, completed_id: u32) -> Result<(), RequestFailure> {
        if self.failed {
            return Err(RequestFailure::DeviceStatus);
        }
        if completed_id != 0 {
            self.failed = true;
            return Err(RequestFailure::InvalidCompletionId(completed_id));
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
