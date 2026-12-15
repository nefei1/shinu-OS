#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use shinu_userland::{
    close, create_temporary_file, discard_temporary_file, getpid, open, publish_temporary_file,
    read, write_all, TemporaryPublicationResult, OPEN_READ, PUBLICATION_NOT_PUBLISHED,
    PUBLICATION_PUBLISHED, PUBLICATION_PUBLISHED_WITH_BACKUP, PUBLICATION_RECOVERY_REQUIRED,
    PUBLICATION_FLAG_BACKUP_PRESENT, PUBLICATION_FLAG_BACKUP_STATE_UNKNOWN,
    PUBLICATION_FLAG_STAGED_PRESENT, PUBLICATION_FLAG_STAGED_STATE_UNKNOWN,
    PUBLICATION_FLAG_TARGET_PRESENT, PUBLICATION_FLAG_TARGET_STATE_UNKNOWN, STDERR, STDIN, STDOUT,
};

#[path = "../../../abi/editor_document.rs"]
mod editor_document;
use editor_document::{Document, DocumentError, MAX_DOCUMENT_BYTES};

const ERROR_NOT_FOUND: i64 = -2;
const ERROR_ALREADY_EXISTS: i64 = -17;
static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn write_output(bytes: &[u8]) {
    let _ = write_all(STDOUT, bytes);
}

fn write_error(bytes: &[u8]) {
    let _ = write_all(STDERR, bytes);
}

