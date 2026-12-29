#![no_std]
#![no_main]

use core::{
    cell::UnsafeCell,
    slice,
    sync::atomic::{AtomicBool, Ordering},
};

use shinu_userland::{
    self as runtime, MAX_ARGUMENTS, MAX_ARGUMENT_LENGTH, MAX_PATH_LENGTH, OPEN_READ, STDERR,
    STDIN, STDOUT,
};

const INPUT_CAPACITY: usize = 256;
const PATH_CAPACITY: usize = 256;

struct ShellBuffers {
    input: [u8; INPUT_CAPACITY],
    // A pipe read may return several submitted terminal lines at once. Keep
    // bytes after the first newline for the next shell prompt instead of
    // silently consuming and dropping the remaining commands.
    read_ahead: [u8; INPUT_CAPACITY],
    read_ahead_start: usize,
    read_ahead_end: usize,
    command_buffers: [[u8; INPUT_CAPACITY]; runtime::MAX_PIPE_COMMANDS],
    pipeline_arguments: [[*const u8; MAX_ARGUMENTS]; runtime::MAX_PIPE_COMMANDS],
    argument_counts: [usize; runtime::MAX_PIPE_COMMANDS],
    path: [u8; PATH_CAPACITY],
    #[cfg(feature = "qemu-self-test")]
    directory_buffer: [u8; runtime::MAX_GETDENTS_BUFFER],
}

impl ShellBuffers {
    const fn new() -> Self {
        Self {
            input: [0; INPUT_CAPACITY],
            read_ahead: [0; INPUT_CAPACITY],
            read_ahead_start: 0,
            read_ahead_end: 0,
            command_buffers: [[0; INPUT_CAPACITY]; runtime::MAX_PIPE_COMMANDS],
            pipeline_arguments: [[core::ptr::null(); MAX_ARGUMENTS]; runtime::MAX_PIPE_COMMANDS],
            argument_counts: [0; runtime::MAX_PIPE_COMMANDS],
            path: [0; PATH_CAPACITY],
            #[cfg(feature = "qemu-self-test")]
            directory_buffer: [0; runtime::MAX_GETDENTS_BUFFER],
        }
    }
}

struct ShellBuffersCell(UnsafeCell<ShellBuffers>);
unsafe impl Sync for ShellBuffersCell {}

static SHELL_BUFFERS: ShellBuffersCell = ShellBuffersCell(UnsafeCell::new(ShellBuffers::new()));
static COMMAND_ERROR: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
enum ParseError {
    TooManyArguments,
    UnmatchedQuote,
    OverlongToken,
    EmptyPipelineCommand,
    TooManyPipelineCommands,
    InvalidBackgroundOperator,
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
    COMMAND_ERROR.store(true, Ordering::Relaxed);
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

fn power_error_message(code: i64) -> &'static [u8] {
    match code {
        -95 => b"UEFI ResetSystem is unavailable on this boot path.",
        -13 => b"Permission denied: only the initial interactive shell may request system power.",
        -16 => b"Another power transition request is already active.",
        -17 => b"Power transition refused: other user processes are still active.",
        -19 => b"The BSP firmware worker is unavailable.",
        -110 => b"The BSP firmware worker did not accept the request before its deadline.",
        -116 => b"Timed out acquiring the kernel serialization lock.",
        -117 => b"Timed out acquiring the VFS synchronization lock.",
        -118 => b"Timed out acquiring the block-device lock.",
        -19_001 => b"Storage synchronization is unavailable.",
        -95_001 => b"The writable root device does not support a required durability flush.",
        -5 => b"The storage durability flush failed.",
        -110_003 => b"The storage device did not complete its durability flush before the deadline.",
        -5_001 => b"Storage write generation changed or remains unflushed after synchronization.",
        -110_001 => b"An online AP did not acknowledge the power-transition quiescence request.",
        -110_002 => b"Fatal: an AP did not confirm restoration after power-transition cancellation.",
        -11_001 => b"The scheduler could not park the power-transition requester.",
        _ => b"The scheduler could not park the power-transition requester.",
    }
}

fn write_power_error(code: i64) {
    write_error(b"Power transition failed: ");
    write_error(power_error_message(code));
    write_error(b" (");
    write_signed_to(STDERR, code);
    write_error(b")\n");
}

fn write_signed(value: i64) {
    write_signed_to(STDOUT, value);
}

fn consume_buffered_line(
    buffer: &mut [u8; INPUT_CAPACITY],
    length: &mut usize,
    read_ahead: &[u8; INPUT_CAPACITY],
    read_ahead_start: &mut usize,
    read_ahead_end: &mut usize,
) -> Result<Option<usize>, i64> {
    if *read_ahead_start >= *read_ahead_end {
        return Ok(None);
    }

    let available = &read_ahead[*read_ahead_start..*read_ahead_end];
    let newline = available.iter().position(|byte| *byte == b'\\n');
    let copied = newline.unwrap_or(available.len());
    let consumed = newline.map_or(copied, |index| index + 1);
    let Some(next_length) = length.checked_add(copied) else {
        return Err(-7);
    };
    if next_length > buffer.len() {
        return Err(-7);
    }

    buffer[*length..next_length].copy_from_slice(&available[..copied]);
    *length = next_length;
    *read_ahead_start += consumed;
    if *read_ahead_start == *read_ahead_end {
        *read_ahead_start = 0;
        *read_ahead_end = 0;
    }

    Ok(newline.map(|_| *length))
}

fn read_line(
    buffer: &mut [u8; INPUT_CAPACITY],
    read_ahead: &mut [u8; INPUT_CAPACITY],
    read_ahead_start: &mut usize,
    read_ahead_end: &mut usize,
) -> Result<usize, i64> {
    let mut length = 0usize;
    loop {
        if let Some(line_length) = consume_buffered_line(
            buffer,
            &mut length,
            read_ahead,
            read_ahead_start,
            read_ahead_end,
        )? {
            return Ok(line_length);
        }
        if length == buffer.len() {
            return Err(-7);
        }

        let result = runtime::read(STDIN, read_ahead);
        if result < 0 {
            return Err(result);
        }
        if result == 0 {
            return Ok(0);
        }
        let count = result as usize;
        if count > read_ahead.len() {
            return Err(-5);
        }
        *read_ahead_start = 0;
        *read_ahead_end = count;
    }
}

#[cfg(test)]
mod shell_input_tests {
    use super::*;

