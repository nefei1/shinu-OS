#![no_std]

use core::arch::{asm, global_asm};
use core::panic::PanicInfo;

global_asm!(
    r#"
    .section .text._start,"ax"
    .global _start
    .type _start,@function
_start:
    xor rbp, rbp
    mov rdi, qword ptr [rsp]
    lea rsi, [rsp + 8]
    and rsp, -16
    call shinu_main
    mov rdi, rax
    xor rax, rax
    int 0x80
    ud2
    "#
);

pub const STDIN: u64 = 0;
pub const STDOUT: u64 = 1;
pub const STDERR: u64 = 2;
pub const OPEN_READ: u64 = 1;
pub const MAX_SYSCALL_IO: usize = 256;
pub const MAX_PATH_LENGTH: usize = 255;
pub const MAX_ARGUMENTS: usize = 16;
pub const MAX_ARGUMENT_LENGTH: usize = 255;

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

/// Opens a VFS path using the kernel's existing open flags.
pub fn open(path: &[u8], flags: u64) -> i64 {
    if path.is_empty() || path.len() > MAX_PATH_LENGTH || path.contains(&0) {
        return -22;
    }
    syscall4(2, path.as_ptr() as u64, path.len() as u64, flags, 0)
}

/// Closes a process-owned descriptor (3–6).
pub fn close(descriptor: u64) -> i64 {
    syscall4(4, descriptor, 0, 0, 0)
}

/// Starts a direct child. Every argv pointer must refer to a readable,
/// NUL-terminated string that remains valid for the duration of this call.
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

/// Waits for one direct child and stores its signed exit status on success.
pub fn wait(process_id: u64, status: &mut i64) -> i64 {
    syscall4(7, process_id, status as *mut i64 as u64, 0, 0)
}

/// Returns the current process ID, or a negative errno value.
pub fn getpid() -> i64 {
    syscall4(8, 0, 0, 0, 0)
}

/// Terminates the current process. The kernel's exit syscall does not return.
pub fn exit(status: i64) -> ! {
    let _ = syscall4(0, status as u64, 0, 0, 0);
    loop {
        unsafe { asm!("ud2", options(noreturn, nostack)); }
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo<'_>) -> ! {
    let _ = write_all(STDERR, b"shinu: user process panic\n");
    exit(101);
}
