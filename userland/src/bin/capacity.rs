#![no_std]
#![no_main]

use shinu_userland::{spawn, spawn_with_options, wait, write_all, STDERR, STDOUT};

const MAX_CHILDREN: usize = 8;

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
        let process_id = spawn(b"/bin/test.elf", &arguments);
        if process_id > 0 {
            process_ids[child_count] = process_id as u64;
            child_count += 1;
            continue;
        }
        if process_id == -11 {
            capacity_reached = true;
            break;
        }
        write_debug_i64(b"capacity: spawn errno=", process_id);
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
            write_debug_i64(b"capacity: child pid=", *process_id as i64);
            write_debug_i64(b"capacity: wait result=", result);
            write_debug_i64(b"capacity: child status=", status);
            let _ = write_all(STDERR, b"capacity: child wait/status mismatch\n");
            return 92;
        }
    }

    let _ = write_all(STDOUT, b"SHINU_USERLAND_CAPACITY_LIMIT_OK\n");

    let mut option_process_ids = [0u64; MAX_CHILDREN];
    let mut option_child_count = 0usize;
    let mut option_capacity_reached = false;

    for _ in 0..MAX_CHILDREN {
        let process_id = spawn_with_options(
            b"/bin/test.elf",
            &arguments,
            None,
            None,
            true,
        );
        if process_id > 0 {
            option_process_ids[option_child_count] = process_id as u64;
            option_child_count += 1;
            continue;
        }
        if process_id == -11 {
            option_capacity_reached = true;
            break;
        }
        write_debug_i64(b"capacity: spawn-options errno=", process_id);
        return 93;
    }

    if !option_capacity_reached || option_child_count == 0 {
        let _ = write_all(STDERR, b"capacity: spawn-options task limit was not reached\n");
        return 94;
    }

    for process_id in &option_process_ids[..option_child_count] {
        let mut status = 0i64;
        let result = wait(*process_id, &mut status);
        if result != 0 || status != 23 {
            write_debug_i64(b"capacity: spawn-options child pid=", *process_id as i64);
            write_debug_i64(b"capacity: spawn-options wait result=", result);
            write_debug_i64(b"capacity: spawn-options child status=", status);
            let _ = write_all(STDERR, b"capacity: spawn-options child wait/status mismatch\n");
            return 95;
        }
    }

    let _ = write_all(STDOUT, b"SHINU_USERLAND_CAPACITY_OPTIONS_LIMIT_OK\n");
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
