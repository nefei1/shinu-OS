#![no_std]
#![no_main]

use core::slice;

use shinu_userland::{
    self as runtime, MAX_ARGUMENTS, MAX_ARGUMENT_LENGTH, MAX_PATH_LENGTH, OPEN_READ, STDERR,
    STDIN, STDOUT,
};

const INPUT_CAPACITY: usize = 256;
const PATH_CAPACITY: usize = 256;

#[derive(Clone, Copy)]
enum ParseError {
    TooManyArguments,
    UnmatchedQuote,
    OverlongToken,
}

fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

fn c_string_length(pointer: *const u8) -> usize {
    if pointer.is_null() {
        return 0;
    }
    let mut length = 0usize;
    while length < MAX_ARGUMENT_LENGTH && unsafe { pointer.add(length).read() } != 0 {
        length += 1;
    }
    length
}

unsafe fn c_string_slice<'a>(pointer: *const u8) -> &'a [u8] {
    let length = c_string_length(pointer);
    unsafe { slice::from_raw_parts(pointer, length) }
}

fn write_error(message: &[u8]) {
    let _ = runtime::write_all(STDERR, message);
}

fn write_signed(value: i64) {
    let mut buffer = [0u8; 21];
    let mut cursor = buffer.len();
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if negative {
        cursor -= 1;
        buffer[cursor] = b'-';
    }
    let _ = runtime::write_all(STDOUT, &buffer[cursor..]);
}

fn read_line(buffer: &mut [u8; INPUT_CAPACITY]) -> Result<usize, i64> {
    let mut length = 0usize;
    loop {
        if length == buffer.len() {
            return Err(-7);
        }
        let result = runtime::read(STDIN, &mut buffer[length..]);
        if result < 0 {
            return Err(result);
        }
        if result == 0 {
            return Ok(0);
        }
        let count = result as usize;
        if count > buffer.len() - length {
            return Err(-5);
        }
        if let Some(newline) = buffer[length..length + count]
            .iter()
            .position(|byte| *byte == b'\n')
        {
            return Ok(length + newline);
        }
        length += count;
    }
}

fn parse_arguments(
    input: &mut [u8; INPUT_CAPACITY],
    length: usize,
    arguments: &mut [*const u8; MAX_ARGUMENTS],
) -> Result<usize, ParseError> {
    let mut read = 0usize;
    let mut write = 0usize;
    let mut count = 0usize;

    while read < length {
        while read < length && is_space(input[read]) {
            read += 1;
        }
        if read == length {
            break;
        }
        if count == arguments.len() {
            return Err(ParseError::TooManyArguments);
        }

        let start = write;
        arguments[count] = unsafe { input.as_ptr().add(start) };
        let mut quote = 0u8;

        while read < length {
            let byte = input[read];
            if quote == 0 && is_space(byte) {
                break;
            }
            if quote == 0 && matches!(byte, b'\'' | b'"') {
                quote = byte;
                read += 1;
                continue;
            }
            if quote != 0 && byte == quote {
                quote = 0;
                read += 1;
                continue;
            }

            if write - start >= MAX_ARGUMENT_LENGTH {
                return Err(ParseError::OverlongToken);
            }
            input[write] = byte;
            write += 1;
            read += 1;
        }

        if quote != 0 {
            return Err(ParseError::UnmatchedQuote);
        }

        while read < length && is_space(input[read]) {
            read += 1;
        }
        input[write] = 0;
        write += 1;
        count += 1;
    }

    Ok(count)
}

fn argument_equals(pointer: *const u8, expected: &[u8]) -> bool {
    let actual = unsafe { c_string_slice(pointer) };
    if actual.len() != expected.len() {
        return false;
    }
    actual
        .iter()
        .zip(expected)
        .all(|(left, right)| left.eq_ignore_ascii_case(right))
}

fn command_argument<'a>(arguments: &[*const u8; MAX_ARGUMENTS], index: usize) -> &'a [u8] {
    unsafe { c_string_slice(arguments[index]) }
}

fn print_help() {
    let _ = runtime::write_all(
        STDOUT,
        b"Commands: help, echo, cat <path>, exit\nExternal programs: /BIN/<name>.ELF\n",
    );
}

fn execute_echo(arguments: &[*const u8; MAX_ARGUMENTS], count: usize) {
    for index in 1..count {
        if index > 1 {
            let _ = runtime::write_all(STDOUT, b" ");
        }
        let _ = runtime::write_all(STDOUT, command_argument(arguments, index));
    }
    let _ = runtime::write_all(STDOUT, b"\n");
}

fn execute_cat(path: &[u8]) {
    let descriptor = runtime::open(path, OPEN_READ);
    if descriptor < 0 {
        write_error(b"cat: unable to open file (errno ");
        write_signed(descriptor);
        write_error(b")\n");
        return;
    }

    let mut buffer = [0u8; runtime::MAX_SYSCALL_IO];
    let mut failure = 0i64;
    loop {
        let count = runtime::read(descriptor as u64, &mut buffer);
        if count < 0 {
            failure = count;
            break;
        }
        if count == 0 {
            break;
        }
        let written = runtime::write_all(STDOUT, &buffer[..count as usize]);
        if written < 0 {
            failure = written;
            break;
        }
    }

    let close_result = runtime::close(descriptor as u64);
    if failure < 0 {
        write_error(b"cat: read/write failed (errno ");
        write_signed(failure);
        write_error(b")\n");
    } else if close_result < 0 {
        write_error(b"cat: close failed (errno ");
        write_signed(close_result);
        write_error(b")\n");
    }
}

