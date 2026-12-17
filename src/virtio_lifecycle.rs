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
