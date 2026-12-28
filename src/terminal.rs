use core::cell::UnsafeCell;

#[path = "../abi/terminal_cursor.rs"]
mod cursor;

use limine::framebuffer::Framebuffer;

use crate::display;
use crate::graphics::{FramebufferInfo, VideoError};

const CELL_WIDTH: usize = 8;
const CELL_HEIGHT: usize = 12;
const CONTENT_TOP: usize = 48;

const BACKGROUND: (u8, u8, u8) = (11, 16, 30);
const PANEL: (u8, u8, u8) = (19, 28, 46);
const FOREGROUND: (u8, u8, u8) = (230, 237, 247);
const MUTED: (u8, u8, u8) = (145, 164, 189);
const ACCENT: (u8, u8, u8) = (77, 208, 225);
const REPLACEMENT: char = '\u{FFFD}';

#[derive(Clone, Copy, Default)]
struct Utf8Decoder {
    value: u32,
    minimum: u32,
    remaining: u8,
}

impl Utf8Decoder {
    fn reset(&mut self) {
        self.value = 0;
        self.minimum = 0;
        self.remaining = 0;
    }

    /// Returns up to two scalars so a bad continuation byte is not discarded.
    fn push(&mut self, byte: u8) -> [Option<char>; 2] {
        if self.remaining == 0 {
            match byte {
                0x00..=0x7F => [Some(byte as char), None],
                0xC2..=0xDF => {
                    self.value = u32::from(byte & 0x1F);
                    self.minimum = 0x80;
                    self.remaining = 1;
                    [None, None]
                }
                0xE0..=0xEF => {
                    self.value = u32::from(byte & 0x0F);
                    self.minimum = 0x800;
                    self.remaining = 2;
                    [None, None]
                }
                0xF0..=0xF4 => {
                    self.value = u32::from(byte & 0x07);
                    self.minimum = 0x10000;
                    self.remaining = 3;
                    [None, None]
                }
                _ => [Some(REPLACEMENT), None],
            }
        } else if byte & 0xC0 != 0x80 {
            self.reset();
            [Some(REPLACEMENT), self.push(byte)[0]]
        } else {
            self.value = (self.value << 6) | u32::from(byte & 0x3F);
            self.remaining -= 1;
            if self.remaining != 0 {
                [None, None]
            } else {
                let value = self.value;
                let minimum = self.minimum;
                self.reset();
                let character = if value < minimum {
                    REPLACEMENT
                } else {
                    char::from_u32(value).unwrap_or(REPLACEMENT)
                };
                [Some(character), None]
            }
        }
    }

    fn finish(&mut self) -> Option<char> {
        if self.remaining == 0 {
            None
        } else {
            self.reset();
            Some(REPLACEMENT)
        }
    }
}

struct Terminal {
    cursor_x: usize,
    cursor_y: usize,
    utf8: Utf8Decoder,
}

struct TerminalSlot(UnsafeCell<Option<Terminal>>);

// Console rendering is serialized by the process-context kernel lock.
// IRQ, NMI, and exception handlers never draw or allocate.
unsafe impl Sync for TerminalSlot {}

static TERMINAL: TerminalSlot = TerminalSlot(UnsafeCell::new(None));

impl Terminal {
    fn new() -> Self {
        Self {
            cursor_x: 16,
            cursor_y: CONTENT_TOP + 8,
            utf8: Utf8Decoder::default(),
        }
    }

    fn fill_rect(&mut self, x: usize, y: usize, width: usize, height: usize, color: (u8, u8, u8)) {
        let pixel = ((color.0 as u32) << 16) | ((color.1 as u32) << 8) | color.2 as u32;
        display::console_fill_rect(x, y, width, height, pixel);
    }

    fn draw_glyph(
        &mut self,
        x: usize,
        y: usize,
        character: char,
        foreground: (u8, u8, u8),
        background: (u8, u8, u8),
    ) {
        self.fill_rect(x, y, CELL_WIDTH, CELL_HEIGHT, background);

        let rows = glyph(character);
        for (row, bits) in rows.iter().enumerate() {
            for column in 0..5 {
                if *bits & (1 << (4 - column)) != 0 {
                    let pixel = ((foreground.0 as u32) << 16)
                        | ((foreground.1 as u32) << 8)
                        | foreground.2 as u32;
                    display::console_put_pixel(x + column + 1, y + row + 2, pixel);
                }
            }
        }
    }

