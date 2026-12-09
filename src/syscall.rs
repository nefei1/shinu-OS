use core::sync::atomic::{AtomicU64, Ordering};

use crate::{paging, scheduler, serial_write, tty};

const SYSCALL_EXIT: u64 = 0;
const SYSCALL_WRITE: u64 = 1;
const SYSCALL_OPEN: u64 = 2;
const SYSCALL_READ: u64 = 3;
const SYSCALL_CLOSE: u64 = 4;
const SYSCALL_FILE_WRITE: u64 = 5;
const MAX_WRITE_LENGTH: u64 = 256;
const MAX_PATH_LENGTH: u64 = 255;
const MAX_READ_LENGTH: u64 = 256;
const MAX_FILE_WRITE_LENGTH: u64 = 256;
const ERROR_INVALID_ARGUMENT: u64 = (-22i64) as u64;
const ERROR_BAD_ADDRESS: u64 = (-14i64) as u64;
const ERROR_BAD_FILE_DESCRIPTOR: u64 = (-9i64) as u64;
const ERROR_TOO_MANY_FILES: u64 = (-24i64) as u64;
const ERROR_PERMISSION_DENIED: u64 = (-13i64) as u64;
const ERROR_FILE_EXISTS: u64 = (-17i64) as u64;
const ERROR_NO_SPACE: u64 = (-28i64) as u64;
const ERROR_IO: u64 = (-5i64) as u64;
const ERROR_NOT_PERMITTED: u64 = (-1i64) as u64;
const ERROR_NOT_IMPLEMENTED: u64 = (-38i64) as u64;
const ERROR_NO_DEVICE: u64 = (-19i64) as u64;
const ERROR_BUSY: u64 = (-16i64) as u64;

static USER_WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
static USER_WRITE_CALLS: AtomicU64 = AtomicU64::new(0);

