#![no_std]
#![feature(alloc_error_handler)]

extern crate alloc;

mod allocator;
mod user_heap;

pub use alloc::{boxed::Box, string::String, vec::Vec};
pub use allocator::growth_calls as heap_growth_calls;

#[path = "../../abi/directory.rs"]
mod directory_abi;
#[path = "../../abi/ipc.rs"]
mod ipc_abi;
#[path = "../../abi/open_handles.rs"]
mod open_handle_abi;
#[path = "../../abi/user_mapping.rs"]
mod user_mapping_abi;
#[path = "../../abi/user_file.rs"]
mod user_file_abi;
#[path = "../../abi/shared_memory.rs"]
mod shared_memory_abi;
#[path = "../../abi/pipe.rs"]
mod pipe_abi;
#[path = "../../abi/process.rs"]
mod process_abi;
#[path = "../../abi/shell_pipeline.rs"]
mod shell_pipeline_abi;
#[path = "../../abi/temporary_file.rs"]
mod temporary_file_abi;
#[path = "../../abi/display.rs"]
pub mod display_abi;
#[path = "../../abi/input.rs"]
mod input_abi;
#[path = "../../abi/window.rs"]
pub mod window_abi;

pub use window_abi::{WindowMessage, WindowMessageKind};

pub mod graphics;
pub mod input;
pub mod keyboard_layout;
pub mod terminal;
pub mod window;
pub use window::{WindowId, WindowManager, WindowRect};
pub use display_abi::DisplayInfo;
pub use shell_pipeline_abi::{
    split as split_pipeline, split_background, SplitError as PipelineSplitError,
};
pub use temporary_file_abi::{
    TemporaryPublicationResult, PUBLICATION_NOT_PUBLISHED, PUBLICATION_PUBLISHED,
    PUBLICATION_PUBLISHED_WITH_BACKUP, PUBLICATION_RECOVERY_REQUIRED,
    PUBLICATION_FLAG_BACKUP_PRESENT, PUBLICATION_FLAG_BACKUP_STATE_UNKNOWN,
    PUBLICATION_FLAG_STAGED_PRESENT, PUBLICATION_FLAG_STAGED_STATE_UNKNOWN,
    PUBLICATION_FLAG_TARGET_PRESENT, PUBLICATION_FLAG_TARGET_STATE_UNKNOWN,
};
pub use process_abi::{
    ProcessRecord, ProcessSnapshot, PublicProcessState, SpawnOptions,
    PROCESS_ABI_VERSION, PROCESS_FLAG_EXIT_CODE_VALID, PROCESS_FLAG_TERMINATION_REQUESTED,
    PROCESS_SIGNAL_SIGINT,
    SPAWN_OPTIONS_VERSION, SPAWN_STDIN_AT_EOF, SPAWN_DISPLAY_SERVICE,
    SPAWN_OPTIONS_V2_VERSION, SPAWN_INHERIT_STDIO, SPAWN_TAKE_INPUT_FOCUS, SpawnOptionsV2,
};

pub use open_handle_abi::{
    OpenHandleList, OpenHandleRecord, ACCESS_APPEND, ACCESS_READ, ACCESS_WRITE,
    KIND_CWD, KIND_DIRECTORY, KIND_FILE, MAX_RECORDS as MAX_OPEN_HANDLE_RESULTS,
};
pub use user_file_abi::MAX_USER_FILE_DESCRIPTORS;
pub use ipc_abi::{MAILBOX_CAPACITY as MAX_IPC_MESSAGES, MAX_MESSAGE_LENGTH as MAX_IPC_MESSAGE_LENGTH};

use core::arch::{asm, global_asm};
use core::{alloc::Layout, panic::PanicInfo, ptr::NonNull};

global_asm!(
    r#"
    .section .text._start,"ax"
    .global _start
    .type _start,@function
_start:
    xor rbp, rbp
    mov rdi, rsp
    and rsp, -16
    call __shinu_start
    ud2
    "#
);

unsafe extern "C" {
    fn shinu_main(argc: usize, argv: *const *const u8) -> i64;
}

/// Validates the kernel's initial argc/argv/envp/auxv stack before entering
/// the application. The stack is kernel-built and lives in the process's
/// private user address space.
#[unsafe(no_mangle)]
pub extern "C" fn __shinu_start(stack: *const u64) -> ! {
    if stack.is_null() {
        exit(127);
    }

    let argc = unsafe { stack.read() as usize };
    if argc == 0 || argc > MAX_ARGUMENTS {
        exit(127);
    }

    let argv = unsafe { stack.add(1) as *const *const u8 };
    for index in 0..argc {
        if unsafe { argv.add(index).read() }.is_null() {
            exit(127);
        }
    }
    if unsafe { argv.add(argc).read() } != core::ptr::null() {
        exit(127);
    }

    let envp = unsafe { argv.add(argc + 1) };
    if unsafe { envp.read() } != core::ptr::null() {
        exit(127);
    }

    let auxv = unsafe { envp.add(1) as *const u64 };
    let mut page_size = 0u64;
    let mut entry_point = 0u64;
    let mut terminated = false;
    for index in 0..16usize {
        let key = unsafe { auxv.add(index * 2).read() };
        let value = unsafe { auxv.add(index * 2 + 1).read() };
        if key == 0 {
            terminated = true;
            break;
        }
        match key {
            6 => page_size = value,
            9 => entry_point = value,
            _ => {}
        }
    }
    if !terminated || page_size != 4096 || entry_point == 0 {
        exit(127);
    }

    let status = unsafe { shinu_main(argc, argv) };
    exit(status);
}


