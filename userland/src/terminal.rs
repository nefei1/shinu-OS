//! Bounded UTF-8 and ANSI/VT output decoding for the graphical terminal.

const REPLACEMENT: char = '\u{FFFD}';
const MAX_CSI_PARAMETERS: usize = 8;
const MAX_CSI_PARAMETER: u16 = 9999;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Utf8Decoder {
    value: u32,
    minimum: u32,
    remaining: u8,
}

impl Utf8Decoder {
    pub const fn new() -> Self {
        Self {
            value: 0,
            minimum: 0,
            remaining: 0,
        }
    }

    /// Feeds one byte. A completed scalar or replacement character is
    /// returned; None means the current multibyte sequence is incomplete.
    pub fn push(&mut self, byte: u8) -> Option<char> {
        self.push_recovering(byte).0
    }

    /// Returns whether an invalid continuation byte should be retried as a
    /// new scalar after the replacement character has been emitted.
    fn push_recovering(&mut self, byte: u8) -> (Option<char>, bool) {
        if self.remaining == 0 {
            return (
                match byte {
                    0x00..=0x7F => Some(byte as char),
                    0xC2..=0xDF => {
                        self.value = (byte & 0x1F) as u32;
                        self.minimum = 0x80;
                        self.remaining = 1;
                        None
                    }
                    0xE0..=0xEF => {
                        self.value = (byte & 0x0F) as u32;
                        self.minimum = 0x800;
                        self.remaining = 2;
                        None
                    }
                    0xF0..=0xF4 => {
                        self.value = (byte & 0x07) as u32;
                        self.minimum = 0x10000;
                        self.remaining = 3;
                        None
                    }
                    _ => Some(REPLACEMENT),
                },
                false,
            );
        }

        if byte & 0xC0 != 0x80 {
            self.reset();
            return (Some(REPLACEMENT), true);
        }

        self.value = (self.value << 6) | (byte & 0x3F) as u32;
        self.remaining -= 1;
        if self.remaining != 0 {
            return (None, false);
        }

        let value = self.value;
        let minimum = self.minimum;
        self.reset();
        let character = if value < minimum {
            Some(REPLACEMENT)
        } else {
            char::from_u32(value).or(Some(REPLACEMENT))
        };
        (character, false)
    }
    pub fn finish(&mut self) -> Option<char> {
        if self.remaining == 0 {
            None
        } else {
            self.reset();
            Some(REPLACEMENT)
        }
    }

    fn reset(&mut self) {
        self.value = 0;
        self.minimum = 0;
        self.remaining = 0;
    }
}