    #[test]
    fn read_ahead_preserves_multiple_submitted_lines() {
        let mut line = [0u8; INPUT_CAPACITY];
        let mut pending = [0u8; INPUT_CAPACITY];
        let payload = b"echo desk03_paste_one\\necho desk03_paste_two\\n";
        pending[..payload.len()].copy_from_slice(payload);
        let mut start = 0;
        let mut end = payload.len();

        let first = consume_buffered_line(&mut line, &mut 0, &pending, &mut start, &mut end);
        assert!(first.is_ok());
        let mut first_length = 0;
        let first = consume_buffered_line(
            &mut line,
            &mut first_length,
            &pending,
            &mut start,
            &mut end,
        );
        assert_eq!(first, Ok(Some(b"echo desk03_paste_one".len())));
        assert_eq!(&line[..first_length], b"echo desk03_paste_one");

        let mut second_length = 0;
        let second = consume_buffered_line(
            &mut line,
            &mut second_length,
            &pending,
            &mut start,
            &mut end,
        );
        assert_eq!(second, Ok(Some(b"echo desk03_paste_two".len())));
        assert_eq!(&line[..second_length], b"echo desk03_paste_two");
        assert_eq!(start, 0);
        assert_eq!(end, 0);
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

fn parse_pipeline(
    input: &[u8; INPUT_CAPACITY],
    length: usize,
    command_buffers: &mut [[u8; INPUT_CAPACITY]; runtime::MAX_PIPE_COMMANDS],
    arguments: &mut [[*const u8; MAX_ARGUMENTS]; runtime::MAX_PIPE_COMMANDS],
    argument_counts: &mut [usize; runtime::MAX_PIPE_COMMANDS],
) -> Result<usize, ParseError> {
    let mut segments = [(0usize, 0usize); runtime::MAX_PIPE_COMMANDS];
    let command_count = runtime::split_pipeline(&input[..length], &mut segments)
        .map_err(|error| match error {
            runtime::PipelineSplitError::EmptyCommand => ParseError::EmptyPipelineCommand,
            runtime::PipelineSplitError::TooManyCommands => ParseError::TooManyPipelineCommands,
            runtime::PipelineSplitError::UnmatchedQuote => ParseError::UnmatchedQuote,
            runtime::PipelineSplitError::InvalidBackgroundOperator => ParseError::InvalidBackgroundOperator,
        })?;

    for command in 0..command_count {
        let (start, end) = segments[command];
        let segment_length = end - start;
        command_buffers[command][..segment_length].copy_from_slice(&input[start..end]);
        argument_counts[command] = parse_arguments(
            &mut command_buffers[command],
            segment_length,
            &mut arguments[command],
        )?;
        if argument_counts[command] == 0 { return Err(ParseError::EmptyPipelineCommand); }
    }
    Ok(command_count)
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
        b"Commands: help, clear, sysinfo, status, edit <path>, echo, pwd, cd <path>, cat <path>, ls [path], touch <path>, write <path> <text>, append <path> <text>, truncate <path> <size>, mkdir <path>, rm <path>, rmdir <path>, mv <source> <destination>, cp <source> <destination>, lsof [path], jobs, wait [PID], kill PID, desktop, reboot, poweroff, exit\nExternal programs: /bin/<name>.elf; quote arguments with single or double quotes; append an unquoted & to start one external command in the background\nPipelines: up to four external commands joined by unquoted |; built-ins and background pipelines are not supported\nNo command chaining, expansion, or globbing is supported. Background jobs use stdin-at-EOF; their output shares the console.\n",
    );
}

fn execute_clear() {
    let result = runtime::write_all(STDOUT, b"\x0C");
    if result < 0 {
        write_error(b"clear: terminal operation failed\n");
    }
}

fn execute_sysinfo() {
    let _ = runtime::write_all(STDOUT, b"Shinu OS v");
    let _ = runtime::write_all(STDOUT, env!("SHINU_OS_VERSION").as_bytes());
    let _ = runtime::write_all(STDOUT, b" | x86-64\nPID: ");
    write_unsigned_to(STDOUT, runtime::getpid() as u64);
    let _ = runtime::write_all(STDOUT, b" | CPU: ");
    write_unsigned_to(STDOUT, runtime::current_cpu_id() as u64);
    let _ = runtime::write_all(STDOUT, b" | online CPUs: ");
    write_unsigned_to(STDOUT, runtime::smp_online_cpu_count() as u64);
    let _ = runtime::write_all(STDOUT, b"\n");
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

fn write_unsigned_to(descriptor: u64, mut value: u64) {
    let mut buffer = [0u8; 20];
    let mut cursor = buffer.len();
    loop {
        cursor -= 1;
        buffer[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 { break; }
    }
    let _ = runtime::write_all(descriptor, &buffer[cursor..]);
}

fn write_fs_error(command: &[u8], error: i64, path: &[u8]) {
    write_error(command);
    write_error(b": operation failed for ");
    write_error(path);
    write_error(b" (errno ");
    write_signed_to(STDERR, error);
    write_error(b")\n");
    if error == -16 {
        print_busy_details(path);
    }
}

fn print_busy_details(path: &[u8]) {
    let mut handles = runtime::OpenHandleList::empty();
    let result = runtime::lsof(path, &mut handles);
    if result < 0 {
        write_error(b"lsof: unable to inspect blockers (errno ");
        write_signed_to(STDERR, result);
        write_error(b")\n");
        return;
    }
    if handles.written == 0 {
        write_error(b"lsof: no matching handles in the current snapshot\n");
        return;
    }
    write_error(b"Blocking references:\n");
    for record in handles.records.iter().take(handles.written as usize) {
        write_error(b"  PID ");
        write_signed_to(STDERR, record.process_id as i64);
        write_error(b": ");
        match record.kind {
            runtime::KIND_FILE => write_error(b"open file"),
            runtime::KIND_DIRECTORY => write_error(b"open directory"),
            runtime::KIND_CWD => write_error(b"process CWD"),
            _ => write_error(b"unknown handle"),
        }
        if record.kind != runtime::KIND_CWD {
            write_error(b" [");
            let mut separator = false;
            if record.access & runtime::ACCESS_READ != 0 {
                write_error(b"read");
                separator = true;
            }
            if record.access & runtime::ACCESS_WRITE != 0 {
                if separator { write_error(b","); }
                write_error(b"write");
                separator = true;
            }
            if record.access & runtime::ACCESS_APPEND != 0 {
                if separator { write_error(b","); }
                write_error(b"append");
            }
            write_error(b"]");
        }
        write_error(b"\n");
    }
    if handles.truncated != 0 {
        write_error(b"lsof: results truncated; run lsof again for a fresh snapshot\n");
    }
}

fn execute_lsof(path: &[u8]) {
    let mut handles = runtime::OpenHandleList::empty();
    let result = runtime::lsof(path, &mut handles);
    if result < 0 {
        write_fs_error(b"lsof", result, path);
        return;
    }
    if handles.written == 0 {
        let _ = runtime::write_all(STDOUT, b"No open handles or CWD users.\n");
        return;
    }
    for record in handles.records.iter().take(handles.written as usize) {
        let _ = runtime::write_all(STDOUT, b"PID ");
        write_unsigned_to(STDOUT, record.process_id);
        let description: &[u8] = match record.kind {
            runtime::KIND_FILE => b" open file",
            runtime::KIND_DIRECTORY => b" open directory",
            runtime::KIND_CWD => b" process CWD",
            _ => b" unknown handle",
        };
        let _ = runtime::write_all(STDOUT, description);
        if record.kind != runtime::KIND_CWD {
            let _ = runtime::write_all(STDOUT, b" [");
            let mut separator = false;
            if record.access & runtime::ACCESS_READ != 0 {
                let _ = runtime::write_all(STDOUT, b"read");
                separator = true;
            }
            if record.access & runtime::ACCESS_WRITE != 0 {
                if separator { let _ = runtime::write_all(STDOUT, b","); }
                let _ = runtime::write_all(STDOUT, b"write");
                separator = true;
            }
            if record.access & runtime::ACCESS_APPEND != 0 {
                if separator { let _ = runtime::write_all(STDOUT, b","); }
                let _ = runtime::write_all(STDOUT, b"append");
            }
            let _ = runtime::write_all(STDOUT, b"]");
        }
        let _ = runtime::write_all(STDOUT, b"\n");
    }
    if handles.truncated != 0 {
        let _ = runtime::write_all(STDOUT, b"lsof: results truncated; run lsof again for a fresh snapshot\n");
    }
}

fn execute_touch(path: &[u8]) {
    let existing = runtime::open(path, OPEN_READ);
    if existing >= 0 {
        let _ = runtime::close(existing as u64);
        return;
    }
    if existing != -2 {
        write_fs_error(b"touch", existing, path);
        return;
    }
    let created = runtime::open(path, runtime::OPEN_WRITE | runtime::OPEN_CREATE);
    if created < 0 {
        write_fs_error(b"touch", created, path);
        return;
    }
    let close_result = runtime::close(created as u64);
    if close_result < 0 {
        write_fs_error(b"touch: close", close_result, path);
    }
}

fn open_writable_file(path: &[u8], append: bool) -> i64 {
    let flags = runtime::OPEN_WRITE | if append { runtime::OPEN_APPEND } else { 0 };
    let descriptor = runtime::open(path, flags);
    if descriptor != -2 {
        return descriptor;
    }
    runtime::open(path, flags | runtime::OPEN_CREATE)
}

fn execute_write(path: &[u8], content: &[u8], append: bool) {
    let descriptor = open_writable_file(path, append);
    if descriptor < 0 {
        write_fs_error(if append { b"append" } else { b"write" }, descriptor, path);
        return;
    }
    if !append {
        let truncate_result = runtime::ftruncate(descriptor as u64, 0);
        if truncate_result < 0 {
            let _ = runtime::close(descriptor as u64);
            write_fs_error(b"write: truncate", truncate_result, path);
            return;
        }
    }
    let write_result = runtime::write_all(descriptor as u64, content);
    let close_result = runtime::close(descriptor as u64);
    if write_result < 0 {
        write_fs_error(if append { b"append" } else { b"write" }, write_result, path);
    } else if close_result < 0 {
        write_fs_error(b"write: close", close_result, path);
    }
}

fn parse_file_length(input: &[u8]) -> Option<u64> {
    if input.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for byte in input {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(*byte - b'0'))?;
    }
    Some(value)
}

fn execute_truncate(path: &[u8], raw_length: &[u8]) {
    let Some(length) = parse_file_length(raw_length) else {
        write_error(b"truncate: size must be a non-negative integer\n");
        return;
    };
    let descriptor = runtime::open(path, runtime::OPEN_WRITE);
    if descriptor < 0 {
        write_fs_error(b"truncate", descriptor, path);
        return;
    }
    let result = runtime::ftruncate(descriptor as u64, length);
    let close_result = runtime::close(descriptor as u64);
    if result < 0 {
        write_fs_error(b"truncate", result, path);
    } else if close_result < 0 {
        write_fs_error(b"truncate: close", close_result, path);
    }
}

fn execute_mkdir(path: &[u8]) {
    let result = runtime::mkdir(path);
    if result < 0 { write_fs_error(b"mkdir", result, path); }
}

fn execute_unlink(path: &[u8]) {
    let result = runtime::unlink(path);
    if result < 0 { write_fs_error(b"rm", result, path); }
}

fn execute_rmdir(path: &[u8]) {
    let result = runtime::rmdir(path);
    if result < 0 { write_fs_error(b"rmdir", result, path); }
}

fn execute_rename(source: &[u8], destination: &[u8]) {
    let result = runtime::rename(source, destination);
    if result < 0 {
        write_fs_error(b"mv", result, source);
    }
}

fn execute_copy(source: &[u8], destination: &[u8]) {
    let result = runtime::copy(source, destination);
    if result < 0 {
        write_fs_error(b"cp", result, source);
    } else {
        let _ = runtime::write_all(STDOUT, b"copied ");
        write_unsigned_to(STDOUT, result as u64);
        let _ = runtime::write_all(STDOUT, b" bytes\n");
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

    let prefix = b"/bin/";
    let suffix = b".elf";
    let length = prefix.len() + command.len() + suffix.len();
    if length > MAX_PATH_LENGTH {
        return Err(());
    }
    path[..prefix.len()].copy_from_slice(prefix);
    path[prefix.len()..prefix.len() + command.len()].copy_from_slice(command);
    path[prefix.len() + command.len()..length].copy_from_slice(suffix);
    Ok(length)
}

fn is_builtin_command(command: *const u8) -> bool {
    [
        b"help".as_slice(), b"clear", b"sysinfo", b"status", b"exit", b"echo", b"pwd", b"cd", b"cat", b"ls",
        b"touch", b"write", b"append", b"truncate", b"mkdir", b"rm", b"rmdir",
        b"mv", b"cp", b"lsof", b"jobs", b"wait", b"kill", b"desktop", b"reboot", b"poweroff",
    ].iter().any(|name| argument_equals(command, name))
}


fn parse_process_id(input: &[u8]) -> Option<u64> {
    if input.is_empty() { return None; }
    let mut value = 0u64;
    for byte in input {
        if !byte.is_ascii_digit() { return None; }
        value = value.checked_mul(10)?.checked_add(u64::from(*byte - b'0'))?;
    }
    (value > 0 && value <= i64::MAX as u64).then_some(value)
}

fn process_state_name(state: u32) -> &'static [u8] {
    if state == runtime::PublicProcessState::Ready as u32 { b"Ready" }
    else if state == runtime::PublicProcessState::Running as u32 { b"Running" }
    else if state == runtime::PublicProcessState::Sleeping as u32 { b"Sleeping" }
    else if state == runtime::PublicProcessState::Blocked as u32 { b"Blocked" }
    else if state == runtime::PublicProcessState::Terminating as u32 { b"Terminating" }
    else if state == runtime::PublicProcessState::Exited as u32 { b"Exited" }
    else { b"Unknown" }
}

fn read_process_snapshot() -> Option<runtime::ProcessSnapshot> {
    let mut snapshot = runtime::ProcessSnapshot::empty();
    let result = runtime::process_snapshot(&mut snapshot);
    if result < 0 {
        write_error(b"sh: process snapshot failed (errno ");
        write_signed(result);
        write_error(b")\n");
        return None;
    }
    if snapshot.version != runtime::PROCESS_ABI_VERSION
        || snapshot.size != core::mem::size_of::<runtime::ProcessSnapshot>() as u64
        || snapshot.record_size != core::mem::size_of::<runtime::ProcessRecord>() as u32
        || snapshot.count as usize > snapshot.records.len()
        || result as u32 != snapshot.count
    {
        write_error(b"sh: kernel returned an invalid process snapshot\n");
        return None;
    }
    Some(snapshot)
}

fn execute_jobs() {
    let Some(snapshot) = read_process_snapshot() else { return; };
    if snapshot.count == 0 {
        let _ = runtime::write_all(STDOUT, b"No child processes.\n");
        return;
    }
    for record in snapshot.records.iter().take(snapshot.count as usize) {
        let _ = runtime::write_all(STDOUT, b"PID ");
        write_unsigned_to(STDOUT, record.process_id);
        let _ = runtime::write_all(STDOUT, b"  ");
        let _ = runtime::write_all(STDOUT, process_state_name(record.state));
        let _ = runtime::write_all(STDOUT, b"  CPU ");
        write_unsigned_to(STDOUT, u64::from(record.owner_cpu));
        if record.flags & runtime::PROCESS_FLAG_EXIT_CODE_VALID != 0 {
            let _ = runtime::write_all(STDOUT, b"  exit=");
            write_signed(record.exit_code);
        }
        if record.flags & runtime::PROCESS_FLAG_TERMINATION_REQUESTED != 0 {
            let _ = runtime::write_all(STDOUT, b"  termination-requested");
        }
        let _ = runtime::write_all(STDOUT, b"\n");
    }
}

fn wait_for_child_with_sigint(
    process_id: u64,
    signal_targets: &[u64],
    status: &mut i64,
) -> i64 {
    loop {
        let result = runtime::wait(process_id, status);
        if result != -4 {
            return result;
        }
        let signal = runtime::take_signal();
        if signal != runtime::PROCESS_SIGNAL_SIGINT as i64 {
            return result;
        }
        for target in signal_targets {
            let _ = runtime::send_signal(*target, runtime::PROCESS_SIGNAL_SIGINT);
        }
    }
}

fn wait_for_child_status(process_id: u64) -> i64 {
    let mut status = 0i64;
    let targets = [process_id];
    let result = wait_for_child_with_sigint(process_id, &targets, &mut status);
    if result < 0 {
        write_error(b"sh: wait failed (errno ");
        write_signed(result);
        write_error(b")\n");
        return result;
    }
    let _ = runtime::write_all(STDOUT, b"PID ");
    write_unsigned_to(STDOUT, process_id);
    let _ = runtime::write_all(STDOUT, b" exit status: ");
    write_signed(status);
    let _ = runtime::write_all(STDOUT, b"\n");
    status
}

fn execute_wait(arguments: &[*const u8; MAX_ARGUMENTS], count: usize) -> i64 {
    if count == 2 {
        let Some(process_id) = parse_process_id(command_argument(arguments, 1)) else {
            write_error(b"Usage: wait [PID] (PID must be a positive decimal integer)\n");
            return -22;
        };
        return wait_for_child_status(process_id);
    }
    if count != 1 {
        write_error(b"Usage: wait [PID]\n");
        return -22;
    }
    let Some(snapshot) = read_process_snapshot() else { return -1; };
    if snapshot.count == 0 {
        let _ = runtime::write_all(STDOUT, b"No child processes.\n");
        return 0;
    }
    let mut status = 0;
    for record in snapshot.records.iter().take(snapshot.count as usize) {
        status = wait_for_child_status(record.process_id);
        if status < 0 { break; }
    }
    status
}

fn execute_desktop(count: usize) -> i64 {
    if count != 1 {
        write_error(b"Usage: desktop\n");
        return -22;
    }
    let mut path = [0u8; PATH_CAPACITY];
    let path_length = match build_executable_path(b"desktop", &mut path) {
        Ok(length) => length,
        Err(()) => {
            write_error(b"desktop: executable path is too long\n");
            return -36;
        }
    };
    let argument = b"desktop\0";
    let argv = [argument.as_ptr()];
    let process_id = runtime::spawn_display_service(&path[..path_length], &argv);
    if process_id < 0 {
        write_error(b"desktop: could not start graphical session (errno ");
        write_signed_to(STDERR, process_id);
        write_error(b")\n");
        return process_id;
    }
    let _ = runtime::write_all(STDOUT, b"Starting graphical desktop...\n");
    wait_for_child_status(process_id as u64)
}

fn execute_kill(arguments: &[*const u8; MAX_ARGUMENTS], count: usize) {
    if count != 2 {
        write_error(b"Usage: kill PID\n");
        return;
    }
    let Some(process_id) = parse_process_id(command_argument(arguments, 1)) else {
        write_error(b"Usage: kill PID (PID must be a positive decimal integer)\n");
        return;
    };
    let result = runtime::terminate_child(process_id);
    if result < 0 {
        write_error(b"sh: kill failed (errno ");
        write_signed(result);
        write_error(b")\n");
        return;
    }
    let _ = runtime::write_all(STDOUT, b"termination requested for PID ");
    write_unsigned_to(STDOUT, process_id);
    let _ = runtime::write_all(STDOUT, b"\n");
}

fn wait_for_pipeline_children(
    process_ids: &[u64; runtime::MAX_PIPE_COMMANDS],
    count: usize,
    final_stage: usize,
    report_status: bool,
) -> i64 {
    let mut final_status = 0i64;
    let mut final_status_available = false;
    let mut wait_error = 0i64;
    for index in 0..count {
        let mut status = 0i64;
        let result = wait_for_child_with_sigint(
            process_ids[index],
            &process_ids[..count],
            &mut status,
        );
        if result < 0 {
            write_error(b"sh: pipeline wait failed (errno ");
            write_signed_to(STDERR, result);
            write_error(b")\n");
            wait_error = result;
            continue;
        }

        if index == final_stage {
            final_status = status;
            final_status_available = true;
        } else if status != 0 {
            write_error(b"sh: pipeline stage ");
            write_unsigned_to(STDERR, (index + 1) as u64);
            write_error(b" exited with status ");
            write_signed_to(STDERR, status);
            write_error(b"\n");
        }
    }
    if report_status && final_status_available {
        let _ = runtime::write_all(STDOUT, b"exit status: ");
        write_signed(final_status);
        let _ = runtime::write_all(STDOUT, b"\n");
    }
    if final_status_available { final_status } else if wait_error < 0 { wait_error } else { 0 }
}

fn terminate_pipeline_children(
    process_ids: &[u64; runtime::MAX_PIPE_COMMANDS],
    started: usize,
) {
    for process_id in process_ids.iter().take(started) {
        let _ = runtime::terminate_child(*process_id);
    }
}

fn execute_pipeline(
    arguments: &[[*const u8; MAX_ARGUMENTS]; runtime::MAX_PIPE_COMMANDS],
    argument_counts: &[usize; runtime::MAX_PIPE_COMMANDS],
    command_count: usize,
    path: &mut [u8; PATH_CAPACITY],
    terminal_managed_input: bool,
) -> i64 {
    for stage in 0..command_count {
        if is_builtin_command(arguments[stage][0]) {
            write_error(b"sh: built-ins cannot be used in pipelines\n");
            return -22;
        }
    }

    let mut process_ids = [0u64; runtime::MAX_PIPE_COMMANDS];
    let mut started = 0usize;
    let mut previous_read = None;

    for stage in 0..command_count {
        let command = command_argument(&arguments[stage], 0);
        let path_length = match build_executable_path(command, path) {
            Ok(length) => length,
            Err(()) => {
                write_error(b"sh: executable path is too long\n");
                if let Some(fd) = previous_read.take() { let _ = runtime::close(fd); }
                terminate_pipeline_children(&process_ids, started);
                wait_for_pipeline_children(&process_ids, started, command_count - 1, false);
                return -36;
            }
        };

        let next_pipe = if stage + 1 < command_count {
            match runtime::pipe_create() {
                Ok(pair) => Some(pair),
                Err(error) => {
                    write_error(b"sh: pipe creation failed (errno ");
                    write_signed(error);
                    write_error(b")\n");
                    if let Some(fd) = previous_read.take() { let _ = runtime::close(fd); }
                    terminate_pipeline_children(&process_ids, started);
                    wait_for_pipeline_children(&process_ids, started, command_count - 1, false);
                    return error;
                }
            }
        } else { None };

        let stdin_fd = previous_read;
        let stdout_fd = next_pipe.map(|(_, write_fd)| write_fd);
        let process_id = runtime::spawn_with_stdio_v2_with_focus(
            &path[..path_length],
            &arguments[stage][..argument_counts[stage]],
            stdin_fd,
            stdout_fd,
            None,
            false,
            true,
            stage == 0 && !terminal_managed_input,
        );

        if process_id < 0 {
            write_error(b"sh: pipeline spawn failed (errno ");
            write_signed(process_id);
            write_error(b")\n");
            if let Some(fd) = previous_read.take() { let _ = runtime::close(fd); }
            if let Some((read_fd, write_fd)) = next_pipe {
                let _ = runtime::close(read_fd);
                let _ = runtime::close(write_fd);
            }
            terminate_pipeline_children(&process_ids, started);
            wait_for_pipeline_children(&process_ids, started, command_count - 1, false);
            return process_id;
        }

        process_ids[started] = process_id as u64;
        started += 1;

        if let Some(fd) = previous_read.take() { let _ = runtime::close(fd); }
        previous_read = if let Some((read_fd, write_fd)) = next_pipe {
            let _ = runtime::close(write_fd);
            Some(read_fd)
        } else { None };
    }

    // Foreground pipeline input focus was transferred atomically with the
    // first child spawn; do not overwrite a newer focus generation here.
    #[cfg(feature = "qemu-self-test")]
    let _ = runtime::write_all(STDERR, b"SHINU_DESK03_PIPELINE_STDIN_READY\n");

    // Child exit restores focus to the live parent through the kernel's
    // generation-checked process-exit path.
    wait_for_pipeline_children(&process_ids, started, command_count - 1, true)
}

fn execute_external(
    arguments: &[*const u8; MAX_ARGUMENTS],
    count: usize,
    path: &mut [u8; PATH_CAPACITY],
    background: bool,
    terminal_managed_input: bool,
) -> i64 {
    let command = command_argument(arguments, 0);
    let path_length = match build_executable_path(command, path) {
        Ok(length) => length,
        Err(()) => {
            write_error(b"sh: executable path is too long\n");
            return -36;
        }
    };

    // The TLB-timeout test deliberately fails its remote CPU. Keep the
    // command process on the shell's CPU so the blocked shell parent is not
    // stranded when the remote target is quarantined.
    #[cfg(feature = "qemu-self-test")]
    if !background
        && command.eq_ignore_ascii_case(b"test")
        && count == 2
        && command_argument(arguments, 1) == b"tlb-timeout-selftest"
        && !runtime::pin_next_spawn_to_current_cpu_for_test()
    {
        write_error(b"sh: could not pin TLB test process to the shell CPU\n");
        return -1;
    }

    let process_id = runtime::spawn_with_stdio_v2_with_focus(
        &path[..path_length],
        &arguments[..count],
        None,
        None,
        None,
        background,
        true,
        !background && !terminal_managed_input,
    );
    if process_id < 0 {
        write_error(b"sh: spawn failed (errno ");
        write_signed(process_id);
        write_error(b")\n");
        return process_id;
    }

    if background {
        // The child inherits this output stream and may run immediately. Write
        // the complete PID line in one pipe operation so child output cannot
        // split the parent's prefix, number, and newline.
        let prefix = b"background PID: ";
        let mut line = [0u8; 37];
        line[..prefix.len()].copy_from_slice(prefix);
        let mut digits = [0u8; 20];
        let mut digit_cursor = digits.len();
        let mut value = process_id as u64;
        loop {
            digit_cursor -= 1;
            digits[digit_cursor] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        let digit_count = digits.len() - digit_cursor;
        let line_end = prefix.len() + digit_count;
        line[prefix.len()..line_end].copy_from_slice(&digits[digit_cursor..]);
        line[line_end] = b'\n';
        let _ = runtime::write_all(STDOUT, &line[..=line_end]);
        return 0;
    }

    // Standalone-shell focus was transferred atomically with process creation.
    // A graphical terminal keeps focus in its window server and routes input by pipe.
    #[cfg(feature = "qemu-self-test")]
    if terminal_managed_input {
        let _ = runtime::write_all(STDERR, b"SHINU_DESK03_TERMINAL_MANAGED_INPUT_OK\n");
    }

    let mut status = 0i64;
    let child_process_id = process_id as u64;
    let targets = [child_process_id];
    let result = wait_for_child_with_sigint(child_process_id, &targets, &mut status);
    if result < 0 {
        write_error(b"sh: wait failed (errno ");
        write_signed(result);
        write_error(b")\n");
        return result;
    }
    // Process teardown restores focus to the live parent before wait returns.
    let _ = runtime::write_all(STDOUT, b"exit status: ");
    write_signed(status);
    let _ = runtime::write_all(STDOUT, b"\n");
    status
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
    let directory_buffer = unsafe { &mut (*SHELL_BUFFERS.0.get()).directory_buffer };
    let count = runtime::getdents(directory as u64, directory_buffer);
    if count <= 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED getdents\n");
        let _ = runtime::close(directory as u64);
        return;
    }
    let mut entries = runtime::directory_entries(&directory_buffer[..count as usize]);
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

    // Only one descriptor is held at a time: earlier integration checks may
    // legitimately leave most of this process's small descriptor table busy.
    if runtime::close(directory as u64) != 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED directory-close-before-file\n");
        return;
    }
    let file = runtime::open(b"/readme.txt", OPEN_READ);
    if file < 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED file-open\n");
        return;
    }
    if runtime::getdents(file as u64, directory_buffer) != -20 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED file-kind\n");
        let _ = runtime::close(file as u64);
        return;
    }
    if runtime::close(file as u64) != 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED file-close\n");
        return;
    }

    let directory = runtime::open(b"/BIN", OPEN_READ | runtime::OPEN_DIRECTORY);
    if directory < 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED directory-reopen\n");
        return;
    }

    // Fill the process-wide descriptor table rather than assuming a fixed
    // number of slots are free after earlier self-tests have run.
    let mut extra_descriptors = [-1i64; runtime::MAX_USER_FILE_DESCRIPTORS];
    let mut extra_count = 0usize;
    loop {
        let opened = runtime::open(b"/readme.txt", OPEN_READ);
        if opened == -24 {
            break;
        }
        if opened < 0 || extra_count == extra_descriptors.len() {
            if opened < 0 {
                write_error(b"SHINU_DIRECTORY_OPEN_ERROR=");
                write_signed_to(STDERR, opened);
                write_error(b"\n");
            } else {
                write_error(b"SHINU_DIRECTORY_EXTRA_CAPACITY_EXCEEDED\n");
            }
            write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED descriptor-allocation\n");
            let _ = runtime::close(directory as u64);
            for descriptor in extra_descriptors.iter().copied() {
                if descriptor >= 0 {
                    let _ = runtime::close(descriptor as u64);
                }
            }
            if opened >= 0 {
                let _ = runtime::close(opened as u64);
            }
            return;
        }
        extra_descriptors[extra_count] = opened;
        extra_count += 1;
    }

    if runtime::close(directory as u64) != 0 {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED directory-close\n");
        for descriptor in extra_descriptors.iter().copied() {
            if descriptor >= 0 { let _ = runtime::close(descriptor as u64); }
        }
        return;
    }
    let reused = runtime::open(b"/readme.txt", OPEN_READ);
    if reused != directory {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED descriptor-reuse\n");
        for descriptor in extra_descriptors.iter().copied() {
            if descriptor >= 0 { let _ = runtime::close(descriptor as u64); }
        }
        if reused >= 0 { let _ = runtime::close(reused as u64); }
        return;
    }
    let mut extra_closes_succeeded = true;
    for descriptor in extra_descriptors.iter().take(extra_count).copied() {
        extra_closes_succeeded &= runtime::close(descriptor as u64) == 0;
    }
    let reused_close = runtime::close(reused as u64);
    if extra_closes_succeeded && reused_close == 0 {
        let _ = runtime::write_all(STDOUT, b"SHINU_DIRECTORY_SYSCALL_SELFTEST_OK\n");
    } else {
        write_error(b"SHINU_DIRECTORY_SELFTEST_FAILED close\n");
    }
}