fn write_number(mut value: usize) {
    let mut buffer = [0u8; 20];
    let mut length = 0usize;
    loop {
        buffer[length] = b'0' + (value % 10) as u8;
        length += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for index in (0..length).rev() {
        let _ = write_all(STDOUT, &buffer[index..=index]);
    }
}

fn read_line(buffer: &mut [u8; 256]) -> Result<Option<usize>, i64> {
    let mut length = 0usize;
    loop {
        if length == buffer.len() {
            return Err(-22);
        }
        let count = read(STDIN, &mut buffer[length..]);
        if count < 0 {
            return Err(count);
        }
        if count == 0 {
            return if length == 0 {
                Ok(None)
            } else {
                Ok(Some(length))
            };
        }
        length += count as usize;
        if buffer[..length].contains(&b'\n') {
            break;
        }
    }
    if length > 0 && buffer[length - 1] == b'\n' {
        length -= 1;
    }
    if length > 0 && buffer[length - 1] == b'\r' {
        length -= 1;
    }
    Ok(Some(length))
}

fn load_document(path: &[u8]) -> Result<Document, i64> {
    let descriptor = open(path, OPEN_READ);
    if descriptor == ERROR_NOT_FOUND {
        return Document::from_bytes(b"", false).map_err(DocumentError::errno);
    }
    if descriptor < 0 {
        return Err(descriptor);
    }

    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(MAX_DOCUMENT_BYTES)
        .map_err(|_| -12)?;
    let mut buffer = [0u8; 256];
    loop {
        let count = read(descriptor as u64, &mut buffer);
        if count < 0 {
            let _ = close(descriptor as u64);
            return Err(count);
        }
        if count == 0 {
            break;
        }
        let count = count as usize;
        if bytes.len().saturating_add(count) > MAX_DOCUMENT_BYTES {
            let _ = close(descriptor as u64);
            return Err(-27);
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    let close_result = close(descriptor as u64);
    if close_result < 0 {
        return Err(close_result);
    }
    Document::from_bytes(&bytes, true).map_err(DocumentError::errno)
}

fn parse_number(input: &[u8]) -> Option<usize> {
    if input.is_empty() {
        return None;
    }
    let mut value = 0usize;
    for byte in input {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add((*byte - b'0') as usize)?;
    }
    Some(value)
}

fn trim_ascii(input: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = input.len();
    while start < end && input[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && input[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &input[start..end]
}

fn split_first_token(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let input = trim_ascii(input);
    if input.is_empty() {
        return None;
    }
    match input.iter().position(|byte| byte.is_ascii_whitespace()) {
        Some(index) => Some((&input[..index], &input[index..])),
        None => Some((input, &[])),
    }
}

fn payload_after<'a>(command: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    if command.len() > name.len()
        && command[..name.len()].eq_ignore_ascii_case(name)
        && command[name.len()].is_ascii_whitespace()
    {
        Some(&command[name.len() + 1..])
    } else {
        None
    }
}

fn print_document(document: &Document, first: usize, last: usize) -> Result<(), i64> {
    if first == 0 || first > last || last > document.line_count() {
        return Err(-22);
    }
    for line_number in first..=last {
        let (start, content_end, _) = document.line_bounds(line_number).ok_or(-5)?;
        write_number(line_number);
        write_output(b": ");
        write_output(&document.bytes()[start..content_end]);
        write_output(b"\n");
    }
    Ok(())
}

fn make_temporary_path(
    target: &[u8],
    process_id: u64,
    sequence: u64,
    output: &mut [u8; 256],
) -> Result<usize, i64> {
    let parent_separator = target.iter().rposition(|byte| *byte == b'/');
    let parent = match parent_separator {
        Some(0) => &target[..1],
        Some(index) => &target[..index],
        None => &[][..],
    };
    let mut length = 0usize;
    if !parent.is_empty() {
        output[..parent.len()].copy_from_slice(parent);
        length += parent.len();
        if parent != b"/" {
            output[length] = b'/';
            length += 1;
        }
    }
    let prefix = b".shinu-tmp-";
    if length + prefix.len() >= output.len() {
        return Err(-36);
    }
    output[length..length + prefix.len()].copy_from_slice(prefix);
    length += prefix.len();

    for (index, value) in [process_id, sequence].into_iter().enumerate() {
        let mut digits = [0u8; 20];
        let mut count = 0usize;
        let mut remaining = value;
        loop {
            digits[count] = b'0' + (remaining % 10) as u8;
            count += 1;
            remaining /= 10;
            if remaining == 0 {
                break;
            }
        }
        let separator_length = if index == 0 { 1 } else { 0 };
        if length + count + separator_length > 255 {
            return Err(-36);
        }
        for digit in digits[..count].iter().rev() {
            output[length] = *digit;
            length += 1;
        }
        if index == 0 {
            output[length] = b'-';
            length += 1;
        }
    }
    Ok(length)
}

fn report_path_state(label: &[u8], present_flag: u32, unknown_flag: u32, flags: u32) {
    write_error(label);
    if flags & present_flag != 0 {
        write_error(b"present\n");
    } else if flags & unknown_flag != 0 {
        write_error(b"unknown\n");
    } else {
        write_error(b"absent\n");
    }
}

fn discard_pending_temporary(path: &[u8; 256], length: &mut usize) -> Result<(), i64> {
    if *length == 0 {
        return Ok(());
    }
    let result = discard_temporary_file(&path[..*length]);
    if result < 0 {
        return Err(result);
    }
    *length = 0;
    Ok(())
}

fn save_document(
    document: &mut Document,
    target: &[u8],
    pending_temporary_path: &mut [u8; 256],
    pending_temporary_length: &mut usize,
) -> Result<bool, i64> {
    if document.recovery_required() {
        write_error(b"edit: resolve the reported recovery paths before another save\n");
        return Err(-16);
    }
    if !document.is_dirty() {
        write_output(b"edit: no changes\n");
        return Ok(true);
    }
    discard_pending_temporary(pending_temporary_path, pending_temporary_length)?;

    let mut temporary_path = [0u8; 256];
    let process_id = getpid().max(0) as u64;
    let mut descriptor = -1i64;
    let mut temporary_length = 0usize;
    for _ in 0..8 {
        let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        temporary_length =
            make_temporary_path(target, process_id, sequence, &mut temporary_path)?;
        descriptor = create_temporary_file(&temporary_path[..temporary_length]);
        if descriptor >= 0 {
            break;
        }
        if descriptor != ERROR_ALREADY_EXISTS {
            return Err(descriptor);
        }
    }
    if descriptor < 0 {
        return Err(descriptor);
    }

    let expected_length = document.bytes().len() as i64;
    let write_result = write_all(descriptor as u64, document.bytes());
    let close_result = close(descriptor as u64);
    if write_result != expected_length || close_result < 0 {
        let discard_result = discard_temporary_file(&temporary_path[..temporary_length]);
        if discard_result < 0 {
            pending_temporary_path[..temporary_length]
                .copy_from_slice(&temporary_path[..temporary_length]);
            *pending_temporary_length = temporary_length;
            write_error(b"edit: failed staging file retained for process-exit cleanup\n");
        }
        return Err(if write_result < 0 {
            write_result
        } else if write_result != expected_length {
            -5
        } else {
            close_result
        });
    }

    let mut publication = TemporaryPublicationResult::empty();
    let result = publish_temporary_file(
        &temporary_path[..temporary_length],
        target,
        &mut publication,
    );
    if result < 0 {
        pending_temporary_path[..temporary_length]
            .copy_from_slice(&temporary_path[..temporary_length]);
        *pending_temporary_length = temporary_length;
        return Err(result);
    }

    match publication.outcome {
        PUBLICATION_PUBLISHED => {
            *pending_temporary_length = 0;
            document.mark_saved();
            write_output(b"edit: saved\n");
            Ok(true)
        }
        PUBLICATION_PUBLISHED_WITH_BACKUP => {
            *pending_temporary_length = 0;
            document.mark_saved();
            write_output(b"edit: saved; previous version retained at ");
            if publication.backup_path_length != 0 {
                write_output(
                    &publication.backup_path[..publication.backup_path_length as usize],
                );
                write_output(b"\n");
            } else {
                write_error(b"edit: backup path could not be verified\n");
            }
            if publication.flags & PUBLICATION_FLAG_BACKUP_STATE_UNKNOWN != 0 {
                write_error(b"edit: backup state is unknown; preserve the candidate path\n");
            }
            Ok(true)
        }
        PUBLICATION_NOT_PUBLISHED => {
            pending_temporary_path[..temporary_length]
                .copy_from_slice(&temporary_path[..temporary_length]);
            *pending_temporary_length = temporary_length;
            write_error(
                b"edit: original is unchanged; staged file retained. Retry save or quit!\n",
            );
            Ok(false)
        }
        PUBLICATION_RECOVERY_REQUIRED => {
            *pending_temporary_length = 0;
            document.mark_recovery_required();
            write_error(b"edit: publication requires manual recovery; candidate files retained\n");
            if publication.temporary_path_length != 0 {
                write_error(b"staged candidate: ");
                write_error(
                    &publication.temporary_path[..publication.temporary_path_length as usize],
                );
                write_error(b"\n");
            }
            if publication.backup_path_length != 0 {
                write_error(b"backup candidate: ");
                write_error(
                    &publication.backup_path[..publication.backup_path_length as usize],
                );
                write_error(b"\n");
            }
            write_error(b"target path: ");
            write_error(&publication.target_path[..publication.target_path_length as usize]);
            write_error(b"\n");
            report_path_state(
                b"target state: ",
                PUBLICATION_FLAG_TARGET_PRESENT,
                PUBLICATION_FLAG_TARGET_STATE_UNKNOWN,
                publication.flags,
            );
            report_path_state(
                b"staged state: ",
                PUBLICATION_FLAG_STAGED_PRESENT,
                PUBLICATION_FLAG_STAGED_STATE_UNKNOWN,
                publication.flags,
            );
            report_path_state(
                b"backup state: ",
                PUBLICATION_FLAG_BACKUP_PRESENT,
                PUBLICATION_FLAG_BACKUP_STATE_UNKNOWN,
                publication.flags,
            );
            Ok(false)
        }
        _ => Err(-5),
    }
}

fn print_help() {
    write_output(
        b"Commands:\n  print [START [END]]  print numbered lines (1-based)\n  append TEXT          append one line\n  insert LINE TEXT     insert before line LINE (1-based)\n  delete LINE          delete line LINE (1-based)\n  save                 save the document\n  quit                 quit only when unchanged\n  quit!                discard unsaved in-memory changes and quit\n  help                 show this help\n",
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(argc: usize, argv: *const *const u8) -> i64 {
    if argc != 2 || argv.is_null() {
        write_error(b"Usage: edit PATH\n");
        return 2;
    }
    let argument = unsafe { *argv.add(1) };
    if argument.is_null() {
        write_error(b"edit: missing path\n");
        return 2;
    }
    let mut target = [0u8; 256];
    let mut target_length = 0usize;
    while target_length < target.len() {
        let byte = unsafe { argument.add(target_length).read() };
        if byte == 0 {
            break;
        }
        target[target_length] = byte;
        target_length += 1;
    }
    if target_length == 0 || target_length == target.len() {
        write_error(b"edit: invalid or overlong path\n");
        return 2;
    }

    let mut document = match load_document(&target[..target_length]) {
        Ok(document) => document,
        Err(error) => {
            write_error(b"edit: cannot load file (errno ");
            write_number(error.unsigned_abs() as usize);
            write_error(b")\n");
            return 1;
        }
    };
    write_output(b"Shinu line editor. Type 'help' for commands.\n");
    write_output(b"Loaded ");
    write_number(document.line_count());
    write_output(b" lines; ");
    write_number(document.bytes().len());
    write_output(b" bytes.\n");

    let mut pending_temporary_path = [0u8; 256];
    let mut pending_temporary_length = 0usize;
    let mut input = [0u8; 256];
    loop {
        write_output(b"edit> ");
        let length = match read_line(&mut input) {
            Ok(Some(length)) => length,
            Ok(None) => {
                if document.is_dirty() {
                    write_error(b"edit: input closed; unsaved changes will be discarded\n");
                }
                return 0;
            }
            Err(error) => {
                write_error(b"edit: input error\n");
                return if error == -1 { 0 } else { 1 };
            }
        };
        let command = &input[..length];
        if command.is_empty() {
            continue;
        }

        if command == b"help" {
            print_help();
        } else if command == b"print" {
            if document.line_count() != 0 {
                if let Err(error) = print_document(&document, 1, document.line_count()) {
                    write_error(b"edit: cannot print document\n");
                    write_number(error.unsigned_abs() as usize);
                    write_error(b"\n");
                }
            }
        } else if let Some(arguments) = payload_after(command, b"print") {
            let arguments = trim_ascii(arguments);
            let Some((first, rest)) = split_first_token(arguments) else {
                write_error(b"Usage: print [START [END]]\n");
                continue;
            };
            let Some(first_line) = parse_number(first) else {
                write_error(b"Usage: print [START [END]]\n");
                continue;
            };
            let range = trim_ascii(rest);
            let last_line = if range.is_empty() {
                first_line
            } else if let Some((last, extra)) = split_first_token(range) {
                if !trim_ascii(extra).is_empty() {
                    write_error(b"Usage: print [START [END]]\n");
                    continue;
                }
                match parse_number(last) {
                    Some(value) => value,
                    None => {
                        write_error(b"Usage: print [START [END]]\n");
                        continue;
                    }
                }
            } else {
                write_error(b"Usage: print [START [END]]\n");
                continue;
            };
            if let Err(error) = print_document(&document, first_line, last_line) {
                write_error(b"edit: invalid line range (errno ");
                write_number(error.unsigned_abs() as usize);
                write_error(b")\n");
            }
        } else if let Some(text) = payload_after(command, b"append") {
            if let Err(error) = document.append_line(text) {
                write_error(b"edit: append failed (errno ");
                write_number(error.errno().unsigned_abs() as usize);
                write_error(b")\n");
            }
        } else if let Some(arguments) = payload_after(command, b"insert") {
            let Some(separator) = arguments.iter().position(|byte| byte.is_ascii_whitespace()) else {
                write_error(b"Usage: insert LINE TEXT\n");
                continue;
            };
            let Some(line_number) = parse_number(&arguments[..separator]) else {
                write_error(b"Usage: insert LINE TEXT\n");
                continue;
            };
            let text = &arguments[separator + 1..];
            if let Err(error) = document.insert_line(line_number, text) {
                write_error(b"edit: insert failed (errno ");
                write_number(error.errno().unsigned_abs() as usize);
                write_error(b")\n");
            }
        } else if let Some(number) = payload_after(command, b"delete") {
            let number = trim_ascii(number);
            let Some(line_number) = parse_number(number) else {
                write_error(b"Usage: delete LINE\n");
                continue;
            };
            if let Err(error) = document.delete_line(line_number) {
                write_error(b"edit: delete failed (errno ");
                write_number(error.errno().unsigned_abs() as usize);
                write_error(b")\n");
            }
        } else if command == b"save" {
            if let Err(error) = save_document(
                &mut document,
                &target[..target_length],
                &mut pending_temporary_path,
                &mut pending_temporary_length,
            ) {
                write_error(b"edit: save failed (errno ");
                write_number(error.unsigned_abs() as usize);
                write_error(b")\n");
            }
        } else if command == b"quit" {
            if document.is_dirty() {
                write_error(b"edit: unsaved changes; use save or quit!\n");
            } else {
                return 0;
            }
        } else if command == b"quit!" {
            if pending_temporary_length != 0 {
                if discard_pending_temporary(
                    &pending_temporary_path,
                    &mut pending_temporary_length,
                )
                .is_err()
                {
                    write_error(b"edit: staged file will be handled by process-exit cleanup\n");
                }
            }
            if document.recovery_required() {
                write_error(b"edit: retained recovery artifacts were not removed\n");
            }
            return 0;
        } else {
            write_error(b"edit: unknown command; type help\n");
        }
    }
}