impl Default for Utf8Decoder {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalStyle {
    pub foreground: u8,
    pub background: u8,
    pub bold: bool,
}

impl TerminalStyle {
    pub const DEFAULT: Self = Self {
        foreground: 7,
        background: 0,
        bold: false,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalAction {
    Print(char),
    NewLine,
    CarriageReturn,
    Backspace,
    Tab,
    ClearScreen,
    MoveCursor { row: u16, column: u16 },
    EraseLine(u8),
    Style(TerminalStyle),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParseState {
    Ground,
    Escape,
    Csi,
}

/// Incremental parser for the deliberately bounded ANSI subset documented by
/// DESK-03. Unsupported and malformed escape sequences are ignored safely.
pub struct AnsiParser {
    state: ParseState,
    parameters: [u16; MAX_CSI_PARAMETERS],
    parameter_count: usize,
    current_parameter: u16,
    has_parameter: bool,
    overflow: bool,
    style: TerminalStyle,
    utf8: Utf8Decoder,
}

impl AnsiParser {
    pub const fn new() -> Self {
        Self {
            state: ParseState::Ground,
            parameters: [0; MAX_CSI_PARAMETERS],
            parameter_count: 0,
            current_parameter: 0,
            has_parameter: false,
            overflow: false,
            style: TerminalStyle::DEFAULT,
            utf8: Utf8Decoder::new(),
        }
    }

    pub const fn style(&self) -> TerminalStyle {
        self.style
    }

    fn reset_csi(&mut self) {
        self.parameters = [0; MAX_CSI_PARAMETERS];
        self.parameter_count = 0;
        self.current_parameter = 0;
        self.has_parameter = false;
        self.overflow = false;
    }

    fn parameter(&self, index: usize, default: u16) -> u16 {
        if index >= self.parameter_count {
            default
        } else if self.parameters[index] == 0 {
            default
        } else {
            self.parameters[index]
        }
    }

    fn finish_parameter(&mut self) {
        if self.parameter_count == MAX_CSI_PARAMETERS {
            self.overflow = true;
            return;
        }
        self.parameters[self.parameter_count] = self.current_parameter;
        self.parameter_count += 1;
        self.current_parameter = 0;
        self.has_parameter = false;
    }

    fn apply_sgr(&mut self) -> TerminalAction {
        if self.parameter_count == 0 {
            self.style = TerminalStyle::DEFAULT;
        }
        for index in 0..self.parameter_count {
            match self.parameters[index] {
                0 => self.style = TerminalStyle::DEFAULT,
                1 => self.style.bold = true,
                22 => self.style.bold = false,
                30..=37 => self.style.foreground = (self.parameters[index] - 30) as u8,
                39 => self.style.foreground = 7,
                40..=47 => self.style.background = (self.parameters[index] - 40 + 1) as u8,
                49 => self.style.background = 0,
                90..=97 => self.style.foreground = (self.parameters[index] - 90 + 8) as u8,
                100..=107 => self.style.background = (self.parameters[index] - 100 + 9) as u8,
                _ => {}
            }
        }
        TerminalAction::Style(self.style)
    }

    fn finish_csi(&mut self, final_byte: u8) -> Option<TerminalAction> {
        if self.has_parameter || self.parameter_count == 0 {
            self.finish_parameter();
        }
        self.state = ParseState::Ground;
        if self.overflow {
            return None;
        }
        match final_byte {
            b'm' => Some(self.apply_sgr()),
            b'H' | b'f' => Some(TerminalAction::MoveCursor {
                row: self.parameter(0, 1).saturating_sub(1),
                column: self.parameter(1, 1).saturating_sub(1),
            }),
            b'J' if self.parameter(0, 0) == 2 => Some(TerminalAction::ClearScreen),
            b'K' => Some(TerminalAction::EraseLine(self.parameter(0, 0).min(2) as u8)),
            _ => None,
        }
    }

    /// Processes one byte and reports whether it must be retried after
    /// flushing an incomplete UTF-8 scalar.
    fn push_byte(&mut self, byte: u8) -> (Option<TerminalAction>, bool) {
        match self.state {
            ParseState::Ground => match byte {
                0x1B => {
                    if let Some(character) = self.utf8.finish() {
                        (Some(TerminalAction::Print(character)), false)
                    } else {
                        self.state = ParseState::Escape;
                        (None, true)
                    }
                }
                b'\n' => {
                    if let Some(character) = self.utf8.finish() {
                        (Some(TerminalAction::Print(character)), false)
                    } else {
                        (Some(TerminalAction::NewLine), true)
                    }
                }
                b'\r' => {
                    if let Some(character) = self.utf8.finish() {
                        (Some(TerminalAction::Print(character)), false)
                    } else {
                        (Some(TerminalAction::CarriageReturn), true)
                    }
                }
                0x08 | 0x7F => {
                    if let Some(character) = self.utf8.finish() {
                        (Some(TerminalAction::Print(character)), false)
                    } else {
                        (Some(TerminalAction::Backspace), true)
                    }
                }
                b'\t' => {
                    if let Some(character) = self.utf8.finish() {
                        (Some(TerminalAction::Print(character)), false)
                    } else {
                        (Some(TerminalAction::Tab), true)
                    }
                }
                _ => {
                    let (character, reprocess) = self.utf8.push_recovering(byte);
                    (character.map(TerminalAction::Print), !reprocess)
                }
            },
            ParseState::Escape => {
                if byte == b'[' {
                    self.reset_csi();
                    self.state = ParseState::Csi;
                } else {
                    self.state = ParseState::Ground;
                }
                (None, true)
            }
            ParseState::Csi => match byte {
                b'0'..=b'9' => {
                    self.has_parameter = true;
                    self.current_parameter = self
                        .current_parameter
                        .saturating_mul(10)
                        .saturating_add((byte - b'0') as u16)
                        .min(MAX_CSI_PARAMETER);
                    (None, true)
                }
                b';' => {
                    self.finish_parameter();
                    (None, true)
                }
                0x40..=0x7E => (self.finish_csi(byte), true),
                _ => {
                    self.state = ParseState::Ground;
                    (None, true)
                }
            },
        }
    }

    /// Feeds one byte and returns up to two actions. A malformed UTF-8
    /// continuation emits U+FFFD and retries the same byte as the start of
    /// the next scalar, so valid following text and control sequences survive.
    pub fn push(&mut self, byte: u8) -> [Option<TerminalAction>; 2] {
        let mut actions = [None, None];
        let mut action_count = 0;
        let mut retry = true;
        while retry && action_count < actions.len() {
            let (action, consumed) = self.push_byte(byte);
            if let Some(action) = action {
                actions[action_count] = Some(action);
                action_count += 1;
            }
            retry = !consumed;
        }
        actions
    }

    /// Flushes a truncated UTF-8 scalar as U+FFFD. Incomplete ANSI sequences
    /// are discarded because they have no printable representation.
    pub fn finish(&mut self) -> Option<TerminalAction> {
        self.state = ParseState::Ground;
        self.utf8.finish().map(TerminalAction::Print)
    }
}

impl Default for AnsiParser {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_decoder_preserves_scalars_across_read_boundaries() {
        let mut decoder = Utf8Decoder::new();
        assert_eq!(decoder.push(0xD0), None);
        assert_eq!(decoder.push(0x9F), Some('П'));
        assert_eq!(decoder.push(0xD1), None);
        assert_eq!(decoder.push(0x80), Some('р'));
        assert_eq!(decoder.finish(), None);
    }

    #[test]
    fn utf8_decoder_replaces_invalid_and_truncated_sequences() {
        let mut decoder = Utf8Decoder::new();
        assert_eq!(decoder.push(0xFF), Some(REPLACEMENT));
        assert_eq!(decoder.push(0xE2), None);
        assert_eq!(decoder.push(b'A'), Some(REPLACEMENT));
        assert_eq!(decoder.push(0xF0), None);
        assert_eq!(decoder.finish(), Some(REPLACEMENT));
    }

    #[test]
    fn ansi_parser_recognizes_backspace_del_and_tab_controls() {
        let mut parser = AnsiParser::new();
        assert_eq!(parser.push(0x08)[0], Some(TerminalAction::Backspace));
        assert_eq!(parser.push(0x7F)[0], Some(TerminalAction::Backspace));
        assert_eq!(parser.push(b'\t')[0], Some(TerminalAction::Tab));
    }

    #[test]
    fn ansi_parser_handles_cursor_clear_and_line_erase() {
        let mut parser = AnsiParser::new();
        for byte in b"\x1B[12;4H" {
            let action = parser.push(*byte)[0];
            if *byte == b'H' {
                assert_eq!(
                    action,
                    Some(TerminalAction::MoveCursor { row: 11, column: 3 })
                );
            }
        }
        for byte in b"\x1B[2J" {
            let action = parser.push(*byte)[0];
            if *byte == b'J' {
                assert_eq!(action, Some(TerminalAction::ClearScreen));
            }
        }
        for byte in b"\x1B[1K" {
            let action = parser.push(*byte)[0];
            if *byte == b'K' {
                assert_eq!(action, Some(TerminalAction::EraseLine(1)));
            }
        }
    }

    #[test]
    fn ansi_sgr_is_bounded_and_restores_defaults() {
        let mut parser = AnsiParser::new();
        let mut style = TerminalStyle::DEFAULT;
        for byte in b"\x1B[1;91;44m" {
            for action in parser.push(*byte).into_iter().flatten() {
                if let TerminalAction::Style(next) = action {
                    style = next;
                }
            }
        }
        assert_eq!(
            style,
            TerminalStyle {
                foreground: 9,
                background: 5,
                bold: true
            }
        );
        for byte in b"\x1B[0m" {
            for action in parser.push(*byte).into_iter().flatten() {
                if let TerminalAction::Style(next) = action {
                    style = next;
                }
            }
        }
        assert_eq!(style, TerminalStyle::DEFAULT);
    }

    #[test]
    fn ansi_parser_retries_invalid_utf8_continuations_without_losing_text_or_controls() {
        let mut parser = AnsiParser::new();
        assert_eq!(parser.push(0xE2), [None, None]);
        assert_eq!(
            parser.push(b'A'),
            [
                Some(TerminalAction::Print(REPLACEMENT)),
                Some(TerminalAction::Print('A')),
            ]
        );

        assert_eq!(parser.push(0xE2), [None, None]);
        assert_eq!(
            parser.push(b'\n'),
            [
                Some(TerminalAction::Print(REPLACEMENT)),
                Some(TerminalAction::NewLine),
            ]
        );
    }

    #[test]
    fn ansi_parser_flushes_truncated_utf8_at_end_of_stream() {
        let mut parser = AnsiParser::new();
        assert_eq!(parser.push(0xE2), [None, None]);
        assert_eq!(parser.finish(), Some(TerminalAction::Print(REPLACEMENT)));
    }

    #[test]
    fn ansi_parser_ignores_overflowing_parameter_lists() {
        let mut parser = AnsiParser::new();
        let mut action = None;
        for byte in b"\x1B[1;2;3;4;5;6;7;8;9m" {
            action = parser.push(*byte).into_iter().flatten().last().or(action);
        }
        assert_eq!(action, None);
    }
}

pub const TERMINAL_COLUMNS_MAX: usize = 160;
pub const TERMINAL_ROWS_MAX: usize = 40;
pub const TERMINAL_SCROLLBACK_LINES: usize = 2_000;
pub const TERMINAL_LINE_BYTES: usize = 1_024;
pub const TERMINAL_HISTORY_ENTRIES: usize = 32;
pub const TERMINAL_PASTE_PREVIEW_BYTES: usize = 4_096;
pub const TERMINAL_CLIPBOARD_MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalCell {
    pub character: char,
    pub style: TerminalStyle,
}

impl TerminalCell {
    pub const EMPTY: Self = Self {
        character: ' ',
        style: TerminalStyle::DEFAULT,
    };
}

#[derive(Clone, Copy)]
struct ScrollbackLine {
    cells: [TerminalCell; TERMINAL_COLUMNS_MAX],
    used: u16,
}

impl ScrollbackLine {
    const EMPTY: Self = Self {
        cells: [TerminalCell::EMPTY; TERMINAL_COLUMNS_MAX],
        used: 0,
    };
}

/// Fixed-capacity logical-line ring. Allocation is performed once at creation;
/// appending output never grows memory beyond the configured 2,000-line cap.
pub struct Scrollback {
    lines: alloc::vec::Vec<ScrollbackLine>,
    head: usize,
    len: usize,
    view_offset: usize,
    viewport_rows: usize,
}

impl Scrollback {
    pub fn new() -> Result<Self, i64> {
        let mut lines = alloc::vec::Vec::new();
        lines
            .try_reserve_exact(TERMINAL_SCROLLBACK_LINES)
            .map_err(|_| -12i64)?;
        lines.resize(TERMINAL_SCROLLBACK_LINES, ScrollbackLine::EMPTY);
        Ok(Self {
            lines,
            head: 0,
            len: 0,
            view_offset: 0,
            viewport_rows: TERMINAL_ROWS_MAX,
        })
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub const fn view_offset(&self) -> usize {
        self.view_offset
    }

    pub fn set_viewport_rows(&mut self, rows: usize) {
        self.viewport_rows = rows.clamp(1, TERMINAL_ROWS_MAX);
        self.view_offset = self
            .view_offset
            .min(self.len.saturating_sub(self.viewport_rows));
    }

    pub fn push_line(&mut self, text: &str, style: TerminalStyle) {
        let mut cells = [TerminalCell::EMPTY; TERMINAL_COLUMNS_MAX];
        let mut used = 0usize;
        for (column, character) in text.chars().take(TERMINAL_COLUMNS_MAX).enumerate() {
            cells[column] = TerminalCell { character, style };
            used = column + 1;
        }
        self.push_cells(&cells[..used]);
    }

    pub fn push_cells(&mut self, cells: &[TerminalCell]) {
        if self.view_offset > 0 {
            self.view_offset = self.view_offset.saturating_add(1);
        }
        let index = if self.len < TERMINAL_SCROLLBACK_LINES {
            let index = (self.head + self.len) % TERMINAL_SCROLLBACK_LINES;
            self.len += 1;
            index
        } else {
            let index = self.head;
            self.head = (self.head + 1) % TERMINAL_SCROLLBACK_LINES;
            index
        };
        let line = &mut self.lines[index];
        *line = ScrollbackLine::EMPTY;
        let used = cells.len().min(TERMINAL_COLUMNS_MAX);
        line.cells[..used].copy_from_slice(&cells[..used]);
        line.used = used as u16;
        self.view_offset = self
            .view_offset
            .min(self.len.saturating_sub(self.viewport_rows));
    }

    fn line_mut_from_bottom(&mut self, offset: usize) -> Option<&mut ScrollbackLine> {
        if offset >= self.len {
            return None;
        }
        let logical = self.len - 1 - offset;
        let index = (self.head + logical) % TERMINAL_SCROLLBACK_LINES;
        self.lines.get_mut(index)
    }

    pub fn clear(&mut self) {
        self.lines.fill(ScrollbackLine::EMPTY);
        self.head = 0;
        self.len = 0;
        self.view_offset = 0;
    }

    /// Returns a line relative to the live bottom, where zero is the newest.
    pub fn line_from_bottom(&self, offset: usize) -> Option<&[TerminalCell]> {
        if offset >= self.len {
            return None;
        }
        let logical = self.len - 1 - offset;
        let index = (self.head + logical) % TERMINAL_SCROLLBACK_LINES;
        let line = &self.lines[index];
        Some(&line.cells[..line.used as usize])
    }

    pub fn page_up(&mut self, rows: usize) {
        self.view_offset = self
            .view_offset
            .saturating_add(rows)
            .min(self.len.saturating_sub(self.viewport_rows));
    }

    pub fn page_down(&mut self, rows: usize) {
        self.view_offset = self.view_offset.saturating_sub(rows);
    }

    pub fn follow_live_output(&mut self) {
        self.view_offset = 0;
    }
}

/// Fixed-size terminal cursor operating over the newest rows in scrollback.
pub struct TerminalScreen {
    cursor_row: usize,
    cursor_column: usize,
    columns: usize,
    rows: usize,
}

impl TerminalScreen {
    pub const fn new() -> Self {
        Self {
            cursor_row: 0,
            cursor_column: 0,
            columns: TERMINAL_COLUMNS_MAX,
            rows: TERMINAL_ROWS_MAX,
        }
    }

    pub fn initialize(&mut self, scrollback: &mut Scrollback) {
        scrollback.clear();
        for _ in 0..self.rows {
            scrollback.push_cells(&[]);
        }
        self.cursor_row = 0;
        self.cursor_column = 0;
    }

    pub const fn cursor(&self) -> (usize, usize) {
        (self.cursor_row, self.cursor_column)
    }

    pub fn set_columns(&mut self, columns: usize) {
        self.columns = columns.clamp(1, TERMINAL_COLUMNS_MAX);
        self.cursor_column = self.cursor_column.min(self.columns - 1);
    }

    pub fn set_rows(&mut self, rows: usize) {
        let rows = rows.clamp(1, TERMINAL_ROWS_MAX);
        let offset_from_bottom = self.rows - 1 - self.cursor_row;
        let offset_from_bottom = offset_from_bottom.min(rows - 1);
        self.rows = rows;
        self.cursor_row = rows - 1 - offset_from_bottom;
    }

    fn current_line_mut<'a>(
        &self,
        scrollback: &'a mut Scrollback,
    ) -> Option<&'a mut ScrollbackLine> {
        let offset = self.rows - 1 - self.cursor_row;
        scrollback.line_mut_from_bottom(offset)
    }

    pub fn clear(&mut self, scrollback: &mut Scrollback) {
        self.initialize(scrollback);
    }

    pub fn line_feed(&mut self, scrollback: &mut Scrollback) {
        self.cursor_column = 0;
        if self.cursor_row + 1 >= self.rows {
            scrollback.push_cells(&[]);
        } else {
            self.cursor_row += 1;
        }
    }

    pub fn carriage_return(&mut self) {
        self.cursor_column = 0;
    }

    pub fn tab(&mut self, scrollback: &mut Scrollback) {
        if self.cursor_column >= self.columns {
            self.line_feed(scrollback);
        }
        let next = (self.cursor_column / 8 + 1) * 8;
        self.cursor_column = next.min(self.columns - 1);
    }

    pub fn backspace(&mut self, scrollback: &mut Scrollback) {
        if self.cursor_column > 0 {
            self.cursor_column -= 1;
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_column = self.columns - 1;
        } else {
            return;
        }
        if let Some(line) = self.current_line_mut(scrollback) {
            line.cells[self.cursor_column] = TerminalCell::EMPTY;
            line.used = line
                .cells
                .iter()
                .rposition(|cell| *cell != TerminalCell::EMPTY)
                .map_or(0, |index| (index + 1) as u16);
        }
    }

    pub fn move_cursor(&mut self, row: u16, column: u16) {
        self.cursor_row = usize::from(row).min(self.rows - 1);
        self.cursor_column = usize::from(column).min(self.columns - 1);
    }

    pub fn erase_line(&mut self, mode: u8, scrollback: &mut Scrollback) {
        if let Some(line) = self.current_line_mut(scrollback) {
            let cursor_column = self.cursor_column.min(self.columns - 1);
            match mode {
                0 => line.cells[cursor_column..self.columns].fill(TerminalCell::EMPTY),
                1 => line.cells[..=cursor_column].fill(TerminalCell::EMPTY),
                2 => line.cells[..self.columns].fill(TerminalCell::EMPTY),
                _ => return,
            }
            line.used = line
                .cells
                .iter()
                .rposition(|cell| *cell != TerminalCell::EMPTY)
                .map_or(0, |index| (index + 1) as u16);
        }
    }

    pub fn print(&mut self, character: char, style: TerminalStyle, scrollback: &mut Scrollback) {
        if self.cursor_column >= self.columns {
            self.line_feed(scrollback);
        }
        if let Some(line) = self.current_line_mut(scrollback) {
            line.cells[self.cursor_column] = TerminalCell { character, style };
            line.used = line.used.max((self.cursor_column + 1) as u16);
            self.cursor_column += 1;
        }
    }
}

impl Default for TerminalScreen {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditKey {
    Insert(char),
    Left,
    Right,
    Home,
    End,
    Backspace,
    Delete,
    Up,
    Down,
    Enter,
}

#[derive(Clone, Copy)]
struct HistoryEntry {
    bytes: [u8; TERMINAL_LINE_BYTES],
    len: u16,
}

impl HistoryEntry {
    const EMPTY: Self = Self {
        bytes: [0; TERMINAL_LINE_BYTES],
        len: 0,
    };
}

/// UTF-8-safe single-line editor with bounded history. Cursor positions are
/// byte offsets that are always maintained on scalar boundaries.
pub struct TerminalEditor {
    bytes: [u8; TERMINAL_LINE_BYTES],
    len: usize,
    cursor: usize,
    history: alloc::vec::Vec<HistoryEntry>,
    history_len: usize,
    history_view: Option<usize>,
}

impl TerminalEditor {
    pub fn new() -> Result<Self, i64> {
        let mut history = alloc::vec::Vec::new();
        history
            .try_reserve_exact(TERMINAL_HISTORY_ENTRIES)
            .map_err(|_| -12i64)?;
        history.resize(TERMINAL_HISTORY_ENTRIES, HistoryEntry::EMPTY);
        Ok(Self {
            bytes: [0; TERMINAL_LINE_BYTES],
            len: 0,
            cursor: 0,
            history,
            history_len: 0,
            history_view: None,
        })
    }

    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
    pub const fn len(&self) -> usize {
        self.len
    }
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub const fn cursor_byte(&self) -> usize {
        self.cursor
    }
    pub fn cursor_column(&self) -> usize {
        self.text()[..self.cursor].chars().count()
    }

    fn previous_boundary(&self, position: usize) -> usize {
        self.text()[..position]
            .char_indices()
            .last()
            .map_or(0, |(index, _)| index)
    }
    fn next_boundary(&self, position: usize) -> usize {
        self.text()[position..]
            .char_indices()
            .nth(1)
            .map_or(self.len, |(index, _)| position + index)
    }

    pub fn apply(&mut self, key: EditKey) -> Option<&str> {
        match key {
            EditKey::Insert(character) if !character.is_control() => {
                let mut encoded = [0u8; 4];
                let encoded = character.encode_utf8(&mut encoded).as_bytes();
                if self
                    .len
                    .checked_add(encoded.len())
                    .is_some_and(|end| end <= TERMINAL_LINE_BYTES)
                {
                    self.bytes
                        .copy_within(self.cursor..self.len, self.cursor + encoded.len());
                    self.bytes[self.cursor..self.cursor + encoded.len()].copy_from_slice(encoded);
                    self.len += encoded.len();
                    self.cursor += encoded.len();
                    self.history_view = None;
                }
            }
            EditKey::Left => self.cursor = self.previous_boundary(self.cursor),
            EditKey::Right => self.cursor = self.next_boundary(self.cursor),
            EditKey::Home => self.cursor = 0,
            EditKey::End => self.cursor = self.len,
            EditKey::Backspace if self.cursor > 0 => {
                let previous = self.previous_boundary(self.cursor);
                self.bytes.copy_within(self.cursor..self.len, previous);
                self.len -= self.cursor - previous;
                self.cursor = previous;
            }
            EditKey::Delete if self.cursor < self.len => {
                let next = self.next_boundary(self.cursor);
                self.bytes.copy_within(next..self.len, self.cursor);
                self.len -= next - self.cursor;
            }
            EditKey::Up => self.history_move(-1),
            EditKey::Down => self.history_move(1),
            EditKey::Enter => {
                self.remember_current();
                return Some(self.text());
            }
            _ => {}
        }
        None
    }

    fn history_move(&mut self, direction: i8) {
        if self.history_len == 0 {
            return;
        }
        let current = self.history_view.unwrap_or(self.history_len);
        let next = if direction < 0 {
            current.saturating_sub(1)
        } else {
            (current + 1).min(self.history_len)
        };
        self.history_view = if next == self.history_len {
            None
        } else {
            Some(next)
        };
        self.bytes.fill(0);
        self.len = 0;
        self.cursor = 0;
        if let Some(index) = self.history_view {
            let entry = self.history[index];
            self.bytes[..entry.len as usize].copy_from_slice(&entry.bytes[..entry.len as usize]);
            self.len = entry.len as usize;
            self.cursor = self.len;
        }
    }

    fn remember_current(&mut self) {
        if self.len == 0 || self.text().trim().is_empty() {
            return;
        }
        let index = if self.history_len < TERMINAL_HISTORY_ENTRIES {
            let index = self.history_len;
            self.history_len += 1;
            index
        } else {
            self.history.copy_within(1.., 0);
            TERMINAL_HISTORY_ENTRIES - 1
        };
        let entry = &mut self.history[index];
        entry.bytes.fill(0);
        entry.bytes[..self.len].copy_from_slice(&self.bytes[..self.len]);
        entry.len = self.len as u16;
        self.history_view = None;
    }

    pub fn clear_after_submit(&mut self) {
        self.bytes.fill(0);
        self.len = 0;
        self.cursor = 0;
        self.history_view = None;
    }

    /// Inserts reviewed paste as one line. Newlines are normalized to spaces;
    /// this operation never submits the line to the shell.
    pub fn insert_paste_as_one_line(&mut self, text: &str) -> Result<(), i64> {
        if text.len() > TERMINAL_PASTE_PREVIEW_BYTES {
            return Err(-22);
        }
        let mut normalized = [0u8; TERMINAL_PASTE_PREVIEW_BYTES];
        let mut normalized_len = 0usize;
        for character in text.chars() {
            let character = if character == '\r' || character == '\n' {
                ' '
            } else {
                character
            };
            let mut encoded = [0u8; 4];
            let encoded = character.encode_utf8(&mut encoded).as_bytes();
            let end = normalized_len.checked_add(encoded.len()).ok_or(-22i64)?;
            if end > normalized.len() {
                return Err(-22);
            }
            normalized[normalized_len..end].copy_from_slice(encoded);
            normalized_len = end;
        }
        if self
            .len
            .checked_add(normalized_len)
            .is_none_or(|end| end > TERMINAL_LINE_BYTES)
        {
            return Err(-7);
        }
        self.bytes
            .copy_within(self.cursor..self.len, self.cursor + normalized_len);
        self.bytes[self.cursor..self.cursor + normalized_len]
            .copy_from_slice(&normalized[..normalized_len]);
        self.len += normalized_len;
        self.cursor += normalized_len;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PasteDecision {
    PendingReview,
    InsertAsOneLine,
    SubmitReviewedLines,
    Cancelled,
}

pub struct PastePreview {
    bytes: [u8; TERMINAL_PASTE_PREVIEW_BYTES],
    len: usize,
    line_count: usize,
    decision: PasteDecision,
}

impl PastePreview {
    pub const fn new() -> Self {
        Self {
            bytes: [0; TERMINAL_PASTE_PREVIEW_BYTES],
            len: 0,
            line_count: 0,
            decision: PasteDecision::Cancelled,
        }
    }

    pub fn begin(&mut self, text: &[u8]) -> Result<PasteDecision, i64> {
        if text.len() > self.bytes.len() || core::str::from_utf8(text).is_err() {
            return Err(-22);
        }
        self.bytes.fill(0);
        self.bytes[..text.len()].copy_from_slice(text);
        self.len = text.len();
        self.line_count = text.iter().filter(|byte| **byte == b'\n').count() + 1;
        self.decision = if self.line_count > 1 {
            PasteDecision::PendingReview
        } else {
            PasteDecision::InsertAsOneLine
        };
        Ok(self.decision)
    }

    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
    pub const fn line_count(&self) -> usize {
        self.line_count
    }
    pub const fn decision(&self) -> PasteDecision {
        self.decision
    }

    pub fn decide(&mut self, decision: PasteDecision) -> Result<&str, i64> {
        if self.decision != PasteDecision::PendingReview {
            return Err(-22);
        }
        if !matches!(
            decision,
            PasteDecision::InsertAsOneLine
                | PasteDecision::SubmitReviewedLines
                | PasteDecision::Cancelled
        ) {
            return Err(-22);
        }
        self.decision = decision;
        Ok(self.text())
    }
}

impl Default for PastePreview {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextSelection {
    pub anchor: (u16, u16),
    pub extent: (u16, u16),
}

impl TextSelection {
    pub const fn new(anchor: (u16, u16), extent: (u16, u16)) -> Self {
        Self { anchor, extent }
    }
    pub const fn is_empty(self) -> bool {
        self.anchor.0 == self.extent.0 && self.anchor.1 == self.extent.1
    }
    pub const fn ordered(self) -> ((u16, u16), (u16, u16)) {
        if self.anchor.0 < self.extent.0
            || (self.anchor.0 == self.extent.0 && self.anchor.1 <= self.extent.1)
        {
            (self.anchor, self.extent)
        } else {
            (self.extent, self.anchor)
        }
    }
}

pub const fn clipboard_payload_valid(length: usize) -> bool {
    length <= TERMINAL_CLIPBOARD_MAX_BYTES
}

#[cfg(test)]
mod extended_terminal_tests {
    use super::*;

    #[test]
    fn editor_keeps_utf8_boundaries_for_navigation_and_deletion() {
        let mut editor = TerminalEditor::new().unwrap();
        editor.apply(EditKey::Insert('A'));
        editor.apply(EditKey::Insert('Я'));
        editor.apply(EditKey::Insert('🙂'));
        assert_eq!(editor.text(), "AЯ🙂");
        editor.apply(EditKey::Left);
        editor.apply(EditKey::Backspace);
        assert_eq!(editor.text(), "A🙂");
        assert_eq!(editor.cursor_byte(), 1);
        editor.apply(EditKey::Delete);
        assert_eq!(editor.text(), "A");
    }

    #[test]
    fn editor_history_is_bounded_and_navigable() {
        let mut editor = TerminalEditor::new().unwrap();
        for command in ["first", "second"] {
            for character in command.chars() {
                editor.apply(EditKey::Insert(character));
            }
            assert_eq!(editor.apply(EditKey::Enter), Some(command));
            editor.clear_after_submit();
        }
        editor.apply(EditKey::Up);
        assert_eq!(editor.text(), "second");
        editor.apply(EditKey::Up);
        assert_eq!(editor.text(), "first");
        editor.apply(EditKey::Down);
        assert_eq!(editor.text(), "second");
    }

    #[test]
    fn scrollback_is_capped_and_page_navigation_does_not_change_live_tail() {
        let mut scrollback = Scrollback::new().unwrap();
        for index in 0..(TERMINAL_SCROLLBACK_LINES + 3) {
            scrollback.push_line(&alloc::format!("line-{index}"), TerminalStyle::DEFAULT);
        }
        assert_eq!(scrollback.len(), TERMINAL_SCROLLBACK_LINES);
        assert_eq!(
            scrollback
                .line_from_bottom(0)
                .unwrap()
                .iter()
                .map(|cell| cell.character)
                .collect::<alloc::string::String>(),
            "line-2002"
        );
        scrollback.page_up(25);
        assert_eq!(scrollback.view_offset(), 25);
        scrollback.page_down(10);
        assert_eq!(scrollback.view_offset(), 15);
        assert_eq!(
            scrollback
                .line_from_bottom(0)
                .unwrap()
                .iter()
                .map(|cell| cell.character)
                .collect::<alloc::string::String>(),
            "line-2002"
        );
    }

    #[test]
    fn multiline_paste_requires_an_explicit_decision() {
        let mut preview = PastePreview::new();
        assert_eq!(
            preview.begin(b"echo one\necho two\n").unwrap(),
            PasteDecision::PendingReview
        );
        assert_eq!(preview.line_count(), 3);
        assert_eq!(
            preview.decide(PasteDecision::SubmitReviewedLines).unwrap(),
            "echo one\necho two\n"
        );
        assert_eq!(preview.decision(), PasteDecision::SubmitReviewedLines);
        assert!(clipboard_payload_valid(TERMINAL_CLIPBOARD_MAX_BYTES));
        assert!(!clipboard_payload_valid(TERMINAL_CLIPBOARD_MAX_BYTES + 1));
    }

    #[test]
    fn selection_orders_endpoints() {
        let selection = TextSelection::new((4, 8), (2, 3));
        assert_eq!(selection.ordered(), ((2, 3), (4, 8)));
        assert!(!selection.is_empty());
    }
}

/// Session-scoped clipboard storage. The compositor owns one instance and
/// validates the caller's session before returning a borrowed UTF-8 payload.
/// IPC transports should pass a shared-memory grant descriptor, never this
/// potentially large payload in a 64-byte message.
pub struct ClipboardBroker {
    session_id: u64,
    owner_process: u64,
    generation: u64,
    expires_at_millis: u64,
    writer_process: Option<u64>,
    bytes: alloc::vec::Vec<u8>,
}

impl ClipboardBroker {
    pub fn new(session_id: u64, owner_process: u64) -> Result<Self, i64> {
        if session_id == 0 || owner_process == 0 {
            return Err(-22);
        }
        let mut bytes = alloc::vec::Vec::new();
        bytes
            .try_reserve_exact(TERMINAL_CLIPBOARD_MAX_BYTES)
            .map_err(|_| -12i64)?;
        Ok(Self {
            session_id,
            owner_process,
            generation: 1,
            expires_at_millis: 0,
            writer_process: None,
            bytes,
        })
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }
    pub fn len(&self) -> usize {
        self.bytes.len()
    }
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn set(&mut self, session_id: u64, caller: u64, text: &[u8]) -> Result<u64, i64> {
        if session_id != self.session_id || caller == 0 {
            return Err(-13);
        }
        if text.len() > TERMINAL_CLIPBOARD_MAX_BYTES || core::str::from_utf8(text).is_err() {
            return Err(-22);
        }
        let next = self.generation.checked_add(1).ok_or(-75i64)?;
        self.bytes.clear();
        self.bytes.extend_from_slice(text);
        self.expires_at_millis = u64::MAX;
        self.writer_process = Some(caller);
        self.generation = next;
        Ok(next)
    }

    pub fn set_expiring(
        &mut self,
        session_id: u64,
        caller: u64,
        text: &[u8],
        now_millis: u64,
        ttl_millis: u64,
    ) -> Result<u64, i64> {
        let expires_at = now_millis.checked_add(ttl_millis).ok_or(-75i64)?;
        let generation = self.set(session_id, caller, text)?;
        self.expires_at_millis = expires_at;
        Ok(generation)
    }

    pub fn get(&self, session_id: u64) -> Result<(u64, &[u8]), i64> {
        if session_id != self.session_id {
            return Err(-13);
        }
        Ok((self.generation, &self.bytes))
    }

    pub fn get_at(&mut self, session_id: u64, now_millis: u64) -> Result<(u64, &[u8]), i64> {
        if session_id != self.session_id {
            return Err(-13);
        }
        if !self.bytes.is_empty()
            && self.expires_at_millis != u64::MAX
            && now_millis >= self.expires_at_millis
        {
            let next_generation = self.generation.checked_add(1).ok_or(-75i64)?;
            self.bytes.clear();
            self.expires_at_millis = 0;
            self.writer_process = None;
            self.generation = next_generation;
        }
        Ok((self.generation, &self.bytes))
    }

    pub const fn writer_process(&self) -> Option<u64> {
        self.writer_process
    }

    pub fn clear(&mut self, session_id: u64, caller: u64) -> Result<(), i64> {
        if session_id != self.session_id || caller != self.owner_process {
            return Err(-13);
        }
        let next_generation = self.generation.checked_add(1).ok_or(-75i64)?;
        self.bytes.clear();
        self.expires_at_millis = 0;
        self.writer_process = None;
        self.generation = next_generation;
        Ok(())
    }
}

#[cfg(test)]
mod screen_tests {
    use super::*;

    #[test]
    fn terminal_screen_tracks_cursor_style_and_line_erase() {
        let mut screen = TerminalScreen::new();
        let mut scrollback = Scrollback::new().unwrap();
        screen.initialize(&mut scrollback);
        let style = TerminalStyle {
            foreground: 2,
            background: 4,
            bold: true,
        };
        screen.print('A', style, &mut scrollback);
        assert_eq!(
            scrollback.line_from_bottom(TERMINAL_ROWS_MAX - 1).unwrap()[0].character,
            'A'
        );
        screen.move_cursor(2, 4);
        screen.print('B', style, &mut scrollback);
        let row = scrollback.line_from_bottom(TERMINAL_ROWS_MAX - 3).unwrap();
        assert_eq!(row[4].character, 'B');
        assert_eq!(row[4].style, style);
        screen.move_cursor(2, 4);
        screen.erase_line(0, &mut scrollback);
        assert!(
            scrollback
                .line_from_bottom(TERMINAL_ROWS_MAX - 3)
                .unwrap()
                .is_empty()
        );
        screen.move_cursor(0, 0);
        screen.erase_line(1, &mut scrollback);
        assert!(
            scrollback
                .line_from_bottom(TERMINAL_ROWS_MAX - 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn terminal_screen_wraps_at_the_resized_client_width() {
        let mut screen = TerminalScreen::new();
        let mut scrollback = Scrollback::new().unwrap();
        screen.initialize(&mut scrollback);
        screen.set_columns(8);
        for character in "12345678".chars() {
            screen.print(character, TerminalStyle::DEFAULT, &mut scrollback);
        }
        assert_eq!(screen.cursor(), (0, 8));
        screen.print('9', TerminalStyle::DEFAULT, &mut scrollback);
        assert_eq!(screen.cursor(), (1, 1));
        assert_eq!(
            scrollback.line_from_bottom(TERMINAL_ROWS_MAX - 2).unwrap()[0].character,
            '9'
        );
    }

    #[test]
    fn terminal_screen_tracks_resized_row_count_and_scrollback_viewport() {
        let mut screen = TerminalScreen::new();
        let mut scrollback = Scrollback::new().unwrap();
        screen.initialize(&mut scrollback);
        screen.set_rows(5);
        scrollback.set_viewport_rows(5);
        assert_eq!(screen.cursor(), (0, 0));

        screen.print('X', TerminalStyle::DEFAULT, &mut scrollback);
        assert_eq!(scrollback.line_from_bottom(4).unwrap()[0].character, 'X');
        for _ in 0..5 {
            screen.line_feed(&mut scrollback);
        }
        assert_eq!(scrollback.len(), TERMINAL_ROWS_MAX + 1);

        scrollback.page_up(usize::MAX);
        assert_eq!(scrollback.view_offset(), scrollback.len().saturating_sub(5));
    }

    #[test]
    fn terminal_screen_tab_advances_to_the_next_eight_column_stop() {
        let mut screen = TerminalScreen::new();
        let mut scrollback = Scrollback::new().unwrap();
        screen.initialize(&mut scrollback);
        screen.tab(&mut scrollback);
        assert_eq!(screen.cursor(), (0, 8));
        screen.tab(&mut scrollback);
        assert_eq!(screen.cursor(), (0, 16));
    }

    #[test]
    fn terminal_screen_scrolls_completed_rows_into_scrollback() {
        let mut screen = TerminalScreen::new();
        let mut scrollback = Scrollback::new().unwrap();
        screen.initialize(&mut scrollback);
        for index in 0..TERMINAL_ROWS_MAX {
            screen.print(
                char::from(b'A' + (index % 26) as u8),
                TerminalStyle::DEFAULT,
                &mut scrollback,
            );
            screen.line_feed(&mut scrollback);
        }
        assert_eq!(scrollback.len(), TERMINAL_ROWS_MAX + 1);
        assert_eq!(
            scrollback.line_from_bottom(TERMINAL_ROWS_MAX).unwrap()[0].character,
            'A'
        );
        assert_eq!(screen.cursor(), (TERMINAL_ROWS_MAX - 1, 0));
    }
}

#[cfg(test)]
mod clipboard_tests {
    use super::*;

    #[test]
    fn clipboard_is_session_scoped_utf8_and_generation_tagged() {
        let mut clipboard = ClipboardBroker::new(7, 11).unwrap();
        let generation = clipboard.set(7, 19, "Привет".as_bytes()).unwrap();
        assert_eq!(generation, 2);
        assert_eq!(clipboard.get(7).unwrap(), (2, "Привет".as_bytes()));
        assert_eq!(clipboard.get(8), Err(-13));
        assert_eq!(clipboard.set(7, 19, &[0xFF]), Err(-22));
        assert_eq!(clipboard.clear(7, 19), Err(-13));
        clipboard.clear(7, 11).unwrap();
        assert!(clipboard.is_empty());
        assert_eq!(clipboard.generation(), 3);
    }

    #[test]
    fn clipboard_expiry_clears_content_and_writer_ownership() {
        let mut clipboard = ClipboardBroker::new(7, 11).unwrap();
        assert_eq!(clipboard.set_expiring(7, 19, b"temporary", 100, 500), Ok(2));
        assert_eq!(clipboard.writer_process(), Some(19));
        assert_eq!(
            clipboard.get_at(7, 599).unwrap(),
            (2, b"temporary".as_slice())
        );
        assert_eq!(clipboard.get_at(7, 600).unwrap(), (3, b"".as_slice()));
        assert_eq!(clipboard.writer_process(), None);
    }

    #[test]
    fn clipboard_rejects_payloads_above_one_mebibyte() {
        assert!(!clipboard_payload_valid(TERMINAL_CLIPBOARD_MAX_BYTES + 1));
        let mut clipboard = ClipboardBroker::new(1, 2).unwrap();
        let oversized = alloc::vec![b'x'; TERMINAL_CLIPBOARD_MAX_BYTES + 1];
        assert_eq!(clipboard.set(1, 3, &oversized), Err(-22));
        assert!(clipboard.is_empty());
    }
    #[test]
    fn one_line_paste_normalizes_newlines_without_submitting() {
        let mut editor = TerminalEditor::new().unwrap();
        editor.apply(EditKey::Insert('>'));
        editor
            .insert_paste_as_one_line("echo one\necho two\r")
            .unwrap();
        assert_eq!(editor.text(), ">echo one echo two ");
        assert_eq!(editor.apply(EditKey::Enter), Some(">echo one echo two "));
        assert_eq!(
            editor.insert_paste_as_one_line(&"x".repeat(TERMINAL_PASTE_PREVIEW_BYTES + 1)),
            Err(-22)
        );
    }
}
