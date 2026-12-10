#![no_std]
#![no_main]

use core::slice;

use shinu_userland::{write_all, STDERR, STDOUT};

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
    if !(argument_equals(arguments[0], b"test.elf") || argument_equals(arguments[0], b"test")) {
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

    let _ = write_all(STDOUT, b"SHINU_USERLAND_CHILD_ARGS_OK\n");
    23
}
