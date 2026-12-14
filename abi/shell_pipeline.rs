//! Bounded parser for unquoted shell pipeline separators.
pub const MAX_COMMANDS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplitError {
    EmptyCommand,
    TooManyCommands,
    UnmatchedQuote,
    InvalidBackgroundOperator,
}

/// Removes one trailing unquoted background operator without changing quoted ampersands.
pub fn split_background(input: &[u8]) -> Result<(usize, bool), SplitError> {
    let mut quote = 0u8;
    for byte in input.iter().copied() {
        if quote == 0 && (byte == 39 || byte == b'"') {
            quote = byte;
        } else if quote != 0 && byte == quote {
            quote = 0;
        }
    }
    if quote != 0 {
        return Err(SplitError::UnmatchedQuote);
    }

    let mut end = input.len();
    while end > 0 && (input[end - 1] == b' ' || input[end - 1] == b'\t') {
        end -= 1;
    }
    if end == 0 || input[end - 1] != b'&' {
        return Ok((end, false));
    }

    let mut cursor = end;
    let mut operators = 0usize;
    loop {
        while cursor > 0 && (input[cursor - 1] == b' ' || input[cursor - 1] == b'\t') {
            cursor -= 1;
        }
        if cursor > 0 && input[cursor - 1] == b'&' {
            operators += 1;
            cursor -= 1;
        } else {
            break;
        }
    }
    if operators != 1 {
        return Err(SplitError::InvalidBackgroundOperator);
    }
    while cursor > 0 && (input[cursor - 1] == b' ' || input[cursor - 1] == b'\t') {
        cursor -= 1;
    }
    if cursor == 0 {
        return Err(SplitError::EmptyCommand);
    }
    Ok((cursor, true))
}

/// Splits a command line into trimmed byte ranges. Quotes are preserved for
/// the argument tokenizer; only an unquoted vertical bar separates commands.
pub fn split(
    input: &[u8],
    segments: &mut [(usize, usize); MAX_COMMANDS],
) -> Result<usize, SplitError> {
    let mut count = 1usize;
    let mut start = 0usize;
    let mut quote = 0u8;
    for (index, byte) in input.iter().copied().enumerate() {
        if quote == 0 && matches!(byte, b'\'' | b'"') {
            quote = byte;
        } else if quote != 0 && byte == quote {
            quote = 0;
        } else if quote == 0 && byte == b'|' {
            if count == MAX_COMMANDS {
                return Err(SplitError::TooManyCommands);
            }
            segments[count - 1] = trim(input, start, index)?;
            count += 1;
            start = index + 1;
        }
    }
    if quote != 0 {
        return Err(SplitError::UnmatchedQuote);
    }
    segments[count - 1] = trim(input, start, input.len())?;
    Ok(count)
}

fn trim(input: &[u8], mut start: usize, mut end: usize) -> Result<(usize, usize), SplitError> {
    while start < end && matches!(input[start], b' ' | b'\t') {
        start += 1;
    }
    while end > start && matches!(input[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    if start == end {
        Err(SplitError::EmptyCommand)
    } else {
        Ok((start, end))
    }
}