#[cfg(feature = "qemu-self-test")]
#[inline(never)]
fn run_file_handle_self_test(process_id: u64) -> bool {
    let source = b"/bin/.shinu-fs-selftest/source.txt";
    let copied = b"/bin/.shinu-fs-selftest/copied.txt";
    let renamed = b"/bin/.shinu-fs-selftest/renamed.txt";

    let file = runtime::open(source, runtime::OPEN_WRITE | runtime::OPEN_CREATE);
    let _ = runtime::write_all(STDOUT, b"SHINU_FILE_HANDLE_OPEN_RETURNED\n");
    if file < 3 || runtime::write_all(file as u64, b"alpha") != 5
        || runtime::ftruncate(file as u64, 3) != 0
        || runtime::close(file as u64) != 0
    {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED create-write-truncate\n");
        if file >= 3 { let _ = runtime::close(file as u64); }
        return false;
    }

    let append = runtime::open(source, runtime::OPEN_WRITE | runtime::OPEN_APPEND);
    if append < 3 || runtime::write_all(append as u64, b"ha") != 2
        || runtime::close(append as u64) != 0
    {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED append\n");
        if append >= 3 { let _ = runtime::close(append as u64); }
        return false;
    }
    if runtime::copy(source, copied) != 5 || runtime::copy(source, copied) != -17 {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED copy-collision\n");
        return false;
    }

    let read_only = runtime::open(source, runtime::OPEN_READ);
    if read_only < 3 || runtime::ftruncate(read_only as u64, 1) != -13 {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED truncate-permission\n");
        if read_only >= 3 { let _ = runtime::close(read_only as u64); }
        return false;
    }
    let mut handles = runtime::OpenHandleList::empty();
    if runtime::lsof(source, &mut handles) != 1
        || handles.written != 1
        || handles.required != 1
        || handles.truncated != 0
        || handles.records[0].process_id != process_id
        || handles.records[0].kind != runtime::KIND_FILE
        || handles.records[0].access != runtime::ACCESS_READ
        || runtime::unlink(source) != -16
        || runtime::rename(source, renamed) != -16
    {
        write_error(b"SHINU_OPEN_HANDLE_SELFTEST_FAILED file-owner-or-busy\n");
        let _ = runtime::close(read_only as u64);
        return false;
    }
    if runtime::close(read_only as u64) != 0 || runtime::rename(source, renamed) != 0 {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED close-rename\n");
        return false;
    }

    let writable = runtime::open(renamed, runtime::OPEN_WRITE);
    if writable < 3 || runtime::ftruncate(writable as u64, 2) != 0
        || runtime::ftruncate(writable as u64, 5) != 0
        || runtime::close(writable as u64) != 0
    {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED truncate-extend\n");
        if writable >= 3 { let _ = runtime::close(writable as u64); }
        return false;
    }
    let verify = runtime::open(renamed, runtime::OPEN_READ);
    let mut contents = [0xA5u8; 8];
    if verify < 3 || runtime::read(verify as u64, &mut contents) != 5
        || contents[..5] != [b'a', b'l', 0, 0, 0]
        || runtime::close(verify as u64) != 0
    {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED zero-fill\n");
        if verify >= 3 { let _ = runtime::close(verify as u64); }
        return false;
    }
    if runtime::unlink(copied) != 0 || runtime::unlink(renamed) != 0 {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED unlink\n");
        return false;
    }
    true
}

