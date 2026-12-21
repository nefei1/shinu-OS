//! Shared user-process file descriptor table capacity.

/// Number of process-owned file, directory, and pipe descriptor slots.
pub const MAX_USER_FILE_DESCRIPTORS: usize = 128;