/// Queries the active display mode without exposing the physical scanout mapping.
pub fn display_info() -> Result<DisplayInfo, i64> {
    let mut info = DisplayInfo::default();
    let result = syscall4(44, &mut info as *mut DisplayInfo as u64,
        core::mem::size_of::<DisplayInfo>() as u64, 0, 0);
    if result < 0 { Err(result) } else { Ok(info) }
}

/// Reads and resets kernel display-path performance counters.
pub fn display_perf_counters() -> Result<display_abi::DisplayPerfCounters, i64> {
    let mut counters = display_abi::DisplayPerfCounters::default();
    let result = syscall4(
        60,
        &mut counters as *mut display_abi::DisplayPerfCounters as u64,
        core::mem::size_of::<display_abi::DisplayPerfCounters>() as u64,
        0,
        0,
    );
    if result < 0 {
        Err(result)
    } else {
        Ok(counters)
    }
}

/// Creates an opaque process-owned XRGB8888 surface.
pub fn display_surface_create(width: u32, height: u32, x: i32, y: i32) -> Result<u64, i64> {
    let result = syscall4(45, width as u64, height as u64, x as i64 as u64, y as i64 as u64);
    if result < 0 { Err(result) } else if result == 0 { Err(-5) } else { Ok(result as u64) }
}

/// Submits a bounded set of damage rectangles in one synchronous present request.
pub fn display_surface_present(
    handle: u64,
    pixels: &[u32],
    damages: &[display_abi::SurfaceDamageRect],
) -> i64 {
    if damages.is_empty() || damages.len() > display_abi::MAX_DAMAGE_RECTS {
        return -22;
    }
    let Some(byte_length) = pixels.len().checked_mul(core::mem::size_of::<u32>()) else {
        return -22;
    };
    let mut request = display_abi::SurfacePresentRequest {
        version: display_abi::DISPLAY_ABI_VERSION,
        size: core::mem::size_of::<display_abi::SurfacePresentRequest>() as u32,
        handle,
        buffer_ptr: pixels.as_ptr() as u64,
        buffer_length: byte_length as u64,
        damage_count: damages.len() as u32,
        ..display_abi::SurfacePresentRequest::default()
    };
    request.damages[..damages.len()].copy_from_slice(damages);
    syscall4(46, &request as *const _ as u64, 0, 0, 0)
}

/// Destroys one surface owned by the current process.
pub fn display_surface_destroy(handle: u64) -> i64 {
    syscall4(47, handle, 0, 0, 0)
}

pub const STDIN: u64 = 0;
pub const STDOUT: u64 = 1;
pub const STDERR: u64 = 2;
pub const OPEN_READ: u64 = 1;
pub const OPEN_WRITE: u64 = 1 << 1;
pub const OPEN_CREATE: u64 = 1 << 2;
pub const OPEN_APPEND: u64 = 1 << 3;
pub const OPEN_DIRECTORY: u64 = 1 << 4;
pub const MAX_GETDENTS_BUFFER: usize = directory_abi::MAX_BUFFER_SIZE;
pub const DIRECTORY_ENTRY_TYPE_REGULAR: u8 = directory_abi::TYPE_REGULAR;
pub const DIRECTORY_ENTRY_TYPE_DIRECTORY: u8 = directory_abi::TYPE_DIRECTORY;
pub const MAX_SYSCALL_IO: usize = 256;
pub const MAX_PATH_LENGTH: usize = 255;
pub const MAX_ARGUMENTS: usize = 16;
pub const MAX_PIPE_COMMANDS: usize = pipe_abi::MAX_PIPE_COMMANDS;
pub const MAX_ARGUMENT_LENGTH: usize = 255;
pub const IPC_MAX_MESSAGE_LENGTH: usize = 64;
pub const IPC_RECEIVE_NONBLOCK: u64 = 1;
pub const WAIT_ANY_INPUT: u64 = 1 << 0;
pub const WAIT_ANY_IPC: u64 = 1 << 1;
pub const WAIT_ANY_PIPE_READ: u64 = 1 << 2;
pub const WAIT_ANY_CHILD: u64 = 1 << 3;
pub const SHM_MAX_OBJECT_SIZE: usize = shared_memory_abi::MAX_OBJECT_SIZE;
pub const SHM_MAX_TOTAL_SIZE: usize = shared_memory_abi::MAX_TOTAL_SIZE;
pub const SHM_PAGE_SIZE: usize = shared_memory_abi::PAGE_SIZE;
pub const SHM_MAX_OBJECTS: usize = shared_memory_abi::MAX_OBJECTS;
pub const SHM_MAX_HANDLES: usize = shared_memory_abi::MAX_HANDLES_PER_PROCESS;