/// Handles the initial Shinu syscall ABI: write(buffer, length) and exit(status).
///
/// Register ABI: RAX = syscall number, RDI = first argument, RSI = second
/// argument. RAX receives the return value. The interrupt frame is placed on
/// the current task's kernel stack through TSS.RSP0 during a CPL3 transition.
pub extern "C" fn dispatch(frame: *const u64) {
    if frame.is_null() {
        return;
    }
    let frame = frame as *mut u64;

    // r15..rax, vector, error, RIP, CS, RFLAGS, RSP, SS.
    let code_segment = unsafe { frame.add(18).read_volatile() };
    if code_segment & 0x3 != 0x3 {
        unsafe {
            frame.add(14).write_volatile(ERROR_INVALID_ARGUMENT);
        }
        return;
    }

    let number = unsafe { frame.add(14).read_volatile() };
    let first_argument = unsafe { frame.add(9).read_volatile() };
    let second_argument = unsafe { frame.add(10).read_volatile() };
    let third_argument = unsafe { frame.add(11).read_volatile() };

    match number {
        SYSCALL_EXIT => scheduler::exit_current_with_code(first_argument as i64),
        SYSCALL_WRITE => {
            let result = write_user_buffer(first_argument, second_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_OPEN => {
            let result = open_user_file(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_READ => {
            let result = read_user_descriptor(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_CLOSE => {
            let result = close_user_file(first_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        SYSCALL_FILE_WRITE => {
            let result = write_user_descriptor(first_argument, second_argument, third_argument);
            unsafe {
                frame.add(14).write_volatile(result);
            }
        }
        _ => unsafe {
            frame.add(14).write_volatile(ERROR_NOT_IMPLEMENTED);
        },
    }
}

fn map_user_file_error(error: scheduler::UserFileError) -> u64 {
    match error {
        scheduler::UserFileError::NotUserTask => ERROR_NOT_PERMITTED,
        scheduler::UserFileError::InvalidDescriptor => ERROR_BAD_FILE_DESCRIPTOR,
        scheduler::UserFileError::DescriptorTableFull => ERROR_TOO_MANY_FILES,
        scheduler::UserFileError::InvalidFlags => ERROR_INVALID_ARGUMENT,
        scheduler::UserFileError::PermissionDenied => ERROR_PERMISSION_DENIED,
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(crate::fat32::Fat32Error::NotFound)) => {
            (-2i64) as u64
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(crate::fat32::Fat32Error::AlreadyExists)) => {
            ERROR_FILE_EXISTS
        }
        scheduler::UserFileError::Vfs(crate::vfs::VfsError::Fat32(crate::fat32::Fat32Error::NoSpace)) => {
            ERROR_NO_SPACE
        }
        scheduler::UserFileError::Vfs(_) => ERROR_IO,
    }
}

fn open_user_file(address: u64, raw_length: u64, flags: u64) -> u64 {
    if raw_length == 0 || raw_length > MAX_PATH_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    let length = raw_length as usize;
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let path = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    if path.contains(&0) {
        return ERROR_INVALID_ARGUMENT;
    }
    scheduler::open_user_file(path, flags).unwrap_or_else(map_user_file_error)
}

fn read_user_descriptor(descriptor: u64, address: u64, raw_length: u64) -> u64 {
    if raw_length > MAX_READ_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    // Standard output and error are never readable, including zero-byte reads.
    if descriptor == 1 || descriptor == 2 {
        return ERROR_BAD_FILE_DESCRIPTOR;
    }
    let length = raw_length as usize;
    if length == 0 {
        return 0;
    }
    // Validate the complete destination before either TTY blocking or VFS I/O.
    if !paging::current_user_range_writable(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let output = unsafe { core::slice::from_raw_parts_mut(address as *mut u8, length) };
    match descriptor {
        0 => tty::read(output).map_or_else(map_tty_error, |read| read as u64),
        1 | 2 => ERROR_BAD_FILE_DESCRIPTOR,
        _ => match scheduler::read_user_file(descriptor, output) {
            Ok(read) => read as u64,
            Err(error) => map_user_file_error(error),
        },
    }
}

fn map_tty_error(error: tty::TtyError) -> u64 {
    match error {
        tty::TtyError::DeviceUnavailable => ERROR_NO_DEVICE,
        tty::TtyError::ReaderBusy => ERROR_BUSY,
        tty::TtyError::SchedulerUnavailable => ERROR_IO,
    }
}

fn write_user_descriptor(descriptor: u64, address: u64, raw_length: u64) -> u64 {
    if raw_length > MAX_FILE_WRITE_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    // stdin is read-only even when the requested write length is zero.
    if descriptor == 0 {
        return ERROR_BAD_FILE_DESCRIPTOR;
    }
    let length = raw_length as usize;
    if length == 0 {
        return 0;
    }
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    let input = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    match descriptor {
        1 | 2 => {
            serial_write(input);
            length as u64
        }
        _ => match scheduler::write_user_file(descriptor, input) {
            Ok(written) => written as u64,
            Err(error) => map_user_file_error(error),
        },
    }
}

fn close_user_file(descriptor: u64) -> u64 {
    if descriptor < 3 {
        return ERROR_BAD_FILE_DESCRIPTOR;
    }
    scheduler::close_user_file(descriptor)
        .map_or_else(map_user_file_error, |_| 0)
}

fn write_user_buffer(address: u64, raw_length: u64) -> u64 {
    if raw_length > MAX_WRITE_LENGTH {
        return ERROR_INVALID_ARGUMENT;
    }
    let length = raw_length as usize;
    if length == 0 {
        return 0;
    }
    if !paging::current_user_range_accessible(address, length) {
        return ERROR_BAD_ADDRESS;
    }

    // The bounded page-table check proves the complete buffer is user-mapped.
    // Supervisor reads are permitted for U/S user pages in the active address space.
    let bytes = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    serial_write(bytes);
    USER_WRITE_BYTES.fetch_add(length as u64, Ordering::Relaxed);
    USER_WRITE_CALLS.fetch_add(1, Ordering::Release);
    length as u64
}

pub fn user_write_bytes() -> u64 {
    USER_WRITE_BYTES.load(Ordering::Acquire)
}

pub fn user_write_calls() -> u64 {
    USER_WRITE_CALLS.load(Ordering::Acquire)
}
