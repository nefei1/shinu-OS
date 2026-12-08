use core::{cell::UnsafeCell, ptr};

use limine::framebuffer::{Framebuffer, FRAMEBUFFER_RGB};

const CELL_WIDTH: usize = 8;
const CELL_HEIGHT: usize = 12;
const CONTENT_TOP: usize = 48;

const BACKGROUND: (u8, u8, u8) = (11, 16, 30);
const PANEL: (u8, u8, u8) = (19, 28, 46);
const FOREGROUND: (u8, u8, u8) = (230, 237, 247);
const MUTED: (u8, u8, u8) = (145, 164, 189);
const ACCENT: (u8, u8, u8) = (77, 208, 225);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VideoError {
    UnsupportedPixelFormat,
    InvalidDimensions,
    InvalidPitch,
    InvalidColorMasks,
    NullFramebuffer,
}

struct Terminal {
    pixels: *mut u32,
    width: usize,
    height: usize,
    stride: usize,
    red_size: u8,
    red_shift: u8,
    green_size: u8,
    green_shift: u8,
    blue_size: u8,
    blue_shift: u8,
    cursor_x: usize,
    cursor_y: usize,
}

struct TerminalSlot(UnsafeCell<Option<Terminal>>);

// The early console is single-CPU and is only written by the kernel's main
// execution context. Interrupt handlers enqueue input but never draw.
unsafe impl Sync for TerminalSlot {}

static TERMINAL: TerminalSlot = TerminalSlot(UnsafeCell::new(None));

impl Terminal {
    fn new(framebuffer: &Framebuffer) -> Result<Self, VideoError> {
        if framebuffer.memory_model != FRAMEBUFFER_RGB || framebuffer.bpp != 32 {
            return Err(VideoError::UnsupportedPixelFormat);
        }

        let width = usize::try_from(framebuffer.width)
            .map_err(|_| VideoError::InvalidDimensions)?;
        let height = usize::try_from(framebuffer.height)
            .map_err(|_| VideoError::InvalidDimensions)?;
        let pitch = usize::try_from(framebuffer.pitch)
            .map_err(|_| VideoError::InvalidPitch)?;

        if width == 0 || height == 0 {
            return Err(VideoError::InvalidDimensions);
        }

        let minimum_pitch = width
            .checked_mul(core::mem::size_of::<u32>())
            .ok_or(VideoError::InvalidPitch)?;

        if pitch < minimum_pitch || pitch % core::mem::size_of::<u32>() != 0 {
            return Err(VideoError::InvalidPitch);
        }

        let stride = pitch / core::mem::size_of::<u32>();
        stride.checked_mul(height).ok_or(VideoError::InvalidDimensions)?;

        let pixels = framebuffer.address().cast::<u32>();
        if pixels.is_null() || (pixels as usize) % core::mem::align_of::<u32>() != 0 {
            return Err(VideoError::NullFramebuffer);
        }

        let masks = [
            (framebuffer.red_mask_size, framebuffer.red_mask_shift),
            (framebuffer.green_mask_size, framebuffer.green_mask_shift),
            (framebuffer.blue_mask_size, framebuffer.blue_mask_shift),
        ];

        for (size, shift) in masks {
            if size == 0 || size > 8 || shift as u16 + size as u16 > 32 {
                return Err(VideoError::InvalidColorMasks);
            }
        }

        let channel_mask = |size: u8, shift: u8| ((1u32 << size) - 1) << shift;
        let red_mask = channel_mask(framebuffer.red_mask_size, framebuffer.red_mask_shift);
        let green_mask = channel_mask(framebuffer.green_mask_size, framebuffer.green_mask_shift);
        let blue_mask = channel_mask(framebuffer.blue_mask_size, framebuffer.blue_mask_shift);

        if red_mask & green_mask != 0
            || red_mask & blue_mask != 0
            || green_mask & blue_mask != 0
        {
            return Err(VideoError::InvalidColorMasks);
        }

        Ok(Self {
            pixels,
            width,
            height,
            stride,
            red_size: framebuffer.red_mask_size,
            red_shift: framebuffer.red_mask_shift,
            green_size: framebuffer.green_mask_size,
            green_shift: framebuffer.green_mask_shift,
            blue_size: framebuffer.blue_mask_size,
            blue_shift: framebuffer.blue_mask_shift,
            cursor_x: 16,
            cursor_y: CONTENT_TOP + 8,
        })
    }

