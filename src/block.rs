/// Common contract for sector-addressed storage devices.
pub const SECTOR_SIZE: usize = 512;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlockDeviceInfo {
    /// Device capacity measured in 512-byte sectors.
    pub capacity_sectors: u64,
    /// Whether the device advertises the VirtIO read-only feature.
    pub device_read_only: bool,
    /// Whether the device supports explicit cache flush requests.
    pub flush_supported: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockError {
    InvalidBufferLength,
    OutOfRange,
    ReadOnly,
    UnsupportedOperation,
    LockTimeout,
    Timeout,
    DirtyGenerationMismatch,
    DeviceError,
    InvalidCompletionId(u32),
    DeviceStatus(u8),
    NotReady,
}

/// Minimal block-device interface used by the first storage driver and future VFS.
pub trait BlockDevice {
    fn info(&self) -> Result<BlockDeviceInfo, BlockError>;

    /// Reads complete 512-byte sectors into a caller-owned buffer.
    fn read_sectors(&mut self, first_sector: u64, output: &mut [u8])
        -> Result<(), BlockError>;

    /// Writes complete 512-byte sectors from a caller-owned buffer.
    fn write_sectors(&mut self, first_sector: u64, input: &[u8])
        -> Result<(), BlockError>;

    /// Commits completed writes to the device's persistent backend when supported.
    fn flush(&mut self) -> Result<(), BlockError>;
}
