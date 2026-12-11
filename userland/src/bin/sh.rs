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

fn write_signed_to(descriptor: u64, value: i64) {
    let mut buffer = [0u8; 21];
    let mut cursor = buffer.len();
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 { break; }
    }
    if negative {
        cursor -= 1;
        buffer[cursor] = b'-';
    }
    let _ = runtime::write_all(descriptor, &buffer[cursor..]);
}

fn write_signed(value: i64) {
    write_signed_to(STDOUT, value);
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
        b"Commands: help, echo, pwd, cd <path>, cat <path>, ls [path], exit\nExternal programs: /BIN/<name>.ELF\n",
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

fn execute_cd(path: &[u8]) {
    let result = runtime::chdir(path);
    if result < 0 {
        write_error(b"cd: unable to change directory (errno ");
        write_signed_to(STDERR, result);
        write_error(b")\n");
    }
}

fn execute_pwd() {
    let mut buffer = [0u8; PATH_CAPACITY];
    let length = runtime::getcwd(&mut buffer);
    if length < 0 {
        write_error(b"pwd: unable to get working directory (errno ");
        write_signed_to(STDERR, length);
        write_error(b")\n");
        return;
    }
    let length = length as usize;
    if length >= buffer.len() {
        write_error(b"pwd: invalid working-directory result\n");
        return;
    }
    let _ = runtime::write_all(STDOUT, &buffer[..length]);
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

fn execute_ls(path: &[u8]) {
    let descriptor = runtime::open(path, OPEN_READ | runtime::OPEN_DIRECTORY);
    if descriptor < 0 {
        write_error(b"ls: unable to open directory (errno ");
        write_signed_to(STDERR, descriptor);
        write_error(b")\n");
        return;
    }

    let mut buffer = [0u8; runtime::MAX_GETDENTS_BUFFER];
    let mut failure = 0i64;
    loop {
        let count = runtime::getdents(descriptor as u64, &mut buffer);
        if count < 0 {
            failure = count;
            break;
        }
        if count == 0 { break; }
        let count = count as usize;
        if count > buffer.len() {
            failure = -5;
            break;
        }
        for item in runtime::directory_entries(&buffer[..count]) {
            let entry = match item {
                Ok(entry) => entry,
                Err(_) => {
                    failure = -5;
                    break;
                }
            };
            let mut output_error = runtime::write_all(STDOUT, entry.name.as_bytes());
            if output_error >= 0 && entry.file_type == runtime::DIRECTORY_ENTRY_TYPE_DIRECTORY {
                output_error = runtime::write_all(STDOUT, b"/\n");
            } else if output_error >= 0 && entry.file_type == runtime::DIRECTORY_ENTRY_TYPE_REGULAR {
                output_error = runtime::write_all(STDOUT, b" (");
                if output_error >= 0 {
                    let mut digits = [0u8; 10];
                    let mut cursor = digits.len();
                    let mut size = u64::from(entry.size);
                    loop {
                        cursor -= 1;
                        digits[cursor] = b'0' + (size % 10) as u8;
                        size /= 10;
                        if size == 0 { break; }
                    }
                    output_error = runtime::write_all(STDOUT, &digits[cursor..]);
                }
                if output_error >= 0 {
                    output_error = runtime::write_all(STDOUT, b" bytes)\n");
                }
            } else if output_error >= 0 {
                output_error = runtime::write_all(STDOUT, b"\n");
            }
            if output_error < 0 {
                failure = output_error;
                break;
            }
        }
        if failure < 0 { break; }
    }

    let close_result = runtime::close(descriptor as u64);
    if failure < 0 {
        write_error(b"ls: directory read failed (errno ");
        write_signed_to(STDERR, failure);
        write_error(b")\n");
    }
    if close_result < 0 {
        write_error(b"ls: close failed (errno ");
        write_signed_to(STDERR, close_result);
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
    if runtime::chdir(b"/bin") != 0 {
        write_error(b"SHINU_CWD_SELFTEST_FAILED chdir\n");
        return;
    }
    let mut cwd = [0u8; PATH_CAPACITY];
    if runtime::getcwd(&mut cwd) != 4 || &cwd[..5] != b"/bin\0" {
        write_error(b"SHINU_CWD_SELFTEST_FAILED getcwd\n");
        return;
    }
    let first = b"test.elf\0";
    let second = b"hello world\0";
    let third = b"42\0";
    let fourth = b"ipc-selftest\0";
    let argv = [
        first.as_ptr(),
        second.as_ptr(),
        third.as_ptr(),
        fourth.as_ptr(),
    ];
    let process_id = runtime::spawn(b"test.elf", &argv);
    if process_id <= 0 {
        write_error(b"SHINU_USERLAND_SELFTEST_FAILED spawn\n");
        return;
    }
    // Change the parent after spawn; the child must retain the CWD copied at creation.
    if runtime::chdir(b"/") != 0 {
        write_error(b"SHINU_CWD_SELFTEST_FAILED parent-chdir\n");
        return;
    }
    let mut status = 0i64;
    let result = runtime::wait(process_id as u64, &mut status);
    let mut parent_cwd = [0u8; PATH_CAPACITY];
    if result != 0
        || status != 23
        || runtime::getcwd(&mut parent_cwd) != 1
        || &parent_cwd[..2] != b"/\0"
    {
        write_error(b"SHINU_CWD_SELFTEST_FAILED process-isolation\n");
        return;
    }
    let _ = runtime::write_all(STDOUT, b"SHINU_USERLAND_SELFTEST_OK\n");
}

#[cfg(feature = "qemu-self-test")]
fn run_descriptor_table_probe_before_shm() {
    let directory = runtime::open(b"/BIN", OPEN_READ | runtime::OPEN_DIRECTORY);
    let file = runtime::open(b"/readme.txt", OPEN_READ);
    let extra_one = runtime::open(b"/readme.txt", OPEN_READ);
    let extra_two = runtime::open(b"/readme.txt", OPEN_READ);
    let overflow = runtime::open(b"/readme.txt", OPEN_READ);
    if directory >= 0 && file >= 0 && extra_one >= 0 && extra_two >= 0 && overflow == -24 {
        let _ = runtime::write_all(STDOUT, b"SHINU_DIRECTORY_TABLE_BEFORE_SHM_OK\n");
    } else {
        write_error(b"SHINU_DIRECTORY_TABLE_BEFORE_SHM_VALUES directory=");
        write_signed(directory);
        write_error(b" file=");
        write_signed(file);
        write_error(b" extra-one=");
        write_signed(extra_one);
        write_error(b" extra-two=");
        write_signed(extra_two);
        write_error(b" overflow=");
        write_signed(overflow);
        write_error(b"\nSHINU_DIRECTORY_TABLE_BEFORE_SHM_FAILED\n");
    }
    for descriptor in [directory, file, extra_one, extra_two] {
        if descriptor >= 0 {
            let _ = runtime::close(descriptor as u64);
        }
    }
}

#[cfg(feature = "qemu-self-test")]
fn run_directory_syscall_self_test() {
    let directory = runtime::open(b"/BIN", OPEN_READ | runtime::OPEN_DIRECTORY);
    if directory < 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED open\n");
        return;
    }
    if runtime::read(directory as u64, &mut [0u8; 1]) != -21 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED read-kind\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    if runtime::write(directory as u64, b"x") != -21 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED write-kind\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    let mut tiny = [0u8; 1];
    if runtime::getdents(directory as u64, &mut tiny) != -22 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED small-buffer\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    let mut buffer = [0u8; runtime::MAX_GETDENTS_BUFFER];
    let count = runtime::getdents(directory as u64, &mut buffer);
    if count <= 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED getdents\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    let mut entries = runtime::directory_entries(&buffer[..count as usize]);
    if !matches!(entries.next(), Some(Ok(_))) || entries.any(|entry| entry.is_err()) {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED record-parser\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    if runtime::open(b"/BIN", runtime::OPEN_DIRECTORY) != -22
        || runtime::open(b"/readme.txt", OPEN_READ | runtime::OPEN_DIRECTORY) != -20
        || runtime::open(b"/BIN", OPEN_READ) != -21
    {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED open-flags\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    let file = runtime::open(b"/readme.txt", OPEN_READ);
    if file < 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED file-open\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    if runtime::getdents(file as u64, &mut buffer) != -20 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED file-kind\n");
        let _ = runtime::close(file as u64);
        let _ = runtime::close(directory as u64);
        return;
    }
    let extra_one = runtime::open(b"/readme.txt", OPEN_READ);
    let extra_two = runtime::open(b"/readme.txt", OPEN_READ);
    let overflow = runtime::open(b"/readme.txt", OPEN_READ);
    if extra_one < 0 || extra_two < 0 || overflow != -24 {
        write_error(b"SHINU_DIRECTORY_TABLE_VALUES extra-one=");
        write_signed(extra_one);
        write_error(b" extra-two=");
        write_signed(extra_two);
        write_error(b" overflow=");
        write_signed(overflow);
        write_error(b"\nSHINU_DIRECTORY_SELFTEST_FAILED shared-table\n");
        let _ = runtime::close(file as u64);
        let _ = runtime::close(directory as u64);
        if extra_one >= 0 { let _ = runtime::close(extra_one as u64); }
        if extra_two >= 0 { let _ = runtime::close(extra_two as u64); }
        return;
    }
    if runtime::close(directory as u64) != 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED directory-close\n");
        let _ = runtime::close(file as u64);
        let _ = runtime::close(extra_one as u64);
        let _ = runtime::close(extra_two as u64);
        return;
    }
    let reused = runtime::open(b"/readme.txt", OPEN_READ);
    if reused != directory {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED descriptor-reuse\n");
        let _ = runtime::close(file as u64);
        let _ = runtime::close(extra_one as u64);
        let _ = runtime::close(extra_two as u64);
        if reused >= 0 { let _ = runtime::close(reused as u64); }
        return;
    }
    let file_close = runtime::close(file as u64);
    let extra_one_close = runtime::close(extra_one as u64);
    let extra_two_close = runtime::close(extra_two as u64);
    let reused_close = runtime::close(reused as u64);
    if file_close == 0 && extra_one_close == 0 && extra_two_close == 0 && reused_close == 0 {
        let _ = runtime::write_all(STDOUT, b"SHINU_DIRECTORY_SYSCALL_SELFTEST_OK\n");
    } else {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED close\n");
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(_argc: usize, _argv: *const *const u8) -> i64 {
    #[cfg(feature = "qemu-self-test")]
    {
        run_descriptor_table_probe_before_shm();
        run_qemu_self_test();
        run_directory_syscall_self_test();
    }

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
        } else if argument_equals(arguments[0], b"pwd") {
            if count != 1 {
                write_error(b"Usage: pwd\n");
            } else {
                execute_pwd();
            }
        } else if argument_equals(arguments[0], b"cd") {
            if count != 2 {
                write_error(b"Usage: cd <path>\n");
            } else {
                execute_cd(command_argument(&arguments, 1));
            }
        } else if argument_equals(arguments[0], b"cat") {
            if count != 2 {
                write_error(b"Usage: cat <path>\n");
            } else {
                execute_cat(command_argument(&arguments, 1));
            }
        } else if argument_equals(arguments[0], b"ls") {
            if count > 2 {
                write_error(b"Usage: ls [path]\n");
            } else if count == 1 {
                execute_ls(b".");
            } else {
                execute_ls(command_argument(&arguments, 1));
            }
        } else {
            execute_external(&arguments, count, &mut path);
        }
    }
}
