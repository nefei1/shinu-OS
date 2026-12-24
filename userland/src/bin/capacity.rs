#![no_std]
#![no_main]

use shinu_userland::{
    spawn, spawn_with_options, wait, wait_any, wait_nonblocking, write_all, WAIT_ANY_CHILD, STDERR,
    STDOUT,
};

const MAX_CHILDREN: usize = 32;

fn argument_equals(argument: *const u8, expected: &[u8]) -> bool {
    if argument.is_null() {
        return false;
    }
    for (index, byte) in expected.iter().enumerate() {
        if unsafe { *argument.add(index) } != *byte {
            return false;
        }
    }
    unsafe { *argument.add(expected.len()) == 0 }
}

fn parse_pid_argument(argument: *const u8) -> Option<u64> {
    if argument.is_null() {
        return None;
    }
    let mut value = 0u64;
    let mut digits = 0usize;
    loop {
        let byte = unsafe { *argument.add(digits) };
        if byte == 0 {
            break;
        }
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
        digits += 1;
        if digits > 20 {
            return None;
        }
    }
    (digits != 0 && value != 0 && value <= i64::MAX as u64).then_some(value)
}

fn capacity_hold_child(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_allow(parent_pid) != 0 {
        return 241;
    }
    let mut message = [0u8; 16];
    let mut sender = 0u64;
    let length = shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0);
    if length != 7 || sender != parent_pid || &message[..7] != b"release" {
        write_debug_i64(b"capacity: child release length=", length);
        write_debug_i64(b"capacity: child release sender=", sender as i64);
        return 242;
    }
    23
}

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

    let _ = write_all(STDERR, b"capacity: release messages sent\n");

    // Reap the whole batch with nonblocking waits. A blocking wait on the first
    // child can strand the parent when a large sibling batch exits across CPUs
    // before/while the parent parks; polling all children also keeps progress
    // independent of completion order.
    let mut pending = [false; MAX_CHILDREN];
    for index in 0..process_ids.len() {
        pending[index] = true;
    }
    let mut remaining = process_ids.len();
    let mut reaped_count = 0usize;
    let mut wait_any_calls = 0usize;
    let mut wait_calls = 0usize;
    for _ in 0..5_000 {
        let mut progress = false;
        for (index, process_id) in process_ids.iter().enumerate() {
            if !pending[index] {
                continue;
            }
            let mut status = 0i64;
            wait_calls += 1;
            if wait_calls <= 64 {
                write_debug_i64(b"capacity: wait begin index=", index as i64);
            }
            let result = wait_nonblocking(*process_id, &mut status);
            if wait_calls <= 64 {
                write_debug_i64(b"capacity: wait end result=", result);
            }
            if result == 0 {
                if status != 23 {
                    write_debug_i64(b"capacity: child pid=", *process_id as i64);
                    write_debug_i64(b"capacity: child status=", status);
                    return false;
                }
                pending[index] = false;
                remaining -= 1;
                reaped_count += 1;
                progress = true;
                if reaped_count % 8 == 0 || remaining == 0 {
                    write_debug_i64(b"capacity: children reaped=", reaped_count as i64);
                }
            } else if result != -11 {
                write_debug_i64(b"capacity: child pid=", *process_id as i64);
                write_debug_i64(b"capacity: wait result=", result);
                return false;
            }
        }
        if remaining == 0 {
            return true;
        }
        if !progress {
            wait_any_calls += 1;
            if wait_any_calls <= 4 {
                write_debug_i64(b"capacity: wait-any call=", wait_any_calls as i64);
            }
            let ready = wait_any(WAIT_ANY_CHILD, None);
            if wait_any_calls <= 4 {
                write_debug_i64(b"capacity: wait-any ready=", ready);
            }
            if ready < 0 || (ready as u64 & WAIT_ANY_CHILD) == 0 {
                write_debug_i64(b"capacity: wait-any result=", ready);
                return false;
            }
        }
    }

    for (index, process_id) in process_ids.iter().enumerate() {
        if pending[index] {
            write_debug_i64(b"capacity: wait timed out pid=", *process_id as i64);
            break;
        }
    }
    false
}

fn run_capacity_probe(parent_argument: &[u8; 21], with_options: bool) -> bool {
    let arguments = [
        b"capacity.elf\0".as_ptr(),
        b"capacity-hold\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let mut process_ids = [0u64; MAX_CHILDREN];
    let mut child_count = 0usize;
    let mut capacity_reached = false;

    for _ in 0..MAX_CHILDREN {
        let process_id = if with_options {
            spawn_with_options(
                b"/bin/capacity.elf",
                &arguments,
                None,
                None,
                true,
            )
        } else {
            spawn(b"/bin/capacity.elf", &arguments)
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
    write_debug_i64(b"capacity: task limit reached children=", child_count as i64);
    release_and_wait(&process_ids[..child_count])
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(argc: usize, argv: *const *const u8) -> i64 {
    if argc == 3 && !argv.is_null() {
        let arguments = unsafe { core::slice::from_raw_parts(argv, argc) };
        if argument_equals(arguments[1], b"capacity-hold") {
            let Some(parent_pid) = parse_pid_argument(arguments[2]) else {
                return 240;
            };
            return capacity_hold_child(parent_pid);
        }
        return 90;
    }
    if argc != 1 || argv.is_null() {
        let _ = write_all(STDERR, b"capacity: invalid argc/argv\n");
        return 90;
    }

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

    if shinu_userland::chdir(b"/") != 0 {
        let _ = write_all(STDERR, b"capacity: could not set CWD for slot-reuse probe\n");
        return 95;
    }
    // Use a minimal child for the slot-reuse probe. Re-running the full
    // integration test here would spawn another large process tree while this
    // capacity parent is still alive, conflating slot reuse with nested load.
    let argv0 = b"test.elf\0";
    let argv1 = b"pipe-exit-23\0";
    let arguments = [argv0.as_ptr(), argv1.as_ptr()];
    let reused = spawn_with_options(b"/bin/test.elf", &arguments, None, None, true);
    if reused <= 0 {
        let _ = write_all(STDERR, b"capacity: task slot was not reusable after wait\n");
        return 96;
    }
    let mut reused_status = 0i64;
    if wait(reused as u64, &mut reused_status) != 0 || reused_status != 23 {
        write_debug_i64(b"capacity: reused child status=", reused_status);
        let _ = write_all(STDERR, b"capacity: reused task slot status mismatch\n");
        return 97;
    }
    let _ = write_all(STDOUT, b"SHINU_USERLAND_CAPACITY_SLOT_REUSE_OK\n");

    0
}
