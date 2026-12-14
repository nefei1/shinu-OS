#![no_std]
#![no_main]

use core::sync::atomic::{AtomicU64, Ordering};

use shinu_userland::{
    close, create_temporary_file, discard_temporary_file, getpid, open, publish_temporary_file,
    read, write_all, TemporaryPublicationResult, Vec, OPEN_READ, STDIN, STDERR, STDOUT,
    PUBLICATION_NOT_PUBLISHED, PUBLICATION_PUBLISHED, PUBLICATION_PUBLISHED_WITH_BACKUP,
    PUBLICATION_RECOVERY_REQUIRED, PUBLICATION_FLAG_BACKUP_PRESENT,
    PUBLICATION_FLAG_BACKUP_STATE_UNKNOWN, PUBLICATION_FLAG_STAGED_PRESENT,
    PUBLICATION_FLAG_STAGED_STATE_UNKNOWN, PUBLICATION_FLAG_TARGET_PRESENT,
    PUBLICATION_FLAG_TARGET_STATE_UNKNOWN,
};

const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_LINES: usize = 1024;
const MAX_LINE_LENGTH: usize = 255;
const ERROR_NOT_FOUND: i64 = -2;
const ERROR_ALREADY_EXISTS: i64 = -17;

static TEMPORARY_SEQUENCE: AtomicU64 = AtomicU64::new(1);

struct Document {
    bytes: Vec<u8>,
    modified: bool,
    recovery_required: bool,
}

impl Document {
    fn new() -> Result<Self, i64> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(MAX_FILE_BYTES).map_err(|_| -12)?;
        Ok(Self {
            bytes,
            modified: false,
            recovery_required: false,
        })
    }

    fn line_count(&self) -> usize {
        if self.bytes.is_empty() {
            return 0;
        }
        let newlines = self.bytes.iter().filter(|byte| **byte == b'\n').count();
        newlines
            + if self.bytes.last() != Some(&b'\n') {
                1
            } else {
                0
            }
    }

    fn line_bounds(&self, requested: usize) -> Option<(usize, usize, usize)> {
        let mut line = 0usize;
        let mut start = 0usize;
        for (offset, byte) in self.bytes.iter().enumerate() {
            if *byte == b'\n' {
                if line == requested {
                    return Some((start, offset, offset + 1));
                }
                line += 1;
                start = offset + 1;
            }
        }
        if line == requested && start < self.bytes.len() {
            Some((start, self.bytes.len(), self.bytes.len()))
        } else {
            None
        }
    }

    fn validate(&self) -> Result<(), i64> {
        if self.bytes.len() > MAX_FILE_BYTES || self.line_count() > MAX_LINES {
            return Err(-27);
        }
        for index in 0..self.line_count() {
            let (start, end, _) = self.line_bounds(index).ok_or(-5)?;
            if end - start > MAX_LINE_LENGTH {
                return Err(-27);
            }
        }
        Ok(())
    }

    fn insert_line(&mut self, index: usize, line: &[u8]) -> Result<(), i64> {
        let line_count = self.line_count();
        if index > line_count || line.len() > MAX_LINE_LENGTH || line.contains(&b'\n') {
            return Err(-22);
        }
        if line_count >= MAX_LINES {
            return Err(-27);
        }

        let mut insertion = [0u8; MAX_LINE_LENGTH + 2];
        let mut insertion_length = 0usize;
        let offset;
        if index == line_count {
            offset = self.bytes.len();
            if !self.bytes.is_empty() && self.bytes.last() != Some(&b'\n') {
                insertion[0] = b'\n';
                insertion_length = 1;
            }
        } else {
            offset = self.line_bounds(index).ok_or(-5)?.0;
        }
        insertion[insertion_length..insertion_length + line.len()].copy_from_slice(line);
        insertion_length += line.len();
        insertion[insertion_length] = b'\n';
        insertion_length += 1;

        let new_length = self.bytes.len().checked_add(insertion_length).ok_or(-27)?;
        if new_length > MAX_FILE_BYTES {
            return Err(-27);
        }
        self.bytes.try_reserve(insertion_length).map_err(|_| -12)?;
        let old_length = self.bytes.len();
        self.bytes.resize(new_length, 0);
        self.bytes
            .copy_within(offset..old_length, offset + insertion_length);
        self.bytes[offset..offset + insertion_length]
            .copy_from_slice(&insertion[..insertion_length]);
        self.modified = true;
        Ok(())
    }

    fn delete_line(&mut self, index: usize) -> Result<(), i64> {
        let (start, _, end) = self.line_bounds(index).ok_or(-22)?;
        let removed = end - start;
        let old_length = self.bytes.len();
        self.bytes.copy_within(end..old_length, start);
        self.bytes.truncate(old_length - removed);
        self.modified = true;
        Ok(())
    }
}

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
        let result = read(STDIN, &mut buffer[length..]);
        if result < 0 {
            return Err(result);
        }
        if result == 0 {
            return if length == 0 {
                Ok(None)
            } else {
                Ok(Some(length))
            };
        }
        length += result as usize;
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
    let mut document = Document::new()?;
    let descriptor = open(path, OPEN_READ);
    if descriptor == ERROR_NOT_FOUND {
        return Ok(document);
    }
    if descriptor < 0 {
        return Err(descriptor);
    }

    let mut buffer = [0u8; 256];
    loop {
        let result = read(descriptor as u64, &mut buffer);
        if result < 0 {
            let _ = close(descriptor as u64);
            return Err(result);
        }
        if result == 0 {
            break;
        }
        let count = result as usize;
        if document.bytes.len().saturating_add(count) > MAX_FILE_BYTES {
            let _ = close(descriptor as u64);
            return Err(-27);
        }
        document.bytes.extend_from_slice(&buffer[..count]);
    }
    let close_result = close(descriptor as u64);
    if close_result < 0 {
        return Err(close_result);
    }
    document.validate()?;
    Ok(document)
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

