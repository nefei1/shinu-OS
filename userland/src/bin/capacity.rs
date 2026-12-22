#![no_std]
#![no_main]

use shinu_userland::{spawn, spawn_with_options, wait, write_all, STDERR, STDOUT};

const MAX_CHILDREN: usize = 32;

fn write_debug_i64(label: &[u8], value: i64) {
    let mut buffer = [0u8; 64];
    let mut length = 0usize;
    for byte in label {
        if length == buffer.len() { break; }
        buffer[length] = *byte;
        length += 1;
    }
    let mut magnitude = value.unsigned_abs();
    if value < 0 && length < buffer.len() {
        buffer[length] = b'-';
        length += 1;
    }
    let mut reverse = [0u8; 20];
    let mut digits = 0usize;
    loop {
        reverse[digits] = b'0' + (magnitude % 10) as u8;
        digits += 1;
        magnitude /= 10;
        if magnitude == 0 { break; }
    }
    for index in 0..digits {
        if length == buffer.len() { break; }
        buffer[length] = reverse[digits - index - 1];
        length += 1;
    }
    if length < buffer.len() {
        buffer[length] = b'\n';
        length += 1;
    }
    let _ = write_all(STDERR, &buffer[..length]);
}

fn write_pid_argument(process_id: u64, output: &mut [u8; 21]) {
    let mut value = process_id;
    let mut reverse = [0u8; 20];
    let mut length = 0usize;
    loop {
        reverse[length] = b'0' + (value % 10) as u8;
        length += 1;
        value /= 10;
        if value == 0 { break; }
    }
    for index in 0..length {
        output[index] = reverse[length - index - 1];
    }
    output[length] = 0;
}

fn release_and_wait(process_ids: &[u64]) -> bool {
    for process_id in process_ids {
        let mut delivered = false;
        for _ in 0..5_000 {
            let result = shinu_userland::ipc_send(*process_id, b"release");
            if result == 7 {
                delivered = true;
                break;
            }
            if result == -3 {
                write_debug_i64(b"capacity: child disappeared pid=", *process_id as i64);
                return false;
            }
            if shinu_userland::sleep_millis(1) < 0 {
                return false;
            }
        }
        if !delivered {
            write_debug_i64(b"capacity: release timed out pid=", *process_id as i64);
            return false;
        }
    }

    for process_id in process_ids {
        let mut status = 0i64;
        let result = wait(*process_id, &mut status);
        if result != 0 || status != 23 {
            write_debug_i64(b"capacity: child pid=", *process_id as i64);
            write_debug_i64(b"capacity: wait result=", result);
            write_debug_i64(b"capacity: child status=", status);
            return false;
        }
    }
    true
}

fn run_capacity_probe(parent_argument: &[u8; 21], with_options: bool) -> bool {
    let arguments = [
        b"test.elf\0".as_ptr(),
        b"capacity-hold\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let mut process_ids = [0u64; MAX_CHILDREN];
    let mut child_count = 0usize;
    let mut capacity_reached = false;

    for _ in 0..MAX_CHILDREN {
        let process_id = if with_options {
            spawn_with_options(
                b"/bin/test.elf",
                &arguments,
                None,
                None,
                true,
            )
        } else {
            spawn(b"/bin/test.elf", &arguments)
        };
        if process_id > 0 {
            process_ids[child_count] = process_id as u64;
            child_count += 1;
            continue;
        }
        if process_id == -11 {
            capacity_reached = true;
            break;
        }
        if with_options {
            write_debug_i64(b"capacity: spawn-options errno=", process_id);
        } else {
            write_debug_i64(b"capacity: spawn errno=", process_id);
        }
        let _ = release_and_wait(&process_ids[..child_count]);
        return false;
    }

    if !capacity_reached || child_count == 0 {
        let _ = write_all(STDERR, b"capacity: task limit was not reached\n");
        let _ = release_and_wait(&process_ids[..child_count]);
        return false;
    }
    release_and_wait(&process_ids[..child_count])
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(_argc: usize, _argv: *const *const u8) -> i64 {
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 {
        let _ = write_all(STDERR, b"capacity: invalid process id\n");
        return 90;
    }
    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);

    if !run_capacity_probe(&parent_argument, false) {
        return 91;
    }
    let _ = write_all(STDOUT, b"SHINU_USERLAND_CAPACITY_LIMIT_OK\n");

    if !run_capacity_probe(&parent_argument, true) {
        return 94;
    }
    let _ = write_all(STDOUT, b"SHINU_USERLAND_CAPACITY_OPTIONS_LIMIT_OK\n");

    let argv0 = b"test.elf\0";
    let argv1 = b"hello world\0";
    let argv2 = b"42\0";
    let arguments = [argv0.as_ptr(), argv1.as_ptr(), argv2.as_ptr()];
    let reused = spawn_with_options(b"/bin/test.elf", &arguments, None, None, true);
    if reused <= 0 {
        let _ = write_all(STDERR, b"capacity: task slot was not reusable after wait\n");
        return 96;
    }
    let mut reused_status = 0i64;
    if wait(reused as u64, &mut reused_status) != 0 || reused_status != 23 {
        let _ = write_all(STDERR, b"capacity: reused task slot status mismatch\n");
        return 97;
    }
    let _ = write_all(STDOUT, b"SHINU_USERLAND_CAPACITY_SLOT_REUSE_OK\n");

    0
}
