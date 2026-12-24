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

struct Terminal {
    cursor_x: usize,
    cursor_y: usize,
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
        character: u8,
        foreground: (u8, u8, u8),
        background: (u8, u8, u8),
    ) {
        self.fill_rect(x, y, CELL_WIDTH, CELL_HEIGHT, background);

        let rows = glyph(character.to_ascii_uppercase());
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
            self.draw_glyph(cursor_x, y, character, foreground, background);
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

    fn put_character(&mut self, character: u8) {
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

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match byte {
                b'\r' => self.cursor_x = 16,
                b'\n' => self.new_line(),
                0x08 => self.backspace(),
                0x0C => self.clear_screen(),
                b'\t' => {
                    for _ in 0..4 {
                        self.put_character(b' ');
                    }
                }
                0x20..=0x7E => self.put_character(byte),
                _ => {}
            }
        }

        // Echo and serial logging can send one character at a time. Flush once
        // per public write operation, not once per glyph or pixel.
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

fn glyph(character: u8) -> [u8; 7] {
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