#[cfg(feature = "qemu-self-test")]
#[inline(never)]
fn run_directory_handle_self_test() -> bool {
    let empty = b"/bin/.shinu-fs-selftest/empty";
    let empty_moved = b"/bin/.shinu-fs-selftest/empty-moved";
    if runtime::mkdir(empty) != 0 {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED mkdir-empty\n");
        return false;
    }

    let directory = runtime::open(empty, runtime::OPEN_READ | runtime::OPEN_DIRECTORY);
    let mut handles = runtime::OpenHandleList::empty();
    if directory < 3 || runtime::lsof(empty, &mut handles) != 1
        || handles.written != 1
        || handles.records[0].process_id != runtime::getpid() as u64
        || handles.records[0].kind != runtime::KIND_DIRECTORY
        || runtime::rmdir(empty) != -16
        || runtime::rename(empty, empty_moved) != -16
    {
        write_error(b"SHINU_OPEN_HANDLE_SELFTEST_FAILED directory-owner-or-busy\n");
        if directory >= 3 { let _ = runtime::close(directory as u64); }
        return false;
    }
    if runtime::close(directory as u64) != 0
        || runtime::rename(empty, empty_moved) != 0
        || runtime::rmdir(empty_moved) != 0
    {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED directory-release\n");
        return false;
    }
    true
}

