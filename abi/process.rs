//! Fixed-size, versioned process supervision ABI.
#![allow(dead_code)]

pub const PROCESS_ABI_VERSION: u64 = 1;
pub const SPAWN_OPTIONS_VERSION: u64 = 1;
pub const MAX_CHILDREN: usize = 8;
pub const SPAWN_STDIN_AT_EOF: u64 = 1;
pub const SPAWN_DISPLAY_SERVICE: u64 = 1 << 1;
pub const PROCESS_FLAG_EXIT_CODE_VALID: u64 = 1;
pub const PROCESS_FLAG_TERMINATION_REQUESTED: u64 = 2;

/// The only process signal currently supported by the Shinu process ABI.
pub const PROCESS_SIGNAL_SIGINT: u64 = 2;

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicProcessState {
    Ready = 1,
    Running = 2,
    Sleeping = 3,
    Blocked = 4,
    Terminating = 5,
    Exited = 6,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessRecord {
    pub process_id: u64,
    pub owner_cpu: u32,
    pub state: u32,
    pub exit_code: i64,
    pub flags: u64,
}

impl ProcessRecord {
    pub const EMPTY: Self = Self {
        process_id: 0,
        owner_cpu: 0,
        state: 0,
        exit_code: 0,
        flags: 0,
    };
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessSnapshot {
    pub version: u64,
    pub size: u64,
    pub record_size: u32,
    pub count: u32,
    pub records: [ProcessRecord; MAX_CHILDREN],
}

impl ProcessSnapshot {
    pub const fn empty() -> Self {
        Self {
            version: PROCESS_ABI_VERSION,
            size: core::mem::size_of::<Self>() as u64,
            record_size: core::mem::size_of::<ProcessRecord>() as u32,
            count: 0,
            records: [ProcessRecord::EMPTY; MAX_CHILDREN],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpawnOptions {
    pub version: u64,
    pub size: u64,
    pub flags: u64,
    pub path_ptr: u64,
    pub path_len: u64,
    pub argv_ptr: u64,
    pub argc: u64,
    pub stdin_read_fd: u64,
    pub stdout_write_fd: u64,
}

impl SpawnOptions {
    pub const fn valid_header(self) -> bool {
        self.version == SPAWN_OPTIONS_VERSION
            && self.size == core::mem::size_of::<Self>() as u64
            && self.flags & !SPAWN_STDIN_AT_EOF == 0
    }
}

pub const SPAWN_OPTIONS_V2_VERSION: u64 = 2;
pub const SPAWN_INHERIT_STDIO: u64 = 1 << 2;
pub const SPAWN_TAKE_INPUT_FOCUS: u64 = 1 << 3;

/// Version-2 spawn options add an explicit stderr pipe and opt-in inheritance.
/// Version 1 remains byte-for-byte unchanged for existing callers.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpawnOptionsV2 {
    pub version: u64,
    pub size: u64,
    pub flags: u64,
    pub path_ptr: u64,
    pub path_len: u64,
    pub argv_ptr: u64,
    pub argc: u64,
    pub stdin_read_fd: u64,
    pub stdout_write_fd: u64,
    pub stderr_write_fd: u64,
}

impl SpawnOptionsV2 {
    pub const fn valid_header(self) -> bool {
        self.version == SPAWN_OPTIONS_V2_VERSION
            && self.size == core::mem::size_of::<Self>() as u64
            && self.flags
                & !(SPAWN_STDIN_AT_EOF
                    | SPAWN_DISPLAY_SERVICE
                    | SPAWN_INHERIT_STDIO
                    | SPAWN_TAKE_INPUT_FOCUS)
                == 0
    }
}

// Fail every kernel/userland build if the shared syscall ABI layout drifts.
const _: () = {
    assert!(core::mem::size_of::<ProcessRecord>() == 32);
    assert!(core::mem::offset_of!(ProcessRecord, process_id) == 0);
    assert!(core::mem::offset_of!(ProcessRecord, owner_cpu) == 8);
    assert!(core::mem::offset_of!(ProcessRecord, state) == 12);
    assert!(core::mem::offset_of!(ProcessRecord, exit_code) == 16);
    assert!(core::mem::offset_of!(ProcessRecord, flags) == 24);
    assert!(core::mem::size_of::<ProcessSnapshot>() == 280);
    assert!(core::mem::offset_of!(ProcessSnapshot, record_size) == 16);
    assert!(core::mem::offset_of!(ProcessSnapshot, count) == 20);
    assert!(core::mem::offset_of!(ProcessSnapshot, records) == 24);
    assert!(core::mem::size_of::<SpawnOptions>() == 72);
    assert!(core::mem::offset_of!(SpawnOptions, flags) == 16);
    assert!(core::mem::offset_of!(SpawnOptions, path_ptr) == 24);
    assert!(core::mem::offset_of!(SpawnOptions, stdin_read_fd) == 56);
    assert!(core::mem::offset_of!(SpawnOptions, stdout_write_fd) == 64);
    assert!(core::mem::size_of::<SpawnOptionsV2>() == 80);
    assert!(core::mem::offset_of!(SpawnOptionsV2, stderr_write_fd) == 72);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_are_stable() {
        assert_eq!(core::mem::size_of::<ProcessRecord>(), 32);
        assert_eq!(core::mem::size_of::<ProcessSnapshot>(), 280);
        assert_eq!(core::mem::size_of::<SpawnOptions>(), 72);
        assert_eq!(core::mem::offset_of!(ProcessSnapshot, records), 24);
        let snapshot = ProcessSnapshot::empty();
        assert_eq!(snapshot.version, PROCESS_ABI_VERSION);
        assert_eq!(snapshot.size, 280);
        assert_eq!(snapshot.record_size, 32);
        assert_eq!(snapshot.count, 0);
    }

    #[test]
    fn spawn_v2_layout_and_flags_are_versioned() {
        let options = SpawnOptionsV2 {
            version: SPAWN_OPTIONS_V2_VERSION,
            size: 80,
            flags: SPAWN_INHERIT_STDIO | SPAWN_DISPLAY_SERVICE,
            path_ptr: 1,
            path_len: 1,
            argv_ptr: 1,
            argc: 1,
            stdin_read_fd: u64::MAX,
            stdout_write_fd: u64::MAX,
            stderr_write_fd: u64::MAX,
        };
        assert!(options.valid_header());
        assert_eq!(core::mem::size_of::<SpawnOptionsV2>(), 80);
        assert!(
            !SpawnOptionsV2 {
                flags: 1 << 8,
                ..options
            }
            .valid_header()
        );
        assert!(
            !SpawnOptionsV2 {
                version: 1,
                ..options
            }
            .valid_header()
        );
    }

    #[test]
    fn spawn_header_rejects_unknown_versions_and_flags() {
        let options = SpawnOptions {
            version: 1,
            size: 72,
            flags: SPAWN_STDIN_AT_EOF,
            path_ptr: 1,
            path_len: 1,
            argv_ptr: 1,
            argc: 1,
            stdin_read_fd: u64::MAX,
            stdout_write_fd: u64::MAX,
        };
        assert!(options.valid_header());
        assert!(
            !SpawnOptions {
                flags: SPAWN_DISPLAY_SERVICE,
                ..options
            }
            .valid_header()
        );
        assert!(
            !SpawnOptions {
                version: 2,
                ..options
            }
            .valid_header()
        );
        assert!(
            !SpawnOptions {
                flags: 4,
                ..options
            }
            .valid_header()
        );
        assert!(
            !SpawnOptions {
                size: 64,
                ..options
            }
            .valid_header()
        );
    }
}

#[cfg(test)]
mod signal_tests {
    use super::PROCESS_SIGNAL_SIGINT;

    #[test]
    fn sigint_number_is_stable() {
        assert_eq!(PROCESS_SIGNAL_SIGINT, 2);
    }
}