    fn draw_text_at(
        &mut self,
        x: usize,
        y: usize,
        text: &[u8],
        foreground: (u8, u8, u8),
        background: (u8, u8, u8),
    ) {
        let mut cursor_x = x;

        for &character in text {
            self.draw_glyph(cursor_x, y, char::from(character), foreground, background);
            cursor_x = cursor_x.saturating_add(CELL_WIDTH);
            if cursor_x >= display::width() {
                break;
            }
        }
    }

    fn draw_header(&mut self) {
        self.fill_rect(0, 0, display::width(), CONTENT_TOP - 6, PANEL);
        self.fill_rect(0, CONTENT_TOP - 6, display::width(), 2, ACCENT);
        self.draw_text_at(16, 12, b"SHINU OS", FOREGROUND, PANEL);
        self.draw_text_at(104, 12, b"SYSTEM CONSOLE", MUTED, PANEL);
    }

    fn clear_screen(&mut self) {
        self.fill_rect(0, 0, display::width(), display::height(), BACKGROUND);
        self.draw_header();
        self.cursor_x = 16;
        self.cursor_y = CONTENT_TOP + 8;
        display::console_present();
    }

    fn scroll(&mut self) {
        if display::height() <= CONTENT_TOP + CELL_HEIGHT {
            self.fill_rect(
                0,
                CONTENT_TOP,
                display::width(),
                display::height().saturating_sub(CONTENT_TOP),
                BACKGROUND,
            );
            self.cursor_y = CONTENT_TOP;
            return;
        }

        let rows_to_keep = display::height() - CONTENT_TOP - CELL_HEIGHT;
        display::console_copy_rows(CONTENT_TOP, CONTENT_TOP + CELL_HEIGHT, rows_to_keep);
        self.fill_rect(
            0,
            display::height() - CELL_HEIGHT,
            display::width(),
            CELL_HEIGHT,
            BACKGROUND,
        );
        self.cursor_y = display::height() - CELL_HEIGHT;
    }

    fn new_line(&mut self) {
        (self.cursor_x, self.cursor_y) = cursor::next_line(self.cursor_y, 16, CELL_HEIGHT);

        if self.cursor_y.saturating_add(CELL_HEIGHT) > display::height() {
            self.scroll();
        }
    }

    fn put_character(&mut self, character: char) {
        if cursor::needs_wrap(self.cursor_x, display::width(), CELL_WIDTH) {
            self.new_line();
        }

        self.draw_glyph(
            self.cursor_x,
            self.cursor_y,
            character,
            FOREGROUND,
            BACKGROUND,
        );
        self.cursor_x = self.cursor_x.saturating_add(CELL_WIDTH);
    }

    fn backspace(&mut self) {
        let Some((cursor_x, cursor_y)) = cursor::backspace_position(
            self.cursor_x,
            self.cursor_y,
            display::width(),
            16,
            CELL_WIDTH,
            CONTENT_TOP + 8,
            CELL_HEIGHT,
        ) else {
            return;
        };
        self.cursor_x = cursor_x;
        self.cursor_y = cursor_y;
        self.fill_rect(
            self.cursor_x,
            self.cursor_y,
            CELL_WIDTH,
            CELL_HEIGHT,
            BACKGROUND,
        );
    }

    fn write_character(&mut self, character: char) {
        match character {
            '\r' => self.cursor_x = 16,
            '\n' => self.new_line(),
            '\u{8}' | '\u{7F}' => self.backspace(),
            '\u{C}' => self.clear_screen(),
            '\t' => {
                for _ in 0..4 {
                    self.put_character(' ');
                }
            }
            value if !value.is_control() => self.put_character(value),
            _ => {}
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            for character in self.utf8.push(byte).into_iter().flatten() {
                self.write_character(character);
            }
        }

        // UTF-8 sequences may span multiple writes; do not flush them at
        // syscall boundaries. An explicit stream boundary uses finish().
        display::console_present();
    }
}