#[cfg(feature = "qemu-self-test")]
#[inline(never)]
fn run_cwd_component_guard_self_test() -> bool {
    let root = b"/bin/.shinu-fs-selftest";
    let child = b"/bin/.shinu-fs-selftest/child";
    let moved = b"/bin/.shinu-fs-selftest/moved";
    let root_moved = b"/bin/.shinu-fs-selftest-moved";
    let sibling = b"/bin/.shinu-fs-selftest-sibling";
    let sibling_moved = b"/bin/.shinu-fs-selftest-sibling-moved";

    if runtime::mkdir(child) != 0 || runtime::chdir(child) != 0
        || runtime::rename(child, moved) != -16
        || runtime::rename(root, root_moved) != -16
        || runtime::rmdir(child) != -16
    {
        write_error(b"SHINU_CWD_FILESYSTEM_SELFTEST_FAILED exact-or-ancestor-guard\n");
        let _ = runtime::chdir(b"/");
        return false;
    }
    // A sibling sharing the source byte prefix is not an ancestor of this CWD.
    if runtime::mkdir(sibling) != 0
        || runtime::rename(sibling, sibling_moved) != 0
        || runtime::rmdir(sibling_moved) != 0
    {
        write_error(b"SHINU_CWD_FILESYSTEM_SELFTEST_FAILED component-boundary\n");
        let _ = runtime::chdir(b"/");
        return false;
    }
    true
}