pub const fn shm_quota_allows(current_pages: usize, requested_pages: usize) -> bool {
    shared_memory_abi::quota_allows(current_pages, requested_pages)
}
pub const SHM_RIGHT_READ: u64 = 1;
pub const SHM_RIGHT_WRITE: u64 = 2;
pub const SHM_RIGHT_GRANT: u64 = 4;
pub const MAX_USER_MAPPINGS: usize = user_mapping_abi::MAX_MAPPINGS;
pub use user_mapping_abi::{VM_READ, VM_WRITE};

#[inline(always)]
fn syscall4(number: u64, first: u64, second: u64, third: u64, fourth: u64) -> i64 {
    let result: u64;
    unsafe {
        asm!(
            "int 0x80",
            inlateout("rax") number => result,
            in("rdi") first,
            in("rsi") second,
            in("rdx") third,
            in("rcx") fourth,
            options(nostack),
        );
    }
    result as i64
}

/// Requests a contiguous range of zero-filled user heap pages from the kernel.
pub fn heap_extend(page_count: usize) -> Result<NonNull<u8>, i64> {
    if page_count == 0 {
        return Err(-22);
    }
    let result = syscall4(29, page_count as u64, 0, 0, 0);
    if result < 0 {
        Err(result)
    } else {
        NonNull::new(result as *mut u8).ok_or(-5)
    }
}

/// Creates a zero-filled, private anonymous mapping in the current process.
/// The returned pointer is page-aligned and valid until a matching vm_unmap.
pub fn vm_map(length: usize, flags: u64) -> Result<NonNull<u8>, i64> {
    let length = u64::try_from(length).map_err(|_| -22i64)?;
    if user_mapping_abi::round_pages(length as usize).is_none()
        || !user_mapping_abi::flags_valid(flags)
    {
        return Err(-22);
    }
    let result = syscall4(30, length, flags, 0, 0);
    if result < 0 {
        Err(result)
    } else {
        NonNull::new(result as *mut u8).ok_or(-5)
    }
}

/// Removes one complete mapping. All pointers into the region become invalid
/// after success; the base must be the exact pointer returned by vm_map.
pub fn vm_unmap(base: NonNull<u8>, length: usize) -> Result<(), i64> {
    let length = u64::try_from(length).map_err(|_| -22i64)?;
    if user_mapping_abi::round_pages(length as usize).is_none()
        || base.as_ptr() as usize & (user_mapping_abi::PAGE_SIZE - 1) != 0
    {
        return Err(-22);
    }
    let result = syscall4(31, base.as_ptr() as u64, length, 0, 0);
    if result < 0 {
        Err(result)
    } else if result == 0 {
        Ok(())
    } else {
        Err(-5)
    }
}

/// Writes at most 256 bytes to a standard stream or process-owned descriptor.
/// Negative results are returned unchanged as signed errno values.
pub fn write(descriptor: u64, bytes: &[u8]) -> i64 {
    if bytes.len() > MAX_SYSCALL_IO {
        return -22;
    }
    syscall4(5, descriptor, bytes.as_ptr() as u64, bytes.len() as u64, 0)
}

/// Writes a complete slice using bounded syscall-sized chunks.
pub fn write_all(descriptor: u64, mut bytes: &[u8]) -> i64 {
    let mut total = 0usize;
    while !bytes.is_empty() {
        let count = bytes.len().min(MAX_SYSCALL_IO);
        let result = write(descriptor, &bytes[..count]);
        if result < 0 {
            return result;
        }
        let written = result as usize;
        if written == 0 || written > count {
            return -5;
        }
        total += written;
        bytes = &bytes[written..];
    }
    total as i64
}

/// Reads at most 256 bytes from stdin or a readable process-owned descriptor.
pub fn read(descriptor: u64, output: &mut [u8]) -> i64 {
    if output.len() > MAX_SYSCALL_IO {
        return -22;
    }
    syscall4(3, descriptor, output.as_mut_ptr() as u64, output.len() as u64, 0)
}

/// Reads without parking the process. Returns -EAGAIN when a pipe or TTY
/// currently has no data; regular files complete immediately.
pub fn read_nonblocking(descriptor: u64, output: &mut [u8]) -> i64 {
    if output.len() > MAX_SYSCALL_IO {
        return -22;
    }
    syscall4(3, descriptor, output.as_mut_ptr() as u64, output.len() as u64, 1)
}