fn split_arguments(input: &[u8]) -> (&[u8], &[u8]) {
    let separator = input.iter().position(|byte| byte.is_ascii_whitespace());
    match separator {
        Some(index) => {
            let mut start = index;
            while start < input.len() && input[start].is_ascii_whitespace() {
                start += 1;
            }
            (&input[..index], &input[start..])
        }
        None => (input, &[]),
    }
}

fn print_document(document: &Document, first: usize, last: usize) {
    let count = document.line_count();
    if first > last || last > count {
        write_error(b"edit: invalid line range\n");
        return;
    }
    for index in first..last {
        let Some((start, end, _)) = document.line_bounds(index) else {
            write_error(b"edit: internal line index error\n");
            return;
        };
        write_number(index + 1);
        write_output(b": ");
        write_output(&document.bytes[start..end]);
        write_output(b"\n");
    }
}

fn collect_lines(document: &mut Document, mut insertion_index: usize) -> Result<(), i64> {
    let mut input = [0u8; 256];
    loop {
        write_output(b" ... ");
        let Some(length) = read_line(&mut input)? else {
            return Err(-1);
        };
        if &input[..length] == b"." {
            break;
        }
        let line = if &input[..length] == b".." {
            &b"."[..]
        } else {
            &input[..length]
        };
        document.insert_line(insertion_index, line)?;
        insertion_index += 1;
    }
    Ok(())
}

