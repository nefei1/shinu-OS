#![no_std]
#![no_main]

use core::{arch::asm, slice};

use shinu_userland::{write_all, STDERR, STDOUT};

/// Issues a raw syscall so the kernel, rather than the safe runtime wrapper,
/// validates the deliberately unmapped user address.
fn raw_syscall4(number: u64, first: u64, second: u64, third: u64, fourth: u64) -> i64 {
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

fn raw_syscall(number: u64, first: u64, second: u64) -> i64 {
    raw_syscall4(number, first, second, 0, 0)
}


fn write_pid_argument(process_id: u64, output: &mut [u8; 21]) {
    let mut value = process_id;
    let mut reverse = [0u8; 20];
    let mut length = 0usize;
    loop {
        reverse[length] = b'0' + (value % 10) as u8;
        length += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for index in 0..length {
        output[index] = reverse[length - index - 1];
    }
    output[length] = 0;
}

fn parse_pid_argument(pointer: *const u8) -> Option<u64> {
    if pointer.is_null() {
        return None;
    }
    let mut value = 0u64;
    for index in 0..20usize {
        let byte = unsafe { pointer.add(index).read() };
        if byte == 0 {
            return (index != 0).then_some(value);
        }
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
    }
    None
}

fn ipc_hold_process(parent_pid: u64) -> i64 {
    let mut message = [0u8; 16];
    let mut sender = 0u64;
    let length = shinu_userland::ipc_receive(&mut message, Some(&mut sender), 0);
    if length != 7 || sender != parent_pid || &message[..7] != b"release" {
        return 110;
    }
    0
}

fn ipc_sender_process(parent_pid: u64) -> i64 {
    let mut empty = [0u8; 8];
    if shinu_userland::ipc_receive(
        &mut empty,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return 120;
    }
    if shinu_userland::ipc_send(parent_pid, b"sender-exited") != 13 {
        return 121;
    }
    0
}

fn ipc_server_process(parent_pid: u64) -> i64 {
    let mut scratch = [0u8; 8];
    if shinu_userland::ipc_receive(
        &mut scratch,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return 111;
    }

    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid, &mut parent_argument);
    let hold_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-hold\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let hold_pid = shinu_userland::spawn(b"/BIN/TEST.ELF", &hold_arguments);
    if hold_pid <= 0 {
        return 112;
    }

    let ready = (hold_pid as u64).to_le_bytes();
    if shinu_userland::ipc_send(parent_pid, &ready) != ready.len() as i64 {
        return 113;
    }

    let mut child_status = -1i64;
    if shinu_userland::wait(hold_pid as u64, &mut child_status) != 0 || child_status != 0 {
        return 114;
    }

    let mut expected = [0u8; 1];
    let mut sender = 0u64;
    for index in 0..16u8 {
        let received = shinu_userland::ipc_receive(&mut expected, Some(&mut sender), 0);
        if received != 1 || expected[0] != index || sender != parent_pid {
            return 115;
        }
    }

    if shinu_userland::ipc_send(parent_pid, b"queue-ok") != 8 {
        return 116;
    }
    0
}

fn ipc_tty_waiter_process(parent_pid: u64) -> i64 {
    if shinu_userland::ipc_send(parent_pid, b"tty-ready") != 9 {
        return 123;
    }
    let mut line = [0u8; 2];
    let length = shinu_userland::read(0, &mut line);
    if length != 2 || line != *b"x\n" {
        return 124;
    }
    0
}

fn run_ipc_message_self_test(parent_pid: u64, parent_argument: &[u8; 21]) -> bool {
    let server_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-server\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let server_pid = shinu_userland::spawn(b"/BIN/TEST.ELF", &server_arguments);
    if server_pid <= 0 {
        return false;
    }

    let mut ready = [0u8; 8];
    let mut sender = 0u64;
    let ready_address = ready.as_mut_ptr() as u64;
    if raw_syscall4(13, 0x0000_7FFF_FFFF_EFFF, 2, 0, 1) != -14
        || raw_syscall4(13, 0x1000, 8, 0, 1) != -14
        || raw_syscall4(13, 0xFFFF_8000_0000_0000, 8, 0, 1) != -14
        || raw_syscall4(13, u64::MAX - 1, 4, 0, 1) != -14
        || raw_syscall4(13, ready_address, 8, 0, 2) != -22
        || raw_syscall4(13, ready_address, 0, 0, 1) != -22
        || raw_syscall4(13, ready_address, 65, 0, 1) != -22
    {
        return false;
    }

    let mut too_small = [0u8; 1];
    if shinu_userland::ipc_receive(&mut too_small, None, 0) != -90 {
        return false;
    }
    if raw_syscall4(13, ready_address, 8, 0x1000, 0) != -14 {
        return false;
    }
    if shinu_userland::ipc_receive(&mut ready, Some(&mut sender), 0) != 8
        || sender != server_pid as u64
    {
        return false;
    }
    let hold_pid = u64::from_le_bytes(ready);
    if hold_pid == 0 || hold_pid == server_pid as u64 {
        return false;
    }
    if shinu_userland::ipc_receive(
        &mut ready,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return false;
    }

    if raw_syscall4(12, server_pid as u64, 0x1000, 1, 0) != -14
        || raw_syscall4(12, server_pid as u64, 0x0000_7FFF_FFFF_EFFF, 2, 0) != -14
        || raw_syscall4(12, server_pid as u64, 0xFFFF_8000_0000_0000, 1, 0) != -14
        || raw_syscall4(12, server_pid as u64, u64::MAX - 1, 4, 0) != -14
        || raw_syscall4(12, server_pid as u64, 0, 1, 0) != -14
        || shinu_userland::ipc_send(u64::MAX, b"x") != -3
        || shinu_userland::ipc_send(server_pid as u64, &[]) != -22
        || shinu_userland::ipc_send(server_pid as u64, &[0; 65]) != -22
    {
        return false;
    }

    for index in 0..16u8 {
        if shinu_userland::ipc_send(server_pid as u64, &[index]) != 1 {
            return false;
        }
    }
    if shinu_userland::ipc_send(server_pid as u64, b"overflow") != -11 {
        return false;
    }
    if shinu_userland::ipc_send(hold_pid, b"release") != 7 {
        return false;
    }

    let mut response = [0u8; 8];
    if shinu_userland::ipc_receive(&mut response, Some(&mut sender), 0) != 8
        || &response != b"queue-ok"
        || sender != server_pid as u64
    {
        return false;
    }
    if shinu_userland::ipc_receive(
        &mut response,
        None,
        shinu_userland::IPC_RECEIVE_NONBLOCK,
    ) != -11
    {
        return false;
    }

    let mut server_status = -1i64;
    if shinu_userland::wait(server_pid as u64, &mut server_status) != 0 || server_status != 0 {
        return false;
    }
    if shinu_userland::ipc_send(server_pid as u64, b"x") != -3
        || shinu_userland::ipc_send(hold_pid, b"x") != -3
    {
        return false;
    }

    let sender_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-sender\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let sender_pid = shinu_userland::spawn(b"/BIN/TEST.ELF", &sender_arguments);
    if sender_pid <= 0 {
        return false;
    }
    let mut sender_status = -1i64;
    if shinu_userland::wait(sender_pid as u64, &mut sender_status) != 0 || sender_status != 0 {
        return false;
    }
    let mut exited_sender_message = [0u8; 13];
    if shinu_userland::ipc_receive(&mut exited_sender_message, Some(&mut sender), 0) != 13
        || &exited_sender_message != b"sender-exited"
        || sender != sender_pid as u64
        || shinu_userland::ipc_send(sender_pid as u64, b"x") != -3
    {
        return false;
    }
    true
}

fn run_ipc_self_test() -> bool {
    let parent_pid = shinu_userland::getpid();
    if parent_pid <= 0 {
        return false;
    }
    let mut parent_argument = [0u8; 21];
    write_pid_argument(parent_pid as u64, &mut parent_argument);

    let tty_arguments = [
        b"test.elf\0".as_ptr(),
        b"ipc-tty\0".as_ptr(),
        parent_argument.as_ptr(),
    ];
    let tty_pid = shinu_userland::spawn(b"/BIN/TEST.ELF", &tty_arguments);
    if tty_pid <= 0 {
        return false;
    }
    let mut tty_ready = [0u8; 9];
    let mut tty_sender = 0u64;
    if shinu_userland::ipc_receive(&mut tty_ready, Some(&mut tty_sender), 0) != 9
        || &tty_ready != b"tty-ready"
        || tty_sender != tty_pid as u64
    {
        return false;
    }
    let _ = write_all(STDOUT, b"SHINU_IPC_TTY_WAITER_READY\n");

    let ipc_passed = run_ipc_message_self_test(parent_pid as u64, &parent_argument);
    let _ = write_all(STDOUT, b"SHINU_IPC_TTY_RELEASE\n");
    let mut tty_status = -1i64;
    let tty_passed =
        shinu_userland::wait(tty_pid as u64, &mut tty_status) == 0 && tty_status == 0;
    ipc_passed && tty_passed
}

fn argument_equals(pointer: *const u8, expected: &[u8]) -> bool {
    if pointer.is_null() {
        return false;
    }
    for (index, expected_byte) in expected.iter().enumerate() {
        if unsafe { pointer.add(index).read() } != *expected_byte {
            return false;
        }
    }
    unsafe { pointer.add(expected.len()).read() == 0 }
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(argc: usize, argv: *const *const u8) -> i64 {
    if !(argc == 3 || argc == 4) || argv.is_null() {
        let _ = write_all(STDERR, b"test: invalid argc/argv\n");
        return 90;
    }

    let arguments = unsafe { slice::from_raw_parts(argv, argc) };
    let should_run_ipc_self_test = argc == 4 && argument_equals(arguments[3], b"ipc-selftest");
    if argc == 4 && !should_run_ipc_self_test {
        let _ = write_all(STDERR, b"test: unknown test mode\n");
        return 90;
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-server") {
        return parse_pid_argument(arguments[2]).map_or(117, ipc_server_process);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-hold") {
        return parse_pid_argument(arguments[2]).map_or(118, ipc_hold_process);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-sender") {
        return parse_pid_argument(arguments[2]).map_or(122, ipc_sender_process);
    }
    if argc == 3 && argument_equals(arguments[1], b"ipc-tty") {
        return parse_pid_argument(arguments[2]).map_or(125, ipc_tty_waiter_process);
    }
    if !(argument_equals(arguments[0], b"test.elf")
        || argument_equals(arguments[0], b"test")
        || argument_equals(arguments[0], b"./test.elf")) {
        let _ = write_all(STDERR, b"SHINU_TEST_ARGV0_MISMATCH\n");
        return 91;
    }
    if !argument_equals(arguments[1], b"hello world") {
        let _ = write_all(STDERR, b"SHINU_TEST_ARGV1_MISMATCH\n");
        return 92;
    }
    if !argument_equals(arguments[2], b"42") {
        let _ = write_all(STDERR, b"SHINU_TEST_ARGV2_MISMATCH\n");
        return 93;
    }

    if shinu_userland::getpid() <= 0 {
        let _ = write_all(STDERR, b"test: getpid failed\n");
        return 92;
    }

    let expected_cwd = if argument_equals(arguments[0], b"test") {
        b"/" as &[u8]
    } else {
        b"/bin"
    };
    let expected_cwd_length = expected_cwd.len();
    let mut cwd = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    let cwd_length = shinu_userland::getcwd(&mut cwd);
    if cwd_length != expected_cwd_length as i64
        || &cwd[..expected_cwd_length] != expected_cwd
        || cwd[expected_cwd_length] != 0
    {
        let _ = write_all(STDERR, b"SHINU_CWD_CHILD_INHERITANCE_FAILED\n");
        return 93;
    }
    // USER_STACK_BASE is 0x0000_7FFF_FFFF_E000; this adjacent page is
    // inside the user address range but intentionally has no user mapping.
    let unmapped_user_address = 0x0000_7FFF_FFFF_D000;
    if raw_syscall(10, unmapped_user_address, 1) != -14 {
        let _ = write_all(STDERR, b"SHINU_CWD_CHDIR_BAD_ADDRESS_FAILED\n");
        return 100;
    }
    if raw_syscall(11, unmapped_user_address, (expected_cwd_length + 1) as u64) != -14 {
        let _ = write_all(STDERR, b"SHINU_CWD_GETCWD_BAD_ADDRESS_FAILED\n");
        return 101;
    }
    let mut cwd_after_invalid_pointers = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    let cwd_after_invalid_pointers_length = shinu_userland::getcwd(&mut cwd_after_invalid_pointers);
    if cwd_after_invalid_pointers_length != expected_cwd_length as i64
        || &cwd_after_invalid_pointers[..expected_cwd_length] != expected_cwd
        || cwd_after_invalid_pointers[expected_cwd_length] != 0
    {
        let _ = write_all(STDERR, b"SHINU_CWD_INVALID_POINTER_CHANGED_STATE\n");
        return 102;
    }
    let _ = write_all(STDOUT, b"SHINU_CWD_INVALID_USER_POINTERS_OK\n");

    let existing_path = b"/readme.txt";
    let existing_address = existing_path.as_ptr() as u64;
    let existing_length = existing_path.len() as u64;
    let output_length = core::mem::size_of::<shinu_userland::OpenHandleList>() as u64;
    if raw_syscall4(12, unmapped_user_address, 1, 0, 0) != -14
        || raw_syscall4(13, unmapped_user_address, 1, 0, 0) != -14
        || raw_syscall4(14, unmapped_user_address, 1, 0, 0) != -14
        || raw_syscall4(15, existing_address, existing_length, unmapped_user_address, 1) != -14
        || raw_syscall4(16, existing_address, existing_length, unmapped_user_address, 1) != -14
        || raw_syscall4(18, existing_address, existing_length, unmapped_user_address, output_length) != -14
    {
        let _ = write_all(STDERR, b"SHINU_FILESYSTEM_BAD_ADDRESS_FAILED\n");
        return 103;
    }
    let existing_after_bad_calls = shinu_userland::open(existing_path, shinu_userland::OPEN_READ);
    if existing_after_bad_calls < 3 || shinu_userland::close(existing_after_bad_calls as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_FILESYSTEM_BAD_ADDRESS_MUTATED_STATE\n");
        return 104;
    }
    let _ = write_all(STDOUT, b"SHINU_FILESYSTEM_INVALID_POINTERS_OK\n");

    let relative_executable = if expected_cwd_length == 1 {
        b"bin/test.elf" as &[u8]
    } else {
        b"test.elf"
    };
    let relative_file = shinu_userland::open(relative_executable, shinu_userland::OPEN_READ);
    if relative_file < 3 || shinu_userland::close(relative_file as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_CWD_RELATIVE_OPEN_FAILED\n");
        return 94;
    }
    let parent_relative_file = shinu_userland::open(b"../readme.txt", shinu_userland::OPEN_READ);
    if parent_relative_file < 3 || shinu_userland::close(parent_relative_file as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_CWD_PARENT_COMPONENT_FAILED\n");
        return 95;
    }
    let mut short_buffer = [0xA5u8; 1];
    if shinu_userland::chdir(b"../readme.txt") != -20
        || shinu_userland::chdir(b"/missing-directory") != -2
        || shinu_userland::chdir(b"") != -22
        || shinu_userland::chdir(b"bad\0path") != -22
        || shinu_userland::getcwd(&mut short_buffer) != -34
        || short_buffer != [0xA5u8; 1]
        || shinu_userland::getcwd(&mut []) != -22
    {
        let _ = write_all(STDERR, b"SHINU_CWD_ERROR_SEMANTICS_FAILED\n");
        return 96;
    }
    let mut unchanged = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    let unchanged_length = shinu_userland::getcwd(&mut unchanged);
    if unchanged_length != expected_cwd_length as i64
        || &unchanged[..expected_cwd_length] != expected_cwd
        || unchanged[expected_cwd_length] != 0
    {
        let _ = write_all(STDERR, b"SHINU_CWD_FAILED_CHDIR_CHANGED_STATE\n");
        return 97;
    }
    if shinu_userland::chdir(b"/bin/nested") != 0 {
        let _ = write_all(STDERR, b"SHINU_CWD_CHILD_CHDIR_FAILED\n");
        return 98;
    }
    let mut child_directory = [0u8; shinu_userland::MAX_PATH_LENGTH + 1];
    if shinu_userland::getcwd(&mut child_directory) != 11
        || &child_directory[..12] != b"/bin/nested\0"
    {
        let _ = write_all(STDERR, b"SHINU_CWD_CHILD_DIRECTORY_FAILED\n");
        return 99;
    }

    let directory = shinu_userland::open(b"/bin", shinu_userland::OPEN_READ | shinu_userland::OPEN_DIRECTORY);
    if directory < 3 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_DIRECTORY_OPEN_FAILED\n");
        return 94;
    }
    let mut empty_read = [];
    if shinu_userland::read(directory as u64, &mut empty_read) != -21
        || shinu_userland::write(directory as u64, &[]) != -21
    {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_DIRECTORY_TYPE_CHECK_FAILED\n");
        return 95;
    }
    if shinu_userland::close(directory as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_DIRECTORY_CLOSE_FAILED\n");
        return 96;
    }

    let file = shinu_userland::open(b"/readme.txt", shinu_userland::OPEN_READ);
    if file < 3 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_FILE_OPEN_FAILED\n");
        return 97;
    }
    if shinu_userland::read(file as u64, &mut empty_read) != 0
        || shinu_userland::write(file as u64, &[]) != 0
    {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_FILE_BEHAVIOR_CHANGED\n");
        return 98;
    }
    if shinu_userland::close(file as u64) != 0 {
        let _ = write_all(STDERR, b"SHINU_ZERO_IO_FILE_CLOSE_FAILED\n");
        return 99;
    }
    let _ = write_all(STDOUT, b"SHINU_ZERO_LENGTH_DESCRIPTOR_IO_OK\n");
    let _ = write_all(STDOUT, b"SHINU_CWD_PROCESS_RELATIVE_OK\n");

    if should_run_ipc_self_test {
        if !run_ipc_self_test() {
            let _ = write_all(STDERR, b"SHINU_IPC_SELFTEST_FAILED\n");
            return 119;
        }
        let _ = write_all(STDOUT, b"SHINU_IPC_SELFTEST_OK\n");
    }
    let _ = write_all(STDOUT, b"SHINU_USERLAND_CHILD_ARGS_OK\n");
    23
}