#[cfg(feature = "qemu-self-test")]
#[inline(never)]
fn run_cwd_identity_alias_self_test(process_id: u64) -> bool {
    // FAT32 path identity must be independent of long-name spelling and
    // must also work when either side uses the generated 8.3 alias.
    let identity_root = b"/bin/ZzCwdIdentityFixture";
    let identity_root_case = b"/BIN/ZZCWDIDENTITYFIXTURE";
    let identity_root_short = b"/bin/ZZCWDI~1";
    let identity_child = b"/bin/ZzCwdIdentityFixture/Child";
    let identity_child_case = b"/BIN/ZZCWDIDENTITYFIXTURE/CHILD";
    let identity_child_short = b"/bin/ZZCWDI~1/CHILD";
    let identity_moved = b"/bin/ZzCwdIdentityFixtureMoved";

    if runtime::mkdir(identity_root) != 0
        || runtime::mkdir(identity_child) != 0
        || runtime::chdir(identity_child) != 0
    {
        write_error(b"SHINU_CWD_IDENTITY_SELFTEST_FAILED setup\n");
        let _ = runtime::chdir(b"/");
        return false;
    }
    if runtime::rmdir(identity_child_case) != -16
        || runtime::rmdir(identity_child_short) != -16
        || runtime::rename(identity_root_case, identity_moved) != -16
        || runtime::rename(identity_root_short, identity_moved) != -16
    {
        write_error(b"SHINU_CWD_IDENTITY_SELFTEST_FAILED case-or-alias-guard\n");
        let _ = runtime::chdir(b"/");
        return false;
    }

    let mut handles = runtime::OpenHandleList::empty();
    if runtime::lsof(identity_root_case, &mut handles) != 1
        || handles.written != 1
        || handles.records[0].process_id != process_id
        || handles.records[0].kind != runtime::KIND_CWD
    {
        write_error(b"SHINU_CWD_IDENTITY_SELFTEST_FAILED case-lsof\n");
        let _ = runtime::chdir(b"/");
        return false;
    }
    handles = runtime::OpenHandleList::empty();
    if runtime::lsof(identity_root_short, &mut handles) != 1
        || handles.written != 1
        || handles.records[0].process_id != process_id
        || handles.records[0].kind != runtime::KIND_CWD
    {
        write_error(b"SHINU_CWD_IDENTITY_SELFTEST_FAILED alias-lsof\n");
        let _ = runtime::chdir(b"/");
        return false;
    }

    // Store the CWD using its 8.3 spelling too; a long-name query must still
    // find it by the same FAT32 directory identities.
    if runtime::chdir(identity_child_short) != 0 {
        write_error(b"SHINU_CWD_IDENTITY_SELFTEST_FAILED alias-chdir\n");
        let _ = runtime::chdir(b"/");
        return false;
    }
    handles = runtime::OpenHandleList::empty();
    if runtime::lsof(identity_root_case, &mut handles) != 1
        || handles.records[0].process_id != process_id
        || handles.records[0].kind != runtime::KIND_CWD
        || runtime::rename(identity_root_case, identity_moved) != -16
    {
        write_error(b"SHINU_CWD_IDENTITY_SELFTEST_FAILED alias-cwd-long-query\n");
        let _ = runtime::chdir(b"/");
        return false;
    }

    if runtime::chdir(b"/") != 0
        || runtime::rmdir(identity_child) != 0
        || runtime::rmdir(identity_root) != 0
    {
        write_error(b"SHINU_CWD_IDENTITY_SELFTEST_FAILED cleanup\n");
        return false;
    }
    true
}