/// Copies and validates Limine framebuffer metadata while its response is live.
pub(crate) fn capture(framebuffer: &Framebuffer) -> Result<FramebufferInfo, VideoError> {
    FramebufferInfo::new(
        framebuffer.address().cast::<u8>(),
        framebuffer.width,
        framebuffer.height,
        framebuffer.pitch,
        framebuffer.bpp,
        framebuffer.memory_model,
        framebuffer.red_mask_size,
        framebuffer.red_mask_shift,
        framebuffer.green_mask_size,
        framebuffer.green_mask_shift,
        framebuffer.blue_mask_size,
        framebuffer.blue_mask_shift,
    )
}

/// Initializes the terminal after the kernel heap is available.
pub(crate) fn initialize(framebuffer: FramebufferInfo) -> Result<(usize, usize), VideoError> {
    unsafe {
        let slot = &mut *TERMINAL.0.get();
        if slot.is_some() {
            return Err(VideoError::AlreadyInitialized);
        }

        let resolution = display::initialize(framebuffer)?;
        let mut terminal = Terminal::new();
        terminal.clear_screen();
        *slot = Some(terminal);
        Ok(resolution)
    }
}

/// Mirrors kernel text output to the framebuffer when video is available.
pub(crate) fn write_bytes(bytes: &[u8]) {
    // Serial output is also used by exception/IRQ diagnostics. Keep the COM1
    // path intact but never touch terminal state from an interrupt dispatcher.
    if crate::interrupts::in_interrupt_context() {
        return;
    }

    let Ok(_kernel_lock) = crate::kernel_lock::acquire_if_needed() else {
        return;
    };
    unsafe {
        if let Some(terminal) = (&mut *TERMINAL.0.get()).as_mut() {
            terminal.write_bytes(bytes);
        }
    }
}

/// Clears the visible console and redraws its header.
pub(crate) fn clear() -> bool {
    if crate::interrupts::in_interrupt_context() {
        return false;
    }

    let Ok(_kernel_lock) = crate::kernel_lock::acquire_if_needed() else {
        return false;
    };
    unsafe {
        if let Some(terminal) = (&mut *TERMINAL.0.get()).as_mut() {
            terminal.clear_screen();
            return true;
        }
    }

    false
}

fn glyph(character: char) -> [u8; 7] {
    match character {
        'А' | 'а' => [14, 17, 17, 31, 17, 17, 17],
        'Б' | 'б' => [31, 16, 16, 30, 17, 17, 30],
        'В' | 'в' => [30, 17, 17, 30, 17, 17, 30],
        'Г' | 'г' => [31, 16, 16, 16, 16, 16, 16],
        'Д' | 'д' => [7, 9, 17, 17, 17, 31, 17],
        'Е' | 'е' => [31, 16, 16, 30, 16, 16, 31],
        'Ё' | 'ё' => [10, 0, 31, 16, 30, 16, 31],
        'Ж' | 'ж' => [21, 21, 14, 4, 14, 21, 21],
        'З' | 'з' => [30, 1, 1, 14, 1, 1, 30],
        'И' | 'и' => [17, 25, 21, 19, 17, 17, 17],
        'Й' | 'й' => [10, 0, 17, 25, 21, 19, 17],
        'К' | 'к' => [17, 18, 20, 24, 20, 18, 17],
        'Л' | 'л' => [7, 9, 17, 17, 17, 17, 17],
        'М' | 'м' => [17, 27, 21, 21, 17, 17, 17],
        'Н' | 'н' => [17, 17, 17, 31, 17, 17, 17],
        'О' | 'о' => [14, 17, 17, 17, 17, 17, 14],
        'П' | 'п' => [31, 17, 17, 17, 17, 17, 17],
        'Р' | 'р' => [30, 17, 17, 30, 16, 16, 16],
        'С' | 'с' => [14, 17, 16, 16, 16, 17, 14],
        'Т' | 'т' => [31, 4, 4, 4, 4, 4, 4],
        'У' | 'у' => [17, 17, 10, 4, 4, 8, 16],
        'Ф' | 'ф' => [4, 14, 21, 21, 14, 4, 4],
        'Х' | 'х' => [17, 17, 10, 4, 10, 17, 17],
        'Ц' | 'ц' => [17, 17, 17, 17, 17, 31, 1],
        'Ч' | 'ч' => [17, 17, 17, 15, 1, 1, 1],
        'Ш' | 'ш' => [21, 21, 21, 21, 21, 21, 31],
        'Щ' | 'щ' => [21, 21, 21, 21, 21, 31, 1],
        'Ъ' | 'ъ' => [24, 8, 14, 9, 9, 9, 14],
        'Ы' | 'ы' => [17, 17, 29, 19, 21, 21, 29],
        'Ь' | 'ь' => [16, 16, 30, 17, 17, 17, 30],
        'Э' | 'э' => [14, 17, 1, 7, 1, 17, 14],
        'Ю' | 'ю' => [19, 21, 21, 29, 21, 21, 19],
        'Я' | 'я' => [15, 17, 17, 15, 5, 9, 17],
        value if value.is_ascii() => glyph_ascii(value.to_ascii_uppercase() as u8),
        _ => glyph_ascii(0xFF),
    }
}