/// Opens a VFS path using the kernel's existing open flags.
pub fn open(path: &[u8], flags: u64) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(2, path.as_ptr() as u64, path.len() as u64, flags, 0)
}

/// Changes the current process working directory.
pub fn chdir(path: &[u8]) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(10, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

/// Copies the canonical absolute working directory, including its trailing NUL.
/// Returns the path length excluding the NUL byte.
pub fn getcwd(output: &mut [u8]) -> i64 {
    if output.is_empty() || output.len() > MAX_PATH_LENGTH + 1 {
        return -22;
    }
    syscall4(11, output.as_mut_ptr() as u64, output.len() as u64, 0, 0)
}

/// Reads a batch of complete Shinu directory records from a directory descriptor.
pub fn getdents(descriptor: u64, output: &mut [u8]) -> i64 {
    if output.is_empty() || output.len() > MAX_GETDENTS_BUFFER {
        return -22;
    }
    syscall4(9, descriptor, output.as_mut_ptr() as u64, output.len() as u64, 0)
}

/// One validated entry borrowed from the caller's getdents buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectoryEntry<'a> {
    pub name: &'a str,
    pub file_type: u8,
    pub size: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryEntryError {
    MalformedRecord,
}

pub struct DirectoryEntries<'a> {
    bytes: &'a [u8],
    offset: usize,
    failed: bool,
}

impl<'a> Iterator for DirectoryEntries<'a> {
    type Item = Result<DirectoryEntry<'a>, DirectoryEntryError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed || self.offset == self.bytes.len() {
            return None;
        }
        let remaining = self.bytes.len().checked_sub(self.offset)?;
        if remaining < directory_abi::HEADER_SIZE {
            self.failed = true;
            return Some(Err(DirectoryEntryError::MalformedRecord));
        }
        let record = &self.bytes[self.offset..];
        let record_length = u16::from_le_bytes([record[0], record[1]]) as usize;
        let name_length = u16::from_le_bytes([record[2], record[3]]) as usize;
        let file_type = record[directory_abi::FILE_TYPE_OFFSET];
        let size = u32::from_le_bytes([
            record[directory_abi::SIZE_OFFSET],
            record[directory_abi::SIZE_OFFSET + 1],
            record[directory_abi::SIZE_OFFSET + 2],
            record[directory_abi::SIZE_OFFSET + 3],
        ]);
        let valid = directory_abi::aligned_record_length(name_length) == Some(record_length)
            && record_length <= remaining
            && record_length % directory_abi::RECORD_ALIGNMENT == 0
            && name_length != 0
            && record[directory_abi::RESERVED_OFFSET..directory_abi::SIZE_OFFSET]
                .iter().all(|byte| *byte == 0)
            && matches!(file_type, directory_abi::TYPE_UNKNOWN
                | directory_abi::TYPE_REGULAR | directory_abi::TYPE_DIRECTORY)
            && (file_type != directory_abi::TYPE_DIRECTORY || size == 0);
        if !valid {
            self.failed = true;
            return Some(Err(DirectoryEntryError::MalformedRecord));
        }

        let name_end = directory_abi::NAME_OFFSET + name_length;
        if name_end >= record_length
            || record[name_end] != 0
            || record[name_end + 1..record_length].iter().any(|byte| *byte != 0)
        {
            self.failed = true;
            return Some(Err(DirectoryEntryError::MalformedRecord));
        }
        let name = match core::str::from_utf8(&record[directory_abi::NAME_OFFSET..name_end]) {
            Ok(name) => name,
            Err(_) => {
                self.failed = true;
                return Some(Err(DirectoryEntryError::MalformedRecord));
            }
        };
        if name.as_bytes().contains(&0) {
            self.failed = true;
            return Some(Err(DirectoryEntryError::MalformedRecord));
        }
        self.offset += record_length;
        Some(Ok(DirectoryEntry { name, file_type, size }))
    }
}

/// Creates a defensive, allocation-free iterator over one getdents result.
pub fn directory_entries(bytes: &[u8]) -> DirectoryEntries<'_> {
    DirectoryEntries { bytes, offset: 0, failed: false }
}

/// Creates an anonymous pipe and writes its read/write descriptors to output.
pub fn pipe(output: &mut [u64; 2]) -> i64 {
    syscall4(32, output.as_mut_ptr() as u64, 0, 0, 0)
}

/// Creates an anonymous pipe and returns its (read descriptor, write descriptor).
pub fn pipe_create() -> Result<(u64, u64), i64> {
    let mut descriptors = [0u64; 2];
    let result = pipe(&mut descriptors);
    if result < 0 { Err(result) } else { Ok((descriptors[0], descriptors[1])) }
}

/// Closes a process-owned descriptor (3–6).
pub fn close(descriptor: u64) -> i64 {
    syscall4(4, descriptor, 0, 0, 0)
}