    fn channel(value: u8, size: u8, shift: u8) -> u32 {
        let mask = (1u32 << size) - 1;
        (((value as u32 * mask) + 127) / 255) << shift
    }

    fn color(&self, color: (u8, u8, u8)) -> u32 {
        Self::channel(color.0, self.red_size, self.red_shift)
            | Self::channel(color.1, self.green_size, self.green_shift)
            | Self::channel(color.2, self.blue_size, self.blue_shift)
    }

    #[inline]
    fn put_pixel(&self, x: usize, y: usize, color: u32) {
        if x >= self.width || y >= self.height {
            return;
        }

        unsafe {
            self.pixels
                .add(y * self.stride + x)
                .write_volatile(color);
        }
    }

    fn fill_rect(
        &self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        color: (u8, u8, u8),
    ) {
        let x_end = x.saturating_add(width).min(self.width);
        let y_end = y.saturating_add(height).min(self.height);
        let pixel = self.color(color);

        for row in y.min(self.height)..y_end {
            let start = row * self.stride + x.min(self.width);
            for column in x.min(self.width)..x_end {
                unsafe {
                    self.pixels
                        .add(start + column - x.min(self.width))
                        .write_volatile(pixel);
                }
            }
        }
    }

    fn draw_glyph(
        &self,
        x: usize,
        y: usize,
        character: u8,
        foreground: (u8, u8, u8),
        background: (u8, u8, u8),
    ) {
        self.fill_rect(x, y, CELL_WIDTH, CELL_HEIGHT, background);

        let rows = glyph(character.to_ascii_uppercase());
        let foreground = self.color(foreground);

        for (row, bits) in rows.iter().enumerate() {
            for column in 0..5 {
                if *bits & (1 << (4 - column)) != 0 {
                    self.put_pixel(x + column + 1, y + row + 2, foreground);
                }
            }
        }
    }

    fn draw_text_at(
        &self,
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
            if cursor_x >= self.width {
                break;
            }
        }
    }

    fn draw_header(&self) {
        self.fill_rect(0, 0, self.width, CONTENT_TOP - 6, PANEL);
        self.fill_rect(0, CONTENT_TOP - 6, self.width, 2, ACCENT);
        self.draw_text_at(16, 12, b"SHINU OS", FOREGROUND, PANEL);
        self.draw_text_at(104, 12, b"SYSTEM CONSOLE", MUTED, PANEL);
    }

    fn clear_screen(&mut self) {
        self.fill_rect(0, 0, self.width, self.height, BACKGROUND);
        self.draw_header();
        self.cursor_x = 16;
        self.cursor_y = CONTENT_TOP + 8;
    }

    fn scroll(&mut self) {
        if self.height <= CONTENT_TOP + CELL_HEIGHT {
            self.fill_rect(0, CONTENT_TOP, self.width, self.height, BACKGROUND);
            self.cursor_y = CONTENT_TOP;
            return;
        }

        let rows_to_keep = self.height - CONTENT_TOP - CELL_HEIGHT;
        let copy_count = rows_to_keep * self.stride;
        let destination = unsafe { self.pixels.add(CONTENT_TOP * self.stride) };
        let source = unsafe { self.pixels.add((CONTENT_TOP + CELL_HEIGHT) * self.stride) };

        unsafe {
            // ptr::copy has memmove semantics, so overlapping rows are valid.
            ptr::copy(source, destination, copy_count);
        }

        self.fill_rect(
            0,
            self.height - CELL_HEIGHT,
            self.width,
            CELL_HEIGHT,
            BACKGROUND,
        );
        self.cursor_y = self.height - CELL_HEIGHT;
    }

    fn new_line(&mut self) {
        self.cursor_x = 16;
        self.cursor_y = self.cursor_y.saturating_add(CELL_HEIGHT);

        if self.cursor_y + CELL_HEIGHT > self.height {
            self.scroll();
        }
    }

    fn put_character(&mut self, character: u8) {
        if self.cursor_x + CELL_WIDTH > self.width {
            self.new_line();
        }

        self.draw_glyph(
            self.cursor_x,
            self.cursor_y,
            character,
            FOREGROUND,
            BACKGROUND,
        );
        self.cursor_x += CELL_WIDTH;
    }

    fn backspace(&mut self) {
        if self.cursor_x >= 16 + CELL_WIDTH {
            self.cursor_x -= CELL_WIDTH;
            self.fill_rect(
                self.cursor_x,
                self.cursor_y,
                CELL_WIDTH,
                CELL_HEIGHT,
                BACKGROUND,
            );
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            match byte {
                b'\r' => self.cursor_x = 16,
                b'\n' => self.new_line(),
                0x08 => self.backspace(),
                b'\t' => {
                    for _ in 0..4 {
                        self.put_character(b' ');
                    }
                }
                0x20..=0x7E => self.put_character(byte),
                _ => {}
            }
        }
    }
}