#[cfg(feature = "qemu-self-test")]
#[inline(never)]
fn run_cwd_ancestor_lsof_self_test(process_id: u64) -> bool {
    let root = b"/bin/.shinu-fs-selftest";
    let child = b"/bin/.shinu-fs-selftest/child";
    let moved = b"/bin/.shinu-fs-selftest/moved";

    // The alias fixture above leaves this process at /. Restore the original
    // nested CWD before checking the pre-existing lsof ancestry regression.
    if runtime::chdir(child) != 0 {
        write_error(b"SHINU_CWD_FILESYSTEM_SELFTEST_FAILED restore-cwd\n");
        let _ = runtime::chdir(b"/");
        return false;
    }
    let mut handles = runtime::OpenHandleList::empty();
    let result = runtime::lsof(root, &mut handles);
    let mut found_cwd = false;
    for record in handles.records.iter().take(handles.written as usize) {
        if record.process_id == process_id && record.kind == runtime::KIND_CWD {
            found_cwd = true;
        }
    }
    if result < 0 || !found_cwd {
        write_error(b"SHINU_CWD_FILESYSTEM_SELFTEST_FAILED lsof\n");
        let _ = runtime::chdir(b"/");
        return false;
    }
    if runtime::chdir(b"/") != 0 || runtime::rename(child, moved) != 0
        || runtime::rmdir(moved) != 0
        || runtime::unlink(root) != -21
        || runtime::rmdir(b"/") != -22
        || runtime::rmdir(root) != 0
    {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED cleanup-or-errors\n");
        return false;
    }
    true
}

