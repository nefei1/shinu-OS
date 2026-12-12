use alloc::vec::Vec;

use crate::{
    fat32::Fat32Error,
    scheduler::{self, ProcessId, SchedulerError},
    vfs::{self, VfsError},
};

pub const MAX_EXECUTABLE_FILE_SIZE: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessError {
    InvalidPath,
    NameTooLong,
    InvalidArguments,
    TooManyArguments,
    NotUserTask,
    PermissionDenied,
    NotFound,
    IsDirectory,
    ExecutableTooLarge,
    InvalidExecutable,
    OutOfMemory,
    Io,
    Vfs(VfsError),
    Scheduler(SchedulerError),
}

fn map_vfs_error(error: VfsError) -> ProcessError {
    match error {
        VfsError::Fat32(Fat32Error::NotFound) => ProcessError::NotFound,
        VfsError::Fat32(Fat32Error::InvalidPath) => ProcessError::InvalidPath,
        VfsError::Fat32(Fat32Error::IsDirectory) => ProcessError::IsDirectory,
        VfsError::Fat32(Fat32Error::FileTooLarge) => ProcessError::ExecutableTooLarge,
        VfsError::PermissionDenied => ProcessError::PermissionDenied,
        other => ProcessError::Vfs(other),
    }
}

/// Loads a static ELF64 file from VFS and starts it as a direct child of the caller.
///
/// The caller must have copied the path and every argument into kernel-owned memory.
/// No user pointer or parent VFS descriptor is retained after this function returns.
pub fn spawn(path: &[u8], argv: &[&[u8]]) -> Result<ProcessId, ProcessError> {
    spawn_with_stdio(path, argv, crate::pipe_abi::NO_PIPE_DESCRIPTOR, crate::pipe_abi::NO_PIPE_DESCRIPTOR)
}

/// Loads and starts a child with optional pipe-backed standard streams. A
/// descriptor sentinel preserves the existing TTY/console binding.
pub fn spawn_with_stdio(
    path: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
) -> Result<ProcessId, ProcessError> {
    if scheduler::current_user_task_id().is_none() {
        return Err(ProcessError::NotUserTask);
    }
    if path.is_empty() || path.len() > 255 || path.contains(&0) {
        return Err(ProcessError::InvalidPath);
    }
    if argv.is_empty() || argv[0].is_empty() {
        return Err(ProcessError::InvalidArguments);
    }
    if argv.len() > scheduler::MAX_PROCESS_ARGUMENTS {
        return Err(ProcessError::TooManyArguments);
    }

    let mut argument_bytes = 0usize;
    for argument in argv {
        if argument.contains(&0) {
            return Err(ProcessError::InvalidArguments);
        }
        if argument.len() > scheduler::MAX_PROCESS_ARGUMENT_LENGTH {
            return Err(ProcessError::TooManyArguments);
        }
        argument_bytes = argument_bytes
            .checked_add(argument.len())
            .and_then(|size| size.checked_add(1))
            .ok_or(ProcessError::TooManyArguments)?;
        if argument_bytes > scheduler::MAX_PROCESS_ARGUMENT_BYTES {
            return Err(ProcessError::TooManyArguments);
        }
    }

    let mut resolved_path = [0u8; scheduler::MAX_PROCESS_ARGUMENT_LENGTH + 1];
    let resolved_length = scheduler::resolve_current_path(path, &mut resolved_path)
        .map_err(|error| match error {
            scheduler::CwdError::NotUserTask => ProcessError::NotUserTask,
            scheduler::CwdError::NameTooLong => ProcessError::NameTooLong,
            scheduler::CwdError::InvalidPath
            | scheduler::CwdError::NotDirectory
            | scheduler::CwdError::Vfs(_) 
            | scheduler::CwdError::BufferTooSmall => ProcessError::InvalidPath,
        })?;

    // VFS I/O and allocations happen before the scheduler publishes a task.
    let mut file = vfs::open(&resolved_path[..resolved_length]).map_err(map_vfs_error)?;
    let file_size = usize::try_from(file.size())
        .map_err(|_| ProcessError::ExecutableTooLarge)?;
    if file_size < 64 {
        return Err(ProcessError::InvalidExecutable);
    }
    if file_size > MAX_EXECUTABLE_FILE_SIZE {
        return Err(ProcessError::ExecutableTooLarge);
    }

    let mut image = Vec::new();
    image
        .try_reserve_exact(file_size)
        .map_err(|_| ProcessError::OutOfMemory)?;
    image.resize(file_size, 0);

    let mut offset = 0usize;
    while offset < image.len() {
        let remaining = &mut image[offset..];
        match vfs::read(&mut file, remaining) {
            Ok(0) => return Err(ProcessError::Io),
            Ok(read) if read <= remaining.len() => offset += read,
            Ok(_) | Err(_) => return Err(ProcessError::Io),
        }
    }
    drop(file);

    scheduler::spawn_child_elf_with_stdio(&image, argv, stdin_read_fd, stdout_write_fd)
        .map_err(ProcessError::Scheduler)
}