/// Initializes a basic 32-bit RGB framebuffer console and renders the Shinu header.
pub fn initialize(framebuffer: &Framebuffer) -> Result<(usize, usize), VideoError> {
    let mut terminal = Terminal::new(framebuffer)?;
    terminal.clear_screen();

    let resolution = (terminal.width, terminal.height);

    unsafe {
        *TERMINAL.0.get() = Some(terminal);
    }

    Ok(resolution)
}

/// Mirrors kernel text output to the framebuffer when video is available.
pub fn write_bytes(bytes: &[u8]) {
    unsafe {
        if let Some(terminal) = (&mut *TERMINAL.0.get()).as_mut() {
            terminal.write_bytes(bytes);
        }
    }
}

/// Clears the visible console and redraws its header.
pub fn clear() -> bool {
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
        b'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        b'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        b'C' => [0b01111, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b01111],
        b'D' => [0b11110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b11110],
        b'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        b'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        b'G' => [0b01111, 0b10000, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
        b'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        b'I' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b11111],
        b'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        b'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        b'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        b'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        b'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        b'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        b'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        b'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        b'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        b'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        b'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        b'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        b'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b10101, 0b01010],
        b'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        b'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        b'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        b'0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        b'1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        b'2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        b'3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        b'4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        b'5' => [0b11111, 0b10000, 0b10000, 0b11110, 0b00001, 0b00001, 0b11110],
        b'6' => [0b01110, 0b10000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        b'7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        b'8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        b'9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        b'!' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00000, 0b00100],
        b'?' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b00000, 0b00100],
        b'.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110],
        b',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110, 0b00100],
        b':' => [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00000],
        b';' => [0b00000, 0b00110, 0b00110, 0b00000, 0b00110, 0b00110, 0b00100],
        b'-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        b'_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        b'+' => [0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000],
        b'=' => [0b00000, 0b11111, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        b'/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        b'\\' => [0b10000, 0b01000, 0b01000, 0b00100, 0b00010, 0b00010, 0b00001],
        b'(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        b')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        b'[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        b']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        b'<' => [0b00010, 0b00100, 0b01000, 0b10000, 0b01000, 0b00100, 0b00010],
        b'>' => [0b01000, 0b00100, 0b00010, 0b00001, 0b00010, 0b00100, 0b01000],
        b'\'' => [0b00100, 0b00100, 0b00010, 0b00000, 0b00000, 0b00000, 0b00000],
        b'"' => [0b01010, 0b01010, 0b00100, 0b00000, 0b00000, 0b00000, 0b00000],
        b'%' => [0b11001, 0b11010, 0b00100, 0b01000, 0b10110, 0b00110, 0b00000],
        b' ' => [0; 7],
        _ => [0b11111, 0b10001, 0b00110, 0b00100, 0b00110, 0b10001, 0b11111],
    }
}
