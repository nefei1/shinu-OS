pub const TEMPORARY_FILE_ABI_VERSION: u32 = 1;

pub const PUBLICATION_PUBLISHED: u32 = 1;
pub const PUBLICATION_PUBLISHED_WITH_BACKUP: u32 = 2;
pub const PUBLICATION_NOT_PUBLISHED: u32 = 3;
pub const PUBLICATION_RECOVERY_REQUIRED: u32 = 4;

pub const PUBLICATION_FLAG_TARGET_PRESENT: u32 = 1 << 0;
pub const PUBLICATION_FLAG_STAGED_PRESENT: u32 = 1 << 1;
pub const PUBLICATION_FLAG_BACKUP_PRESENT: u32 = 1 << 2;
pub const PUBLICATION_FLAG_TARGET_STATE_UNKNOWN: u32 = 1 << 3;
pub const PUBLICATION_FLAG_STAGED_STATE_UNKNOWN: u32 = 1 << 4;
pub const PUBLICATION_FLAG_BACKUP_STATE_UNKNOWN: u32 = 1 << 5;

pub const TEMPORARY_PATH_CAPACITY: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TemporaryPublicationRequest {
    pub version: u32,
    pub size: u32,
    pub temporary_path_ptr: u64,
    pub temporary_path_length: u64,
    pub target_path_ptr: u64,
    pub target_path_length: u64,
    pub result_ptr: u64,
    pub result_size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TemporaryPublicationResult {
    pub version: u32,
    pub size: u32,
    pub outcome: u32,
    pub flags: u32,
    pub temporary_path_length: u32,
    pub backup_path_length: u32,
    pub target_path_length: u32,
    pub reserved: u32,
    pub temporary_path: [u8; TEMPORARY_PATH_CAPACITY],
    pub backup_path: [u8; TEMPORARY_PATH_CAPACITY],
    pub target_path: [u8; TEMPORARY_PATH_CAPACITY],
}

impl TemporaryPublicationResult {
    pub const fn empty() -> Self {
        Self {
            version: TEMPORARY_FILE_ABI_VERSION,
            size: core::mem::size_of::<Self>() as u32,
            outcome: 0,
            flags: 0,
            temporary_path_length: 0,
            backup_path_length: 0,
            target_path_length: 0,
            reserved: 0,
            temporary_path: [0; TEMPORARY_PATH_CAPACITY],
            backup_path: [0; TEMPORARY_PATH_CAPACITY],
            target_path: [0; TEMPORARY_PATH_CAPACITY],
        }
    }
}
