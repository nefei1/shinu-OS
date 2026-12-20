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
        VfsError::Fat32(Fat32Error::NotFound) | VfsError::Jfs(crate::jfs::Error::NotFound) => {
            ProcessError::NotFound
        }
        VfsError::Fat32(Fat32Error::InvalidPath)
        | VfsError::Jfs(crate::jfs::Error::InvalidPath | crate::jfs::Error::NotDirectory) => {
            ProcessError::InvalidPath
        }
        VfsError::Fat32(Fat32Error::IsDirectory)
        | VfsError::Jfs(crate::jfs::Error::IsDirectory) => ProcessError::IsDirectory,
        VfsError::Fat32(Fat32Error::FileTooLarge)
        | VfsError::Jfs(crate::jfs::Error::FileTooLarge) => ProcessError::ExecutableTooLarge,
        VfsError::PermissionDenied => ProcessError::PermissionDenied,
        other => ProcessError::Vfs(other),
    }
}

pub fn spawn_with_options(
    path: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stdin_at_eof: bool,
) -> Result<ProcessId, ProcessError> {
    spawn_with_options_internal(
        path,
        argv,
        stdin_read_fd,
        stdout_write_fd,
        crate::pipe_abi::NO_PIPE_DESCRIPTOR,
        stdin_at_eof,
        false,
        false,
        false,
    )
}

/// Starts one direct child with the exclusive graphical display-service capability.
pub fn spawn_display_service_with_options(
    path: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stdin_at_eof: bool,
) -> Result<ProcessId, ProcessError> {
    spawn_with_options_internal(
        path,
        argv,
        stdin_read_fd,
        stdout_write_fd,
        crate::pipe_abi::NO_PIPE_DESCRIPTOR,
        stdin_at_eof,
        false,
        false,
        true,
    )
}

/// Version-2 launch with explicit stderr and opt-in standard-stream inheritance.
pub fn spawn_with_options_v2(
    path: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stderr_write_fd: u64,
    stdin_at_eof: bool,
    inherit_stdio: bool,
    take_input_focus: bool,
) -> Result<ProcessId, ProcessError> {
    spawn_with_options_internal(
        path,
        argv,
        stdin_read_fd,
        stdout_write_fd,
        stderr_write_fd,
        stdin_at_eof,
        inherit_stdio,
        take_input_focus,
        false,
    )
}

fn spawn_with_options_internal(
    path: &[u8],
    argv: &[&[u8]],
    stdin_read_fd: u64,
    stdout_write_fd: u64,
    stderr_write_fd: u64,
    stdin_at_eof: bool,
    inherit_stdio: bool,
    take_input_focus: bool,
    display_service: bool,
) -> Result<ProcessId, ProcessError> {
    if scheduler::current_user_task_id().is_none() {
        return Err(ProcessError::NotUserTask);
    }
    if path.is_empty() || path.len() > 255 || path.contains(&0) {
        return Err(ProcessError::InvalidPath);
    }
    if argv.is_empty()
        || argv[0].is_empty()
        || (stdin_at_eof && stdin_read_fd != crate::pipe_abi::NO_PIPE_DESCRIPTOR)
    {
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
    let resolved_length =
        scheduler::resolve_current_path(path, &mut resolved_path).map_err(|error| match error {
            scheduler::CwdError::NotUserTask => ProcessError::NotUserTask,
            scheduler::CwdError::NameTooLong => ProcessError::NameTooLong,
            scheduler::CwdError::InvalidPath
            | scheduler::CwdError::NotDirectory
            | scheduler::CwdError::Vfs(_)
            | scheduler::CwdError::BufferTooSmall => ProcessError::InvalidPath,
        })?;

    // VFS I/O and allocations happen before the scheduler publishes a task.
    let mut file = vfs::open(&resolved_path[..resolved_length]).map_err(map_vfs_error)?;
    let file_size = usize::try_from(file.size()).map_err(|_| ProcessError::ExecutableTooLarge)?;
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

    if display_service && take_input_focus {
        return Err(ProcessError::InvalidArguments);
    }

    let spawned = if display_service {
        scheduler::spawn_child_elf_as_display_service(
            &image,
            argv,
            stdin_read_fd,
            stdout_write_fd,
            stdin_at_eof,
        )
    } else {
        scheduler::spawn_child_elf_with_options_v2(
            &image,
            argv,
            stdin_read_fd,
            stdout_write_fd,
            stderr_write_fd,
            stdin_at_eof,
            inherit_stdio,
            take_input_focus,
        )
    };
    spawned.map_err(ProcessError::Scheduler)
}
