use alloc::vec::Vec;

pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
pub const MAX_DOCUMENT_LINES: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DocumentError {
    InvalidLine,
    InvalidText,
    TooLarge,
    TooManyLines,
    OutOfMemory,
}

impl DocumentError {
    pub const fn errno(self) -> i64 {
        match self {
            Self::InvalidLine | Self::InvalidText => -22,
            Self::TooLarge | Self::TooManyLines => -27,
            Self::OutOfMemory => -12,
        }
    }
}

pub struct Document {
    bytes: Vec<u8>,
    exists: bool,
    modified: bool,
    recovery_required: bool,
}

impl Document {
    pub fn from_bytes(bytes: &[u8], exists: bool) -> Result<Self, DocumentError> {
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err(DocumentError::TooLarge);
        }
        if bytes.contains(&0) {
            return Err(DocumentError::InvalidText);
        }
        let mut contents = Vec::new();
        contents
            .try_reserve_exact(MAX_DOCUMENT_BYTES)
            .map_err(|_| DocumentError::OutOfMemory)?;
        contents.extend_from_slice(bytes);
        let document = Self {
            bytes: contents,
            exists,
            modified: false,
            recovery_required: false,
        };
        if document.line_count() > MAX_DOCUMENT_LINES {
            return Err(DocumentError::TooManyLines);
        }
        Ok(document)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn line_count(&self) -> usize {
        if self.bytes.is_empty() {
            return 0;
        }
        let separators = self.bytes.iter().filter(|byte| **byte == b'\n').count();
        separators
            + if self.bytes.last() != Some(&b'\n') {
                1
            } else {
                0
            }
    }

    pub fn is_dirty(&self) -> bool {
        !self.exists || self.modified || self.recovery_required
    }

    pub fn mark_saved(&mut self) {
        self.exists = true;
        self.modified = false;
        self.recovery_required = false;
    }

    pub fn mark_recovery_required(&mut self) {
        self.recovery_required = true;
        self.modified = true;
    }

    pub fn recovery_required(&self) -> bool {
        self.recovery_required
    }

