pub const HISTORY_CAPACITY: usize = 16;
pub const LINE_CAPACITY: usize = 256;

pub struct CommandHistory {
    entries: [[u8; LINE_CAPACITY]; HISTORY_CAPACITY],
    lengths: [usize; HISTORY_CAPACITY],
    next: usize,
    count: usize,
    cursor: Option<usize>,
    draft: [u8; LINE_CAPACITY],
    draft_length: usize,
}

impl CommandHistory {
    pub const fn new() -> Self {
        Self {
            entries: [[0; LINE_CAPACITY]; HISTORY_CAPACITY],
            lengths: [0; HISTORY_CAPACITY],
            next: 0,
            count: 0,
            cursor: None,
            draft: [0; LINE_CAPACITY],
            draft_length: 0,
        }
    }

    pub fn reset_navigation(&mut self) {
        self.cursor = None;
        self.draft_length = 0;
    }

    pub fn remember(&mut self, line: &[u8]) {
        if line.is_empty() || line.len() >= LINE_CAPACITY {
            self.reset_navigation();
            return;
        }
        if self.count != 0 {
            let newest = (self.next + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY;
            let previous_length = self.lengths[newest];
            if previous_length == line.len()
                && self.entries[newest][..previous_length] == *line
            {
                self.reset_navigation();
                return;
            }
        }

        self.entries[self.next] = [0; LINE_CAPACITY];
        self.entries[self.next][..line.len()].copy_from_slice(line);
        self.lengths[self.next] = line.len();
        self.next = (self.next + 1) % HISTORY_CAPACITY;
        self.count = (self.count + 1).min(HISTORY_CAPACITY);
        self.reset_navigation();
    }

    /// Replaces the editable line with an older/newer history entry.
    /// The caller redraws the line after this method returns its new length.
    pub fn navigate(
        &mut self,
        older: bool,
        line: &mut [u8; LINE_CAPACITY],
        line_length: &mut usize,
        committed_length: usize,
    ) -> Option<usize> {
        if committed_length != 0 || self.count == 0 || *line_length >= LINE_CAPACITY {
            return None;
        }

        if older {
            if let Some(current) = self.cursor {
                let oldest = (self.next + HISTORY_CAPACITY - self.count) % HISTORY_CAPACITY;
                if current == oldest {
                    return None;
                }
                self.cursor = Some((current + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY);
            } else {
                self.draft = [0; LINE_CAPACITY];
                self.draft[..*line_length].copy_from_slice(&line[..*line_length]);
                self.draft_length = *line_length;
                self.cursor = Some((self.next + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY);
            }
            let index = self.cursor?;
            let length = self.lengths[index];
            line[..length].copy_from_slice(&self.entries[index][..length]);
            *line_length = length;
            Some(length)
        } else {
            let current = self.cursor?;
            let newest = (self.next + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY;
            if current == newest {
                line[..self.draft_length].copy_from_slice(&self.draft[..self.draft_length]);
                *line_length = self.draft_length;
                self.reset_navigation();
                Some(*line_length)
            } else {
                let next = (current + 1) % HISTORY_CAPACITY;
                self.cursor = Some(next);
                let length = self.lengths[next];
                line[..length].copy_from_slice(&self.entries[next][..length]);
                *line_length = length;
                Some(length)
            }
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_bytes(line: &[u8; LINE_CAPACITY], length: usize) -> &[u8] {
        &line[..length]
    }

    #[test]
    fn navigation_preserves_the_unsubmitted_draft() {
        let mut history = CommandHistory::new();
        history.remember(b"first");
        history.remember(b"second");
        let mut line = [0; LINE_CAPACITY];
        line[..5].copy_from_slice(b"draft");
        let mut length = 5;

        assert_eq!(
            history.navigate(true, &mut line, &mut length, 0),
            Some(6)
        );
        assert_eq!(line_bytes(&line, length), b"second");
        assert_eq!(
            history.navigate(true, &mut line, &mut length, 0),
            Some(5)
        );
        assert_eq!(line_bytes(&line, length), b"first");
        assert_eq!(history.navigate(true, &mut line, &mut length, 0), None);
        assert_eq!(
            history.navigate(false, &mut line, &mut length, 0),
            Some(6)
        );
        assert_eq!(line_bytes(&line, length), b"second");
        assert_eq!(
            history.navigate(false, &mut line, &mut length, 0),
            Some(5)
        );
        assert_eq!(line_bytes(&line, length), b"draft");
        assert_eq!(history.navigate(false, &mut line, &mut length, 0), None);
    }

    #[test]
    fn history_is_bounded_and_consecutive_duplicates_are_ignored() {
        let mut history = CommandHistory::new();
        for value in 0..(HISTORY_CAPACITY + 4) {
            history.remember(&[b'a' + value as u8]);
        }
        assert_eq!(history.len(), HISTORY_CAPACITY);
        let mut line = [0; LINE_CAPACITY];
        let mut length = 0;
        assert_eq!(
            history.navigate(true, &mut line, &mut length, 0),
            Some(1)
        );
        assert_eq!(line_bytes(&line, length), b"t");
        history.remember(b"t");
        assert_eq!(history.len(), HISTORY_CAPACITY);
    }

    #[test]
    fn empty_history_and_committed_lines_do_not_navigate() {
        let mut history = CommandHistory::new();
        let mut line = [0; LINE_CAPACITY];
        let mut length = 0;
        assert!(history.is_empty());
        assert_eq!(history.navigate(true, &mut line, &mut length, 0), None);
        history.remember(b"");
        assert!(history.is_empty());
        history.remember(b"command");
        assert_eq!(history.navigate(true, &mut line, &mut length, 1), None);
        assert_eq!(length, 0);
    }

    #[test]
    fn editing_after_navigation_starts_a_new_draft() {
        let mut history = CommandHistory::new();
        history.remember(b"old");
        let mut line = [0; LINE_CAPACITY];
        let mut length = 0;
        assert_eq!(
            history.navigate(true, &mut line, &mut length, 0),
            Some(3)
        );
        line[..3].copy_from_slice(b"new");
        length = 3;
        history.reset_navigation();
        assert_eq!(history.navigate(true, &mut line, &mut length, 0), Some(3));
        assert_eq!(line_bytes(&line, length), b"old");
        assert_eq!(history.navigate(false, &mut line, &mut length, 0), Some(3));
        assert_eq!(line_bytes(&line, length), b"new");
    }
}