fn glyph_ascii(character: u8) -> [u8; 7] {
    match character {
        b'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        b'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        b'C' => [
            0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111,
        ],
        b'D' => [
            0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110,
        ],
        b'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        b'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        b'G' => [
            0b01111, 0b10000, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111,
        ],
        b'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        b'I' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b11111,
        ],
        b'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        b'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        b'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        b'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        b'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        b'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        b'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        b'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        b'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        b'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        b'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        b'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        b'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        b'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010,
        ],
        b'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        b'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        b'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        b'0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        b'1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        b'2' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        b'3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        b'4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        b'5' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b00001, 0b00001, 0b11110,
        ],
        b'6' => [
            0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        b'7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        b'8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        b'9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110,
        ],
        b'!' => [
            0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100,
        ],
        b'?' => [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100,
        ],
        b'.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110,
        ],
        b',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110, 0b00100,
        ],
        b':' => [
            0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000,
        ],
        b';' => [
            0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00100,
        ],
        b'-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        b'_' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
        ],
        b'+' => [
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ],
        b'=' => [
            0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        b'/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        b'\\' => [
            0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001,
        ],
        b'(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        b')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        b'[' => [
            0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110,
        ],
        b']' => [
            0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110,
        ],
        b'<' => [
            0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010,
        ],
        b'>' => [
            0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000,
        ],
        b'\'' => [
            0b00100, 0b00100, 0b00010, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        b'"' => [
            0b01010, 0b01010, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        b'%' => [
            0b11001, 0b11010, 0b00100, 0b01000, 0b10110, 0b00110, 0b00000,
        ],
        b' ' => [0; 7],
        _ => [
            0b11111, 0b10001, 0b00110, 0b00100, 0b00110, 0b10001, 0b11111,
        ],
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_decoder_keeps_cyrillic_across_write_boundaries() {
        let mut decoder = Utf8Decoder::default();
        assert_eq!(decoder.push(0xD0), [None, None]);
        assert_eq!(decoder.push(0x9F), [Some('П'), None]);
        assert_eq!(decoder.push(0xD1), [None, None]);
        assert_eq!(decoder.push(0x80), [Some('р'), None]);
        assert_eq!(decoder.finish(), None);
    }

    #[test]
    fn utf8_decoder_replaces_invalid_sequences_and_recovers() {
        let mut decoder = Utf8Decoder::default();
        assert_eq!(decoder.push(0xFF), [Some(REPLACEMENT), None]);
        assert_eq!(decoder.push(0xE2), [None, None]);
        assert_eq!(decoder.push(b'A'), [Some(REPLACEMENT), Some('A')]);
        assert_eq!(decoder.push(0xF0), [None, None]);
        assert_eq!(decoder.finish(), Some(REPLACEMENT));
    }

    #[test]
    fn cyrillic_glyphs_are_not_the_missing_glyph_box() {
        assert_ne!(glyph('Ж'), glyph(REPLACEMENT));
        assert_ne!(glyph('ё'), glyph(REPLACEMENT));
        assert_ne!(glyph('Я'), glyph('A'));
    }
}