#[cfg(feature = "qemu-self-test")]
#[inline(never)]
fn run_filesystem_mutation_self_test() {
    let root = b"/bin/.shinu-fs-selftest";
    if runtime::mkdir(root) != 0 || runtime::mkdir(root) != -17 {
        write_error(b"SHINU_FILESYSTEM_SELFTEST_FAILED mkdir\n");
        return;
    }

    let process_id = runtime::getpid() as u64;
    let _ = runtime::write_all(STDOUT, b"SHINU_FILESYSTEM_MUTATION_BEGIN\n");
    if !run_file_handle_self_test(process_id) {
        return;
    }
    let _ = runtime::write_all(STDOUT, b"SHINU_FILE_HANDLE_SELFTEST_OK\n");
    if !run_directory_handle_self_test() {
        return;
    }
    let _ = runtime::write_all(STDOUT, b"SHINU_DIRECTORY_HANDLE_SELFTEST_OK\n");
    if !run_cwd_component_guard_self_test()
        || !run_cwd_identity_alias_self_test(process_id)
        || !run_cwd_ancestor_lsof_self_test(process_id)
    {
        return;
    }

    let markers = b"SHINU_OPEN_HANDLE_SELFTEST_OK\nSHINU_FILESYSTEM_MUTATION_SELFTEST_OK\n";
    if runtime::write_all(STDOUT, markers) != markers.len() as i64 {
        write_error(b"SHINU_FILESYSTEM_MUTATION_MARKER_WRITE_FAILED\n");
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(argc: usize, argv: *const *const u8) -> i64 {
    let terminal_managed_input = argc > 1 && !argv.is_null() && {
        let marker = unsafe { *argv.add(1) };
        !marker.is_null() && argument_equals(marker, b"--terminal-managed-input")
    };
    // The graphical terminal owns pipe-backed input, not the kernel TTY.
    // Boot-time QEMU self-tests exercise the canonical TTY and global input
    // focus, so they belong to the initial console shell only.
    #[cfg(feature = "qemu-self-test")]
    if !terminal_managed_input {
        run_qemu_self_test();
        run_directory_syscall_self_test();
        run_filesystem_mutation_self_test();
    }

    let shell_cpu = runtime::current_cpu_id();
    if shell_cpu > 0 {
        let _ = runtime::write_all(STDOUT, b"SHINU_SMP_USER_SHELL_AP=1\n");
    }
    let _ = runtime::write_all(STDOUT, b"Shinu user shell\nSHINU_USER_SHELL_READY\n");
    let mut cross_cpu_input_reported = false;
    let mut last_status = 0i64;
    let buffers = unsafe { &mut *SHELL_BUFFERS.0.get() };
    let input = &mut buffers.input;
    let read_ahead = &mut buffers.read_ahead;
    let read_ahead_start = &mut buffers.read_ahead_start;
    let read_ahead_end = &mut buffers.read_ahead_end;
    let command_buffers = &mut buffers.command_buffers;
    let pipeline_arguments = &mut buffers.pipeline_arguments;
    let argument_counts = &mut buffers.argument_counts;
    let path = &mut buffers.path;

    loop {
        let _ = runtime::write_all(STDOUT, b"shinu$ ");
        let length = match read_line(input, read_ahead, read_ahead_start, read_ahead_end) {
            Ok(length) => length,
            Err(error) if error == -4 => {
                let signal = runtime::take_signal();
                if signal == runtime::PROCESS_SIGNAL_SIGINT as i64 {
                    write_error(b"^C\n");
                    #[cfg(feature = "qemu-self-test")]
                    write_error(b"SHINU_SHELL_PROMPT_INTERRUPT_OK\n");
                    last_status = 130;
                } else {
                    write_error(b"sh: input error (errno ");
                    write_signed(error);
                    write_error(b")\n");
                    last_status = error;
                }
                continue;
            }
            Err(error) => {
                write_error(b"sh: input error (errno ");
                write_signed(error);
                write_error(b")\n");
                last_status = error;
                continue;
            }
        };
        if length > 0 && shell_cpu > 0 && !cross_cpu_input_reported {
            let _ = runtime::write_all(STDOUT, b"SHINU_SMP_CROSS_CPU_INPUT_OK\n");
            cross_cpu_input_reported = true;
        }
        if length == 0 {
            continue;
        }
        COMMAND_ERROR.store(false, Ordering::Relaxed);

        let (command_length, background) = match runtime::split_background(&input[..length]) {
            Ok(result) => result,
            Err(error) => {
                let message = match error {
                    runtime::PipelineSplitError::UnmatchedQuote => b"sh: unmatched quote\n" as &[u8],
                    runtime::PipelineSplitError::EmptyCommand => b"sh: empty background command\n",
                    runtime::PipelineSplitError::InvalidBackgroundOperator => b"sh: use a single trailing '&' for background execution\n",
                    runtime::PipelineSplitError::TooManyCommands => b"sh: invalid background command\n",
                };
                write_error(message);
                last_status = -1;
                continue;
            }
        };
        let command_count = match parse_pipeline(
            input, command_length, command_buffers, pipeline_arguments, argument_counts,
        ) {
            Ok(count) => count,
            Err(error) => {
                let message = match error {
                    ParseError::TooManyArguments => b"sh: too many arguments\n" as &[u8],
                    ParseError::UnmatchedQuote => b"sh: unmatched quote\n",
                    ParseError::OverlongToken => b"sh: argument is too long\n",
                    ParseError::EmptyPipelineCommand => b"sh: empty pipeline command\n",
                    ParseError::TooManyPipelineCommands => b"sh: pipelines support at most four commands\n",
                    ParseError::InvalidBackgroundOperator => b"sh: use a single trailing '&' for background execution\n",
                };
                write_error(message);
                last_status = -1;
                continue;
            }
        };
        if command_count == 0 { continue; }
        if command_count > 1 {
            if background {
                write_error(b"sh: background pipelines are not supported\n");
                continue;
            }
            last_status = execute_pipeline(
                pipeline_arguments,
                argument_counts,
                command_count,
                path,
                terminal_managed_input,
            );
            continue;
        }
        let arguments = &pipeline_arguments[0];
        let count = argument_counts[0];
        if command_argument(arguments, 0).is_empty() {
            write_error(b"sh: empty command\n");
            last_status = -1;
            continue;
        }
        if background && is_builtin_command(arguments[0]) {
            write_error(b"sh: built-ins cannot run in the background\n");
            last_status = -1;
            continue;
        }

        let mut command_status = 0i64;
        if argument_equals(arguments[0], b"help") {
            print_help();
        } else if argument_equals(arguments[0], b"clear") {
            if count != 1 { write_error(b"Usage: clear\n"); } else { execute_clear(); }
        } else if argument_equals(arguments[0], b"sysinfo") {
            if count != 1 { write_error(b"Usage: sysinfo\n"); } else { execute_sysinfo(); }
        } else if argument_equals(arguments[0], b"status") {
            if count != 1 {
                write_error(b"Usage: status\n");
                command_status = -22;
            } else {
                let _ = runtime::write_all(STDOUT, b"last status: ");
                write_signed(last_status);
                let _ = runtime::write_all(STDOUT, b"\n");
            }
        } else if argument_equals(arguments[0], b"exit") {
            if count != 1 {
                write_error(b"Usage: exit\n");
                command_status = -22;
            } else {
                return 0;
            }
        } else if argument_equals(arguments[0], b"desktop") {
            command_status = execute_desktop(count);
        } else if argument_equals(arguments[0], b"reboot") {
            if count != 1 {
                write_error(b"Usage: reboot\n");
                command_status = -22;
            } else {
                command_status = runtime::power_transition(true);
                if command_status < 0 {
                    write_power_error(command_status);
                }
            }
        } else if argument_equals(arguments[0], b"poweroff") {
            if count != 1 {
                write_error(b"Usage: poweroff\n");
                command_status = -22;
            } else {
                command_status = runtime::power_transition(false);
                if command_status < 0 {
                    write_power_error(command_status);
                }
            }
        } else if argument_equals(arguments[0], b"echo") {
            execute_echo(arguments, count);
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
                execute_cd(command_argument(arguments, 1));
            }
        } else if argument_equals(arguments[0], b"cat") {
            if count != 2 {
                write_error(b"Usage: cat <path>\n");
            } else {
                execute_cat(command_argument(arguments, 1));
            }
        } else if argument_equals(arguments[0], b"ls") {
            if count > 2 {
                write_error(b"Usage: ls [path]\n");
            } else if count == 1 {
                execute_ls(b".");
            } else {
                execute_ls(command_argument(arguments, 1));
            }
        } else if argument_equals(arguments[0], b"touch") {
            if count != 2 { write_error(b"Usage: touch <path>\n"); }
            else { execute_touch(command_argument(arguments, 1)); }
        } else if argument_equals(arguments[0], b"write") {
            if count != 3 { write_error(b"Usage: write <path> <text>\n"); }
            else { execute_write(command_argument(arguments, 1), command_argument(arguments, 2), false); }
        } else if argument_equals(arguments[0], b"append") {
            if count != 3 { write_error(b"Usage: append <path> <text>\n"); }
            else { execute_write(command_argument(arguments, 1), command_argument(arguments, 2), true); }
        } else if argument_equals(arguments[0], b"truncate") {
            if count != 3 { write_error(b"Usage: truncate <path> <size>\n"); }
            else { execute_truncate(command_argument(arguments, 1), command_argument(arguments, 2)); }
        } else if argument_equals(arguments[0], b"mkdir") {
            if count != 2 { write_error(b"Usage: mkdir <path>\n"); }
            else { execute_mkdir(command_argument(arguments, 1)); }
        } else if argument_equals(arguments[0], b"rm") {
            if count != 2 { write_error(b"Usage: rm <path>\n"); }
            else { execute_unlink(command_argument(arguments, 1)); }
        } else if argument_equals(arguments[0], b"rmdir") {
            if count != 2 { write_error(b"Usage: rmdir <path>\n"); }
            else { execute_rmdir(command_argument(arguments, 1)); }
        } else if argument_equals(arguments[0], b"mv") {
            if count != 3 { write_error(b"Usage: mv <source> <destination>\n"); }
            else { execute_rename(command_argument(arguments, 1), command_argument(arguments, 2)); }
        } else if argument_equals(arguments[0], b"cp") {
            if count != 3 { write_error(b"Usage: cp <source> <destination>\n"); }
            else { execute_copy(command_argument(arguments, 1), command_argument(arguments, 2)); }
        } else if argument_equals(arguments[0], b"lsof") {
            if count > 2 { write_error(b"Usage: lsof [path]\n"); }
            else if count == 1 { execute_lsof(b"."); }
            else { execute_lsof(command_argument(arguments, 1)); }
        } else if argument_equals(arguments[0], b"jobs") {
            if count != 1 { write_error(b"Usage: jobs\n"); } else { execute_jobs(); }
        } else if argument_equals(arguments[0], b"wait") {
            command_status = execute_wait(arguments, count);
        } else if argument_equals(arguments[0], b"kill") {
            execute_kill(arguments, count);
        } else {
            command_status = execute_external(
                arguments,
                count,
                path,
                background,
                terminal_managed_input,
            );
        }
        last_status = if COMMAND_ERROR.load(Ordering::Relaxed) && command_status == 0 {
            -1
        } else {
            command_status
        };
    }
}
