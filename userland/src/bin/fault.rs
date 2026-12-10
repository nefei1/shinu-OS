#![no_std]
#![no_main]

use core::arch::asm;
use shinu_userland::{write_all, STDOUT};

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(_argc: usize, _argv: *const *const u8) -> i64 {
    let _ = write_all(STDOUT, b"SHINU_USER_SHELL_FAULT_FIXTURE_READY\n");
    unsafe {
        asm!("ud2", options(noreturn, nostack));
    }
}
