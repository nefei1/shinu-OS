//! Shared, bounded process-owned open-handle query ABI.
//!
//! The kernel reports exact-object handles and current-working-directory users.
//! This is diagnostic information, not an authorization boundary.

/// Maximum file/directory handles returned for one exact object query.
pub const MAX_DIRECT_RECORDS: usize = 128;
/// One current-working-directory record can be returned per live task.
pub const MAX_CWD_RECORDS: usize = 32;
pub const MAX_RECORDS: usize = MAX_DIRECT_RECORDS + MAX_CWD_RECORDS;
pub const KIND_FILE: u8 = 1;
pub const KIND_DIRECTORY: u8 = 2;
pub const KIND_CWD: u8 = 3;
pub const ACCESS_READ: u8 = 1 << 0;
pub const ACCESS_WRITE: u8 = 1 << 1;
pub const ACCESS_APPEND: u8 = 1 << 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenHandleRecord {
    pub process_id: u64,
    pub kind: u8,
    pub access: u8,
    pub reserved: [u8; 6],
}

impl OpenHandleRecord {
    pub const EMPTY: Self = Self {
        process_id: 0,
        kind: 0,
        access: 0,
        reserved: [0; 6],
    };
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OpenHandleList {
    pub written: u32,
    pub required: u32,
    pub truncated: u32,
    pub reserved: u32,
    pub records: [OpenHandleRecord; MAX_RECORDS],
}

impl OpenHandleList {
    pub const fn empty() -> Self {
        Self {
            written: 0,
            required: 0,
            truncated: 0,
            reserved: 0,
            records: [OpenHandleRecord::EMPTY; MAX_RECORDS],
        }
    }
}
