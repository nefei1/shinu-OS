#![no_std]
#![no_main]

use shinu_userland::{spawn, wait, write_all, STDERR, STDOUT};

const MAX_CHILDREN: usize = 8;

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(_argc: usize, _argv: *const *const u8) -> i64 {
    let argv0 = b"test\0";
    let argv1 = b"hello world\0";
    let argv2 = b"42\0";
    let arguments = [argv0.as_ptr(), argv1.as_ptr(), argv2.as_ptr()];
    let mut process_ids = [0u64; MAX_CHILDREN];
    let mut child_count = 0usize;
    let mut capacity_reached = false;

    for _ in 0..MAX_CHILDREN {
        let process_id = spawn(b"/BIN/TEST.ELF", &arguments);
        if process_id > 0 {
            process_ids[child_count] = process_id as u64;
            child_count += 1;
            continue;
        }
        if process_id == -11 {
            capacity_reached = true;
            break;
        }
        let _ = write_all(STDERR, b"capacity: spawn failed for an unexpected reason\n");
        return 90;
    }

    if !capacity_reached || child_count == 0 {
        let _ = write_all(STDERR, b"capacity: task limit was not reached\n");
        return 91;
    }

    for process_id in &process_ids[..child_count] {
        let mut status = 0i64;
        let result = wait(*process_id, &mut status);
        if result != 0 || status != 23 {
            let _ = write_all(STDERR, b"capacity: child wait/status mismatch\n");
            return 92;
        }
    }

    let _ = write_all(STDOUT, b"SHINU_USERLAND_CAPACITY_LIMIT_OK\n");
    0
}
