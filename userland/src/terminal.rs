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
        Self { value: 0, minimum: 0, remaining: 0 }
    }

    /// Feeds one byte. A completed scalar or replacement character is
    /// returned; None means the current multibyte sequence is incomplete.
    pub fn push(&mut self, byte: u8) -> Option<char> {
        if self.remaining == 0 {
            return match byte {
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
            };
        }

        if byte & 0xC0 != 0x80 {
            self.reset();
            return Some(REPLACEMENT);
        }

        self.value = (self.value << 6) | (byte & 0x3F) as u32;
        self.remaining -= 1;
        if self.remaining != 0 {
            return None;
        }

        let value = self.value;
        let minimum = self.minimum;
        self.reset();
        if value < minimum {
            return Some(REPLACEMENT);
        }
        char::from_u32(value).or(Some(REPLACEMENT))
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
    fn default() -> Self { Self::new() }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalStyle {
    pub foreground: u8,
    pub background: u8,
    pub bold: bool,
}

impl TerminalStyle {
    pub const DEFAULT: Self = Self { foreground: 7, background: 0, bold: false };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalAction {
    Print(char),
    NewLine,
    CarriageReturn,
    Backspace,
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

    pub const fn style(&self) -> TerminalStyle { self.style }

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
                40..=47 => self.style.background = (self.parameters[index] - 40) as u8,
                49 => self.style.background = 0,
                90..=97 => self.style.foreground = (self.parameters[index] - 90 + 8) as u8,
                100..=107 => self.style.background = (self.parameters[index] - 100 + 8) as u8,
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

    /// Feeds one output byte and returns at most one terminal action.
    pub fn push(&mut self, byte: u8) -> Option<TerminalAction> {
        match self.state {
            ParseState::Ground => match byte {
                0x1B => {
                    if let Some(character) = self.utf8.finish() {
                        self.state = ParseState::Escape;
                        Some(TerminalAction::Print(character))
                    } else {
                        self.state = ParseState::Escape;
                        None
                    }
                }
                b'\n' => {
                    self.utf8.finish();
                    Some(TerminalAction::NewLine)
                }
                b'\r' => {
                    self.utf8.finish();
                    Some(TerminalAction::CarriageReturn)
                }
                0x08 => Some(TerminalAction::Backspace),
                0x20..=0x7E => self.utf8.push(byte).map(TerminalAction::Print),
                _ => self.utf8.push(byte).map(TerminalAction::Print),
            },
            ParseState::Escape => {
                if byte == b'[' {
                    self.reset_csi();
                    self.state = ParseState::Csi;
                } else {
                    self.state = ParseState::Ground;
                }
                None
            }
            ParseState::Csi => match byte {
                b'0'..=b'9' => {
                    self.has_parameter = true;
                    self.current_parameter = self.current_parameter
                        .saturating_mul(10)
                        .saturating_add((byte - b'0') as u16)
                        .min(MAX_CSI_PARAMETER);
                    None
                }
                b';' => {
                    self.finish_parameter();
                    None
                }
                0x40..=0x7E => self.finish_csi(byte),
                _ => {
                    self.state = ParseState::Ground;
                    None
                }
            },
        }
    }

    /// Flushes a truncated UTF-8 scalar as U+FFFD. Incomplete ANSI sequences
    /// are discarded because they have no printable representation.
    pub fn finish(&mut self) -> Option<TerminalAction> {
        self.state = ParseState::Ground;
        self.utf8.finish().map(TerminalAction::Print)
    }
}

impl Default for AnsiParser {
    fn default() -> Self { Self::new() }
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
    fn ansi_parser_handles_cursor_clear_and_line_erase() {
        let mut parser = AnsiParser::new();
        for byte in b"\x1B[12;4H" {
            let action = parser.push(*byte);
            if *byte == b'H' {
                assert_eq!(action, Some(TerminalAction::MoveCursor { row: 11, column: 3 }));
            }
        }
        for byte in b"\x1B[2J" {
            let action = parser.push(*byte);
            if *byte == b'J' {
                assert_eq!(action, Some(TerminalAction::ClearScreen));
            }
        }
        for byte in b"\x1B[1K" {
            let action = parser.push(*byte);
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
            if let Some(TerminalAction::Style(next)) = parser.push(*byte) {
                style = next;
            }
        }
        assert_eq!(style, TerminalStyle { foreground: 9, background: 4, bold: true });
        for byte in b"\x1B[0m" {
            if let Some(TerminalAction::Style(next)) = parser.push(*byte) {
                style = next;
            }
        }
        assert_eq!(style, TerminalStyle::DEFAULT);
    }

    #[test]
    fn ansi_parser_ignores_overflowing_parameter_lists() {
        let mut parser = AnsiParser::new();
        let mut action = None;
        for byte in b"\x1B[1;2;3;4;5;6;7;8;9m" {
            action = parser.push(*byte).or(action);
        }
        assert_eq!(action, None);
    }
}