fn make_temporary_path(
    target: &[u8],
    process_id: u64,
    sequence: u64,
    output: &mut [u8; 256],
) -> Result<usize, i64> {
    let separator = target.iter().rposition(|byte| *byte == b'/');
    let parent = match separator {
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
        if length + count + separator_length > output.len() {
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
    if length > 255 {
        return Err(-36);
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

fn save_document(
    document: &mut Document,
    target: &[u8],
    pending_temporary_path: &mut [u8; 256],
    pending_temporary_length: &mut usize,
) -> Result<bool, i64> {
    if document.recovery_required {
        write_error(b"edit: resolve the reported recovery paths before another save\n");
        return Err(-16);
    }
    if *pending_temporary_length != 0 {
        let result = discard_temporary_file(&pending_temporary_path[..*pending_temporary_length]);
        if result < 0 {
            write_error(b"edit: previous staged file could not be discarded; preserving it\n");
            return Err(result);
        }
        *pending_temporary_length = 0;
    }

    let mut temporary_path = [0u8; 256];
    let process_id = getpid().max(0) as u64;
    let mut descriptor = -1i64;
    let mut temporary_length = 0usize;
    for _ in 0..8 {
        let sequence = TEMPORARY_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        temporary_length = make_temporary_path(target, process_id, sequence, &mut temporary_path)?;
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

    let write_result = write_all(descriptor as u64, &document.bytes);
    let close_result = close(descriptor as u64);
    if write_result < 0 || close_result < 0 {
        let discard_result = discard_temporary_file(&temporary_path[..temporary_length]);
        if discard_result < 0 {
            pending_temporary_path[..temporary_length]
                .copy_from_slice(&temporary_path[..temporary_length]);
            *pending_temporary_length = temporary_length;
            write_error(b"edit: failed staging file retained for process-exit cleanup\n");
        }
        return Err(if write_result < 0 {
            write_result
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
            document.modified = false;
            write_output(b"edit: saved\n");
            Ok(true)
        }
        PUBLICATION_PUBLISHED_WITH_BACKUP => {
            *pending_temporary_length = 0;
            document.modified = false;
            write_output(b"edit: saved; recovery backup retained at ");
            write_output(&publication.backup_path[..publication.backup_path_length as usize]);
            write_output(b"\n");
            Ok(true)
        }
        PUBLICATION_NOT_PUBLISHED => {
            pending_temporary_path[..temporary_length]
                .copy_from_slice(&temporary_path[..temporary_length]);
            *pending_temporary_length = temporary_length;
            write_error(
                b"edit: original file is unchanged; staged file retained. Retry with w or wq.\n",
            );
            Ok(false)
        }
        PUBLICATION_RECOVERY_REQUIRED => {
            *pending_temporary_length = 0;
            document.modified = true;
            document.recovery_required = true;
            write_error(b"edit: publication state requires manual recovery.\n");
            if publication.temporary_path_length != 0 {
                write_error(b"staged candidate: ");
                write_error(
                    &publication.temporary_path[..publication.temporary_path_length as usize],
                );
                write_error(b"\n");
            }
            if publication.backup_path_length != 0 {
                write_error(b"backup candidate: ");
                write_error(&publication.backup_path[..publication.backup_path_length as usize]);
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
        b"Commands:\n  p [first [last]]  print lines\n  a                 append lines\n  i N               insert before line N (1-based)\n  d N               delete line N (1-based)\n  w                 save\n  wq                save and quit\n  q                 quit if unchanged\n  q!                discard unsaved changes\n  help              show this help\nEnter a single dot to finish append/insert; use two dots for a literal dot.\n",
    );
}

#[unsafe(no_mangle)]
pub extern "C" fn shinu_main(argc: usize, argv: *const *const u8) -> i64 {
    if argc < 2 || argv.is_null() {
        write_error(b"Usage: edit <path>\n");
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
            write_error(b"edit: cannot load file (error ");
            write_number(error.unsigned_abs() as usize);
            write_error(b")\n");
            return 1;
        }
    };
    write_output(b"Shinu line editor. Type 'help' for commands.\n");
    write_output(b"Loaded ");
    write_number(document.line_count());
    write_output(b" lines; ");
    write_number(document.bytes.len());
    write_output(b" bytes.\n");

    let mut pending_temporary_path = [0u8; 256];
    let mut pending_temporary_length = 0usize;
    let mut input = [0u8; 256];
    loop {
        write_output(b"edit> ");
        let length = match read_line(&mut input) {
            Ok(Some(length)) => length,
            Ok(None) => {
                if document.modified {
                    write_error(b"edit: input closed; unsaved changes discarded\n");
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
        } else if command == b"p" {
            print_document(&document, 0, document.line_count());
        } else if command.starts_with(b"p ") {
            let arguments = &command[2..];
            let (first, rest) = split_arguments(arguments);
            let Some(first_line) = parse_number(first) else {
                write_error(b"Usage: p [first [last]]\n");
                continue;
            };
            let last_line = if rest.is_empty() {
                first_line
            } else if let Some(last) = parse_number(rest) {
                last
            } else {
                write_error(b"Usage: p [first [last]]\n");
                continue;
            };
            if first_line == 0 || last_line < first_line {
                write_error(b"edit: invalid line range\n");
                continue;
            }
            print_document(&document, first_line - 1, last_line);
        } else if command == b"a" {
            let insertion_index = document.line_count();
            let result = collect_lines(&mut document, insertion_index);
            if let Err(error) = result {
                write_error(b"edit: append failed\n");
                if error == -1 {
                    return 0;
                }
            }
        } else if command.starts_with(b"i ") {
            let Some(line) = parse_number(&command[2..]) else {
                write_error(b"Usage: i N\n");
                continue;
            };
            if line == 0 || line > document.line_count() + 1 {
                write_error(b"edit: insertion line out of range\n");
                continue;
            }
            if let Err(error) = collect_lines(&mut document, line - 1) {
                write_error(b"edit: insert failed\n");
                if error == -1 {
                    return 0;
                }
            }
        } else if command.starts_with(b"d ") {
            let Some(line) = parse_number(&command[2..]) else {
                write_error(b"Usage: d N\n");
                continue;
            };
            if line == 0 {
                write_error(b"edit: line numbers start at 1\n");
                continue;
            }
            if let Err(_) = document.delete_line(line - 1) {
                write_error(b"edit: line does not exist\n");
            }
        } else if command == b"w" || command == b"wq" {
            match save_document(
                &mut document,
                &target[..target_length],
                &mut pending_temporary_path,
                &mut pending_temporary_length,
            ) {
                Ok(true) if command == b"wq" => return 0,
                Ok(_) => {}
                Err(_) => write_error(b"edit: save failed; document remains in memory\n"),
            }
        } else if command == b"q" {
            if document.modified {
                write_error(b"edit: unsaved changes; use w, wq, or q!\n");
            } else {
                return 0;
            }
        } else if command == b"q!" {
            return 0;
        } else {
            write_error(b"edit: unknown command; type help\n");
        }
    }
}