/// Creates an exclusively named, process-owned temporary regular file.
/// The returned descriptor is writable and is removed by deferred process cleanup
/// unless a later kernel publication operation retires its registration.
pub fn create_temporary_file(path: &[u8]) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(40, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

/// Publishes a closed process-owned temporary sibling through one kernel operation.
/// The result structure reports the publication outcome and every recovery path.
pub fn publish_temporary_file(
    temporary_path: &[u8],
    target_path: &[u8],
    result: &mut TemporaryPublicationResult,
) -> i64 {
    if temporary_path.is_empty()
        || temporary_path.len() > MAX_PATH_LENGTH
        || temporary_path.contains(&0)
        || target_path.is_empty()
        || target_path.len() > MAX_PATH_LENGTH
        || target_path.contains(&0)
    {
        return -22;
    }
    *result = TemporaryPublicationResult::empty();
    let request = temporary_file_abi::TemporaryPublicationRequest {
        version: temporary_file_abi::TEMPORARY_FILE_ABI_VERSION,
        size: core::mem::size_of::<temporary_file_abi::TemporaryPublicationRequest>() as u32,
        temporary_path_ptr: temporary_path.as_ptr() as u64,
        temporary_path_length: temporary_path.len() as u64,
        target_path_ptr: target_path.as_ptr() as u64,
        target_path_length: target_path.len() as u64,
        result_ptr: result as *mut TemporaryPublicationResult as u64,
        result_size: core::mem::size_of::<TemporaryPublicationResult>() as u64,
    };
    syscall4(
        41,
        &request as *const temporary_file_abi::TemporaryPublicationRequest as u64,
        core::mem::size_of::<temporary_file_abi::TemporaryPublicationRequest>() as u64,
        0,
        0,
    )
}

/// Explicitly discards a registered temporary file owned by this process.
pub fn discard_temporary_file(path: &[u8]) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(42, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

/// Creates a single directory. Negative results are returned unchanged.
pub fn mkdir(path: &[u8]) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(12, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

/// Removes a regular file; directories are rejected.
pub fn unlink(path: &[u8]) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(13, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

/// Removes one empty directory.
pub fn rmdir(path: &[u8]) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(14, path.as_ptr() as u64, path.len() as u64, 0, 0)
}

/// Renames or moves a file or directory. Both paths are validated before entry.
pub fn rename(source: &[u8], destination: &[u8]) -> i64 {
    if source.is_empty()
        || source.len() > MAX_PATH_LENGTH
        || source.contains(&0)
        || destination.is_empty()
        || destination.len() > MAX_PATH_LENGTH
        || destination.contains(&0)
    {
        return -22;
    }
    syscall4(
        15,
        source.as_ptr() as u64,
        source.len() as u64,
        destination.as_ptr() as u64,
        destination.len() as u64,
    )
}

/// Copies a regular file; returns the number of bytes copied on success.
pub fn copy(source: &[u8], destination: &[u8]) -> i64 {
    if source.is_empty()
        || source.len() > MAX_PATH_LENGTH
        || source.contains(&0)
        || destination.is_empty()
        || destination.len() > MAX_PATH_LENGTH
        || destination.contains(&0)
    {
        return -22;
    }
    syscall4(
        16,
        source.as_ptr() as u64,
        source.len() as u64,
        destination.as_ptr() as u64,
        destination.len() as u64,
    )
}

/// Sets the length of a process-owned writable regular-file descriptor.
pub fn ftruncate(descriptor: u64, length: u64) -> i64 {
    syscall4(17, descriptor, length, 0, 0)
}

/// Queries exact-object open handles and live process CWD users into a fixed
/// bounded result. The result header reports written, required and truncated.
pub fn lsof(path: &[u8], output: &mut OpenHandleList) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(
        18,
        path.as_ptr() as u64,
        path.len() as u64,
        output as *mut OpenHandleList as u64,
        core::mem::size_of::<OpenHandleList>() as u64,
    )
}

/// Starts a direct child with optional pipe-backed stdin and stdout.
pub fn spawn_with_stdio(
    path: &[u8],
    argv: &[*const u8],
    stdin_read_fd: Option<u64>,
    stdout_write_fd: Option<u64>,
) -> i64 {
    if path.is_empty()
        || path.len() > MAX_PATH_LENGTH
        || path.contains(&0)
        || argv.is_empty()
        || argv.len() > MAX_ARGUMENTS
        || argv.iter().any(|pointer| pointer.is_null())
    {
        return -22;
    }
    let options = pipe_abi::SpawnWithStdioOptions {
        version: pipe_abi::PIPE_OPTIONS_VERSION,
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        argv_ptr: argv.as_ptr() as u64,
        argc: argv.len() as u64,
        stdin_read_fd: stdin_read_fd.unwrap_or(pipe_abi::NO_PIPE_DESCRIPTOR),
        stdout_write_fd: stdout_write_fd.unwrap_or(pipe_abi::NO_PIPE_DESCRIPTOR),
    };
    syscall4(33, &options as *const _ as u64, 0, 0, 0)
}

/// Starts a direct child with a versioned set of standard-stream options.
/// Starts the designated graphical server as a direct child. The kernel
/// grants the exclusive display-service capability only to this process.
/// Launches a child with the version-2 explicit stdio contract.
pub fn spawn_with_stdio_v2(
    path: &[u8],
    argv: &[*const u8],
    stdin_read_fd: Option<u64>,
    stdout_write_fd: Option<u64>,
    stderr_write_fd: Option<u64>,
    stdin_at_eof: bool,
    inherit_stdio: bool,
) -> i64 {
    spawn_with_stdio_v2_with_focus(
        path,
        argv,
        stdin_read_fd,
        stdout_write_fd,
        stderr_write_fd,
        stdin_at_eof,
        inherit_stdio,
        false,
    )
}

/// Starts a version-2 child and transfers input focus before it can enter
/// its first syscall on another CPU.
pub fn spawn_with_stdio_v2_with_focus(
    path: &[u8],
    argv: &[*const u8],
    stdin_read_fd: Option<u64>,
    stdout_write_fd: Option<u64>,
    stderr_write_fd: Option<u64>,
    stdin_at_eof: bool,
    inherit_stdio: bool,
    take_input_focus: bool,
) -> i64 {
    if path.is_empty()
        || path.len() > MAX_PATH_LENGTH
        || path.contains(&0)
        || argv.is_empty()
        || argv.len() > MAX_ARGUMENTS
        || argv.iter().any(|pointer| pointer.is_null())
        || (stdin_at_eof && stdin_read_fd.is_some())
    {
        return -22;
    }
    let mut flags = 0;
    if stdin_at_eof { flags |= SPAWN_STDIN_AT_EOF; }
    if inherit_stdio { flags |= SPAWN_INHERIT_STDIO; }
    if take_input_focus { flags |= SPAWN_TAKE_INPUT_FOCUS; }
    let options = SpawnOptionsV2 {
        version: SPAWN_OPTIONS_V2_VERSION,
        size: core::mem::size_of::<SpawnOptionsV2>() as u64,
        flags,
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        argv_ptr: argv.as_ptr() as u64,
        argc: argv.len() as u64,
        stdin_read_fd: stdin_read_fd.unwrap_or(pipe_abi::NO_PIPE_DESCRIPTOR),
        stdout_write_fd: stdout_write_fd.unwrap_or(pipe_abi::NO_PIPE_DESCRIPTOR),
        stderr_write_fd: stderr_write_fd.unwrap_or(pipe_abi::NO_PIPE_DESCRIPTOR),
    };
    syscall4(38, &options as *const _ as u64, 0, 0, 0)
}

/// Starts an external command with the current process's standard streams.
pub fn spawn_inheriting_stdio(path: &[u8], argv: &[*const u8]) -> i64 {
    spawn_with_stdio_v2(path, argv, None, None, None, false, true)
}

pub fn spawn_display_service(path: &[u8], argv: &[*const u8]) -> i64 {
    if path.is_empty()
        || path.len() > MAX_PATH_LENGTH
        || path.contains(&0)
        || argv.is_empty()
        || argv.len() > MAX_ARGUMENTS
        || argv.iter().any(|pointer| pointer.is_null())
    {
        return -22;
    }
    let options = process_abi::SpawnOptionsV2 {
        version: process_abi::SPAWN_OPTIONS_V2_VERSION,
        size: core::mem::size_of::<process_abi::SpawnOptionsV2>() as u64,
        flags: process_abi::SPAWN_DISPLAY_SERVICE,
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        argv_ptr: argv.as_ptr() as u64,
        argc: argv.len() as u64,
        stdin_read_fd: pipe_abi::NO_PIPE_DESCRIPTOR,
        stdout_write_fd: pipe_abi::NO_PIPE_DESCRIPTOR,
        stderr_write_fd: pipe_abi::NO_PIPE_DESCRIPTOR,
    };
    syscall4(38, &options as *const _ as u64, 0, 0, 0)
}

pub fn spawn_with_options(
    path: &[u8],
    argv: &[*const u8],
    stdin_read_fd: Option<u64>,
    stdout_write_fd: Option<u64>,
    stdin_at_eof: bool,
) -> i64 {
    if path.is_empty()
        || path.len() > MAX_PATH_LENGTH
        || path.contains(&0)
        || argv.is_empty()
        || argv.len() > MAX_ARGUMENTS
        || argv.iter().any(|pointer| pointer.is_null())
        || (stdin_at_eof && stdin_read_fd.is_some())
    {
        return -22;
    }
    let options = process_abi::SpawnOptions {
        version: process_abi::SPAWN_OPTIONS_VERSION,
        size: core::mem::size_of::<process_abi::SpawnOptions>() as u64,
        flags: if stdin_at_eof { process_abi::SPAWN_STDIN_AT_EOF } else { 0 },
        path_ptr: path.as_ptr() as u64,
        path_len: path.len() as u64,
        argv_ptr: argv.as_ptr() as u64,
        argc: argv.len() as u64,
        stdin_read_fd: stdin_read_fd.unwrap_or(pipe_abi::NO_PIPE_DESCRIPTOR),
        stdout_write_fd: stdout_write_fd.unwrap_or(pipe_abi::NO_PIPE_DESCRIPTOR),
    };
    syscall4(38, &options as *const _ as u64, 0, 0, 0)
}

/// Fills a non-consuming snapshot of the caller's direct children.
pub fn process_snapshot(snapshot: &mut ProcessSnapshot) -> i64 {
    syscall4(
        36,
        snapshot as *mut ProcessSnapshot as u64,
        core::mem::size_of::<ProcessSnapshot>() as u64,
        0,
        0,
    )
}

/// Requests asynchronous termination of one direct child.
pub fn terminate_child(process_id: u64) -> i64 {
    if process_id == 0 || process_id > i64::MAX as u64 {
        return -22;
    }
    syscall4(37, process_id, 0, 0, 0)
}

const SYSCALL_PROCESS_SIGNAL: u64 = 55;
const SYSCALL_PROCESS_TAKE_SIGNAL: u64 = 56;

/// Sends a supported signal to a direct child process. Currently only SIGINT
/// is available; repeated sends coalesce until the child consumes the signal.
pub fn send_signal(process_id: u64, signal: u64) -> i64 {
    if process_id == 0 || process_id > i64::MAX as u64 {
        return -22;
    }
    syscall4(SYSCALL_PROCESS_SIGNAL, process_id, signal, 0, 0)
}

/// Takes the current process's pending signal (2 for SIGINT, 0 when none).
/// Language runtimes can translate SIGINT into their native interrupt exception.
pub fn take_signal() -> i64 {
    syscall4(SYSCALL_PROCESS_TAKE_SIGNAL, 0, 0, 0, 0)
}

/// Sleeps the current process for at least the requested number of milliseconds.
/// Returns monotonic uptime in milliseconds.
pub fn uptime_millis() -> u64 {
    syscall4(54, 0, 0, 0, 0).max(0) as u64
}

/// Returns monotonic uptime in nanoseconds using the kernel's calibrated clocksource.
pub fn uptime_nanos() -> u64 {
    syscall4(57, 0, 0, 0, 0).max(0) as u64
}

/// Returns monotonic uptime in microseconds.
#[inline]
pub fn uptime_micros() -> u64 {
    uptime_nanos() / 1_000
}

/// True when a sub-millisecond performance counter is available.
pub fn high_resolution_clock_available() -> bool {
    syscall4(58, 0, 0, 0, 0) > 0
}

/// Returns a high-resolution, per-CPU performance timestamp in microseconds.
/// Falls back to coarse monotonic uptime when the platform has no perf counter.
#[inline]
pub fn performance_counter_micros() -> u64 {
    let nanos = syscall4(59, 0, 0, 0, 0);
    if nanos < 0 {
        uptime_micros()
    } else {
        nanos as u64 / 1_000
    }
}

pub fn sleep_millis(milliseconds: u64) -> i64 {
    syscall4(39, milliseconds, 0, 0, 0)
}

/// Starts a direct child with the existing TTY/console standard streams.
/// Every argv pointer must refer to a readable NUL-terminated string.
pub fn spawn(path: &[u8], argv: &[*const u8]) -> i64 {
    if path.is_empty()
        || path.len() > MAX_PATH_LENGTH
        || path.contains(&0)
        || argv.is_empty()
        || argv.len() > MAX_ARGUMENTS
        || argv.iter().any(|pointer| pointer.is_null())
    {
        return -22;
    }
    syscall4(
        6,
        path.as_ptr() as u64,
        path.len() as u64,
        argv.as_ptr() as u64,
        argv.len() as u64,
    )
}

/// Requests a guest reboot or shutdown through the kernel power coordinator.
/// Returns a negative errno-style result only when preparation fails.
pub fn power_transition(reboot: bool) -> i64 {
    syscall4(43, if reboot { 1 } else { 2 }, 0, 0, 0)
}

/// Waits for one direct child and stores its signed exit status on success.
pub fn wait(process_id: u64, status: &mut i64) -> i64 {
    syscall4(7, process_id, status as *mut i64 as u64, 0, 0)
}

/// Consumes a completed direct-child status without blocking.
pub fn wait_nonblocking(process_id: u64, status: &mut i64) -> i64 {
    syscall4(52, process_id, status as *mut i64 as u64, 0, 0)
}

/// Returns the current process ID, or a negative errno value.
pub fn getpid() -> i64 {
    syscall4(8, 0, 0, 0, 0)
}

/// Returns the logical CPU currently executing this process.
pub fn current_cpu_id() -> i64 {
    syscall4(34, 0, 0, 0, 0)
}

/// Returns the number of CPUs that have completed scheduler activation.
pub fn smp_online_cpu_count() -> usize {
    usize::try_from(syscall4(34, 1, 0, 0, 0)).unwrap_or(0)
}

/// Returns the logical-CPU bitmask for CPUs that completed scheduler activation.
pub fn smp_online_cpu_mask() -> u64 {
    syscall4(34, 2, 0, 0, 0) as u64
}

/// Pins the next test-only user-process spawn to the calling CPU.
#[cfg(feature = "qemu-self-test")]
pub fn pin_next_spawn_to_current_cpu_for_test() -> bool {
    syscall4(35, 4, 0, 0, 0) == 0
}


/// Sends a copied, bounded message to a live user process.
pub fn ipc_send(target_pid: u64, payload: &[u8]) -> i64 {
    if target_pid == 0 || payload.is_empty() || payload.len() > IPC_MAX_MESSAGE_LENGTH {
        return -22;
    }
    syscall4(19, target_pid, payload.as_ptr() as u64, payload.len() as u64, 0)
}

/// Allows a live process to send messages to this process.
pub fn ipc_allow(sender_pid: u64) -> i64 {
    if sender_pid == 0 || sender_pid > i64::MAX as u64 {
        return -22;
    }
    syscall4(27, sender_pid, 0, 0, 0)
}

/// Revokes a sender. A valid stale PID is accepted as an idempotent no-op.
pub fn ipc_deny(sender_pid: u64) -> i64 {
    if sender_pid == 0 || sender_pid > i64::MAX as u64 {
        return -22;
    }
    syscall4(28, sender_pid, 0, 0, 0)
}

/// Receives one message. A zero sender pointer omits sender identity output.
/// Flags may be zero or IPC_RECEIVE_NONBLOCK.
pub fn ipc_receive(output: &mut [u8], sender_pid: Option<&mut u64>, flags: u64) -> i64 {
    if output.is_empty()
        || output.len() > IPC_MAX_MESSAGE_LENGTH
        || flags & !IPC_RECEIVE_NONBLOCK != 0
    {
        return -22;
    }
    let sender_address = sender_pid.map_or(0, |sender| sender as *mut u64 as u64);
    syscall4(
        20,
        output.as_mut_ptr() as u64,
        output.len() as u64,
        sender_address,
        flags,
    )
}

/// Parks until one selected event source becomes ready. For
/// WAIT_ANY_PIPE_READ, pass the readable pipe descriptor; otherwise pass zero.
pub fn wait_any(mask: u64, pipe_descriptor: Option<u64>) -> i64 {
    if mask == 0
        || mask & !(WAIT_ANY_INPUT | WAIT_ANY_IPC | WAIT_ANY_PIPE_READ | WAIT_ANY_CHILD) != 0
        || (mask & WAIT_ANY_PIPE_READ != 0 && pipe_descriptor.is_none())
        || (mask & WAIT_ANY_PIPE_READ == 0 && pipe_descriptor.is_some())
    {
        return -22;
    }
    syscall4(51, mask, pipe_descriptor.unwrap_or(0), 0, 0)
}

/// Creates a zero-initialized shared-memory object and returns a local handle.
pub fn shm_create(size: usize) -> i64 {
    if size == 0 || size > SHM_MAX_OBJECT_SIZE { return -22; }
    syscall4(21, size as u64, 0, 0, 0)
}
/// Grants a subset of this handle's rights to another live process.
pub fn shm_grant(target_pid: u64, handle: u64, rights: u64) -> i64 {
    if rights & !(SHM_RIGHT_READ | SHM_RIGHT_WRITE | SHM_RIGHT_GRANT) != 0
        || rights & SHM_RIGHT_READ == 0 { return -22; }
    syscall4(22, target_pid, handle, rights, 0)
}
/// Maps a handle at a kernel-selected address and returns its rounded size.
pub fn shm_map(handle: u64, base: &mut u64, mapped_size: &mut u64) -> i64 {
    syscall4(23, handle, base as *mut u64 as u64, mapped_size as *mut u64 as u64, 0)
}
pub fn shm_unmap(handle: u64) -> i64 { syscall4(24, handle, 0, 0, 0) }
pub fn shm_close(handle: u64) -> i64 { syscall4(25, handle, 0, 0, 0) }
pub fn shm_revoke(handle: u64) -> i64 { syscall4(26, handle, 0, 0, 0) }

/// Terminates the current process. The kernel's exit syscall does not return.
pub fn exit(status: i64) -> ! {
    let _ = syscall4(0, status as u64, 0, 0, 0);
    loop {
        unsafe { asm!("ud2", options(noreturn, nostack)); }
    }
}

#[alloc_error_handler]
fn allocation_error(_layout: Layout) -> ! {
    exit(12);
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    let _ = write_all(STDERR, b"shinu: user process panic\n");
    exit(101);
}