    /// Returns byte offsets (line start, content end, record end) for a 1-based line.
    /// The content end excludes CR in CRLF input; record end includes the terminator.
    pub fn line_bounds(&self, line_number: usize) -> Option<(usize, usize, usize)> {
        if line_number == 0 {
            return None;
        }
        let requested = line_number - 1;
        let mut line = 0usize;
        let mut start = 0usize;
        for (offset, byte) in self.bytes.iter().enumerate() {
            if *byte == b'\n' {
                if line == requested {
                    let content_end = if offset > start && self.bytes[offset - 1] == b'\r' {
                        offset - 1
                    } else {
                        offset
                    };
                    return Some((start, content_end, offset + 1));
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

    fn newline_style(&self) -> &'static [u8] {
        for index in 1..self.bytes.len() {
            if self.bytes[index] == b'\n' {
                return if self.bytes[index - 1] == b'\r' {
                    b"\r\n"
                } else {
                    b"\n"
                };
            }
        }
        b"\n"
    }

    fn validate_line_text(text: &[u8]) -> Result<(), DocumentError> {
        if text.contains(&b'\n') || text.contains(&b'\r') || text.contains(&0) {
            Err(DocumentError::InvalidText)
        } else {
            Ok(())
        }
    }

    fn insert_bytes(&mut self, offset: usize, inserted: &[u8]) -> Result<(), DocumentError> {
        let new_length = self
            .bytes
            .len()
            .checked_add(inserted.len())
            .ok_or(DocumentError::TooLarge)?;
        if new_length > MAX_DOCUMENT_BYTES {
            return Err(DocumentError::TooLarge);
        }
        if offset > self.bytes.len() {
            return Err(DocumentError::InvalidLine);
        }
        self.bytes
            .try_reserve(inserted.len())
            .map_err(|_| DocumentError::OutOfMemory)?;
        let old_length = self.bytes.len();
        self.bytes.resize(new_length, 0);
        self.bytes
            .copy_within(offset..old_length, offset + inserted.len());
        self.bytes[offset..offset + inserted.len()].copy_from_slice(inserted);
        self.modified = true;
        Ok(())
    }

    pub fn append_line(&mut self, text: &[u8]) -> Result<(), DocumentError> {
        Self::validate_line_text(text)?;
        if self.line_count() >= MAX_DOCUMENT_LINES {
            return Err(DocumentError::TooManyLines);
        }
        let newline = self.newline_style();
        let ends_with_newline = self.bytes.last() == Some(&b'\n');
        let mut insertion = Vec::new();
        let insertion_length = if self.bytes.is_empty() {
            if text.is_empty() {
                newline.len()
            } else {
                text.len()
            }
        } else if ends_with_newline {
            text.len() + newline.len()
        } else if text.is_empty() {
            newline.len() * 2
        } else {
            newline.len() + text.len()
        };
        insertion
            .try_reserve_exact(insertion_length)
            .map_err(|_| DocumentError::OutOfMemory)?;

        if self.bytes.is_empty() {
            if text.is_empty() {
                insertion.extend_from_slice(newline);
            } else {
                insertion.extend_from_slice(text);
            }
        } else if ends_with_newline {
            insertion.extend_from_slice(text);
            insertion.extend_from_slice(newline);
        } else if text.is_empty() {
            insertion.extend_from_slice(newline);
            insertion.extend_from_slice(newline);
        } else {
            insertion.extend_from_slice(newline);
            insertion.extend_from_slice(text);
        }
        self.insert_bytes(self.bytes.len(), &insertion)
    }

    /// Inserts before the 1-based line; line_count + 1 appends at EOF.
    pub fn insert_line(&mut self, line_number: usize, text: &[u8]) -> Result<(), DocumentError> {
        Self::validate_line_text(text)?;
        let line_count = self.line_count();
        if line_number == 0 || line_number > line_count + 1 {
            return Err(DocumentError::InvalidLine);
        }
        if line_count >= MAX_DOCUMENT_LINES {
            return Err(DocumentError::TooManyLines);
        }
        if line_number == line_count + 1 {
            return self.append_line(text);
        }

        let (offset, _, _) = self
            .line_bounds(line_number)
            .ok_or(DocumentError::InvalidLine)?;
        let newline = self.newline_style();
        let insertion_length = text.len() + newline.len();
        let mut insertion = Vec::new();
        insertion
            .try_reserve_exact(insertion_length)
            .map_err(|_| DocumentError::OutOfMemory)?;
        insertion.extend_from_slice(text);
        insertion.extend_from_slice(newline);
        self.insert_bytes(offset, &insertion)
    }

    pub fn delete_line(&mut self, line_number: usize) -> Result<(), DocumentError> {
        let (start, _, record_end) = self
            .line_bounds(line_number)
            .ok_or(DocumentError::InvalidLine)?;
        let old_length = self.bytes.len();
        self.bytes.copy_within(record_end..old_length, start);
        self.bytes.truncate(old_length - (record_end - start));
        self.modified = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_document_and_empty_lines_are_distinct() {
        let mut empty = Document::from_bytes(b"", false).unwrap();
        assert_eq!(empty.line_count(), 0);
        assert!(empty.is_dirty());
        empty.append_line(b"").unwrap();
        assert_eq!(empty.bytes(), b"\n");
        assert_eq!(empty.line_count(), 1);
        assert!(empty.is_dirty());
    }

    #[test]
    fn append_preserves_existing_final_newline_policy() {
        let mut terminated = Document::from_bytes(b"first\n", true).unwrap();
        terminated.append_line(b"second").unwrap();
        assert_eq!(terminated.bytes(), b"first\nsecond\n");

        let mut unterminated = Document::from_bytes(b"first", true).unwrap();
        unterminated.append_line(b"second").unwrap();
        assert_eq!(unterminated.bytes(), b"first\nsecond");

        let mut crlf = Document::from_bytes(b"first\r\n", true).unwrap();
        crlf.append_line(b"second").unwrap();
        assert_eq!(crlf.bytes(), b"first\r\nsecond\r\n");
    }

    #[test]
    fn insertion_and_deletion_preserve_crlf_and_final_newline_state() {
        let mut document = Document::from_bytes(b"first\r\nlast", true).unwrap();
        document.insert_line(2, b"middle").unwrap();
        assert_eq!(document.bytes(), b"first\r\nmiddle\r\nlast");
        document.delete_line(3).unwrap();
        assert_eq!(document.bytes(), b"first\r\nmiddle\r\n");
        document.delete_line(1).unwrap();
        assert_eq!(document.bytes(), b"middle\r\n");

        let mut final_line = Document::from_bytes(b"first\nsecond", true).unwrap();
        final_line.delete_line(2).unwrap();
        assert_eq!(final_line.bytes(), b"first\n");

        let mut replacement = Document::from_bytes(b"prefix\nold", true).unwrap();
        replacement.delete_line(2).unwrap();
        replacement.delete_line(1).unwrap();
        replacement.append_line(b"new").unwrap();
        assert_eq!(replacement.bytes(), b"new");

        let mut blank_line = Document::from_bytes(b"first\n\nlast", true).unwrap();
        blank_line.delete_line(3).unwrap();
        assert_eq!(blank_line.bytes(), b"first\n\n");
    }

    #[test]
    fn line_bounds_handle_trailing_terminators() {
        let document = Document::from_bytes(b"one\ntwo\n", true).unwrap();
        assert_eq!(document.line_count(), 2);
        assert_eq!(document.line_bounds(1), Some((0, 3, 4)));
        assert_eq!(document.line_bounds(2), Some((4, 7, 8)));
        assert_eq!(document.line_bounds(3), None);
    }

    #[test]
    fn invalid_operations_leave_the_document_unchanged() {
        let mut document = Document::from_bytes(b"first", true).unwrap();
        let original = document.bytes().to_vec();
        assert_eq!(
            document.insert_line(0, b"x"),
            Err(DocumentError::InvalidLine)
        );
        assert_eq!(
            document.insert_line(3, b"x"),
            Err(DocumentError::InvalidLine)
        );
        assert_eq!(document.delete_line(2), Err(DocumentError::InvalidLine));
        assert_eq!(
            document.append_line(b"bad\ntext"),
            Err(DocumentError::InvalidText)
        );
        assert_eq!(document.bytes(), original);
    }

    #[test]
    fn document_limits_are_enforced() {
        let oversized = alloc::vec![b'x'; MAX_DOCUMENT_BYTES + 1];
        assert!(matches!(
            Document::from_bytes(&oversized, true),
            Err(DocumentError::TooLarge)
        ));
        let too_many = alloc::vec![b'\n'; MAX_DOCUMENT_LINES + 1];
        assert!(matches!(
            Document::from_bytes(&too_many, true),
            Err(DocumentError::TooManyLines)
        ));
        let maximum = alloc::vec![b'\n'; MAX_DOCUMENT_LINES];
        assert_eq!(
            Document::from_bytes(&maximum, true).unwrap().line_count(),
            MAX_DOCUMENT_LINES
        );

        const BYTES_PER_LINE: usize = MAX_DOCUMENT_BYTES / MAX_DOCUMENT_LINES;
        assert_eq!(MAX_DOCUMENT_BYTES % MAX_DOCUMENT_LINES, 0);
        let mut exact_byte_limit = alloc::vec::Vec::with_capacity(MAX_DOCUMENT_BYTES);
        for _ in 0..MAX_DOCUMENT_LINES {
            exact_byte_limit.extend_from_slice(&[b'x'; BYTES_PER_LINE - 1]);
            exact_byte_limit.push(b'\n');
        }
        assert_eq!(exact_byte_limit.len(), MAX_DOCUMENT_BYTES);
        let exact = Document::from_bytes(&exact_byte_limit, true).unwrap();
        assert_eq!(exact.bytes().len(), MAX_DOCUMENT_BYTES);

        let mut full_line_table = Document::from_bytes(&maximum, true).unwrap();
        let before = full_line_table.bytes().to_vec();
        assert_eq!(
            full_line_table.append_line(b"overflow"),
            Err(DocumentError::TooManyLines)
        );
        assert_eq!(full_line_table.bytes(), before);
    }

    #[test]
    fn save_state_tracks_missing_files_and_recovery() {
        let mut document = Document::from_bytes(b"", false).unwrap();
        assert!(document.is_dirty());
        document.mark_saved();
        assert!(!document.is_dirty());
        document.mark_recovery_required();
        assert!(document.is_dirty());
        assert!(document.recovery_required());
    }
}
