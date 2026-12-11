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
    if argc != 3 || argv.is_null() {
        let _ = write_all(STDERR, b"test: invalid argc/argv\n");
        return 90;
    }

    let arguments = unsafe { slice::from_raw_parts(argv, argc) };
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

    let _ = write_all(STDOUT, b"SHINU_USERLAND_CHILD_ARGS_OK\n");
    23
}