fn build_executable_path(
    command: &[u8],
    path: &mut [u8; PATH_CAPACITY],
) -> Result<usize, ()> {
    if command.is_empty() {
        return Err(());
    }
    if command.contains(&b'/') {
        if command.len() > MAX_PATH_LENGTH {
            return Err(());
        }
        path[..command.len()].copy_from_slice(command);
        return Ok(command.len());
    }

    let prefix = b"/BIN/";
    let suffix = b".ELF";
    let length = prefix.len() + command.len() + suffix.len();
    if length > MAX_PATH_LENGTH {
        return Err(());
    }
    path[..prefix.len()].copy_from_slice(prefix);
    path[prefix.len()..prefix.len() + command.len()].copy_from_slice(command);
    path[prefix.len() + command.len()..length].copy_from_slice(suffix);
    Ok(length)
}

fn execute_external(
    arguments: &[*const u8; MAX_ARGUMENTS],
    count: usize,
    path: &mut [u8; PATH_CAPACITY],
) {
    let command = command_argument(arguments, 0);
    let path_length = match build_executable_path(command, path) {
        Ok(length) => length,
        Err(()) => {
            write_error("sh: executable path is too long\n".as_bytes());
            return;
        }
    };

    let process_id = runtime::spawn(&path[..path_length], &arguments[..count]);
    if process_id < 0 {
        write_error(b"sh: spawn failed (errno ");
        write_signed(process_id);
        write_error(b")\n");
        return;
    }

    let mut status = 0i64;
    let result = runtime::wait(process_id as u64, &mut status);
    if result < 0 {
        write_error(b"sh: wait failed (errno ");
        write_signed(result);
        write_error(b")\n");
        return;
    }
    let _ = runtime::write_all(STDOUT, b"exit status: ");
    write_signed(status);
    let _ = runtime::write_all(STDOUT, b"\n");
}

#[cfg(feature = "qemu-self-test")]
fn run_qemu_self_test() {
    let first = b"test.elf\0";
    let second = b"hello world\0";
    let third = b"42\0";
    let argv = [first.as_ptr(), second.as_ptr(), third.as_ptr()];
    let process_id = runtime::spawn(b"/BIN/TEST.ELF", &argv);
    if process_id <= 0 {
        write_error(b"SHINU_USERLAND_SELFTEST_FAILED spawn\n");
        return;
    }
    let mut status = 0i64;
    let result = runtime::wait(process_id as u64, &mut status);
    if result == 0 && status == 23 {
        let _ = runtime::write_all(STDOUT, b"SHINU_USERLAND_SELFTEST_OK\n");
    } else {
        write_error(b"SHINU_USERLAND_SELFTEST_FAILED wait/status\n");
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(_argc: usize, _argv: *const *const u8) -> i64 {
    #[cfg(feature = "qemu-self-test")]
    run_qemu_self_test();

    let _ = runtime::write_all(STDOUT, b"Shinu user shell\nSHINU_USER_SHELL_READY\n");
    let mut input = [0u8; INPUT_CAPACITY];
    let mut arguments = [core::ptr::null(); MAX_ARGUMENTS];
    let mut path = [0u8; PATH_CAPACITY];

    loop {
        let _ = runtime::write_all(STDOUT, b"shinu$ ");
        let length = match read_line(&mut input) {
            Ok(length) => length,
            Err(error) => {
                write_error(b"sh: input error (errno ");
                write_signed(error);
                write_error(b")\n");
                continue;
            }
        };
        if length == 0 {
            continue;
        }

        let count = match parse_arguments(&mut input, length, &mut arguments) {
            Ok(count) => count,
            Err(error) => {
                let message = match error {
                    ParseError::TooManyArguments => b"sh: too many arguments\n" as &[u8],
                    ParseError::UnmatchedQuote => b"sh: unmatched quote\n",
                    ParseError::OverlongToken => b"sh: argument is too long\n",
                };
                write_error(message);
                continue;
            }
        };
        if count == 0 {
            continue;
        }
        if command_argument(&arguments, 0).is_empty() {
            write_error(b"sh: empty command\n");
            continue;
        }

        if argument_equals(arguments[0], b"help") {
            print_help();
        } else if argument_equals(arguments[0], b"exit") {
            return 0;
        } else if argument_equals(arguments[0], b"echo") {
            execute_echo(&arguments, count);
        } else if argument_equals(arguments[0], b"cat") {
            if count != 2 {
                write_error(b"Usage: cat <path>\n");
            } else {
                execute_cat(command_argument(&arguments, 1));
            }
        } else {
            execute_external(&arguments, count, &mut path);
        }
    }
}
