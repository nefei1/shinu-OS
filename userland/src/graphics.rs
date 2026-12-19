use alloc::vec::Vec;

/// Client-side XRGB8888 pixel buffer with bounded damage tracking.
pub struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
    damage: Option<(usize, usize, usize, usize)>,
}

impl Canvas {
    fn new(width: usize, height: usize, max_bytes: usize) -> Result<Self, i64> {
        if width == 0 || height == 0 {
            return Err(-22);
        }
        let count = width.checked_mul(height).ok_or(-22i64)?;
        let bytes = count.checked_mul(4).ok_or(-22i64)?;
        if bytes > max_bytes {
            return Err(-22);
        }
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(count).map_err(|_| -12i64)?;
        pixels.resize(count, 0);
        Ok(Self {
            width,
            height,
            pixels,
            damage: None,
        })
    }

    pub fn width(&self) -> usize {
        self.width
    }
    pub fn height(&self) -> usize {
        self.height
    }
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    fn mark(&mut self, left: usize, top: usize, right: usize, bottom: usize) {
        if left >= right || top >= bottom {
            return;
        }
        self.damage = Some(match self.damage {
            Some((l, t, r, b)) => (l.min(left), t.min(top), r.max(right), b.max(bottom)),
            None => (left, top, right, bottom),
        });
    }

    pub fn clear(&mut self, color: u32) {
        self.pixels.fill(color & 0x00FF_FFFF);
        self.mark(0, 0, self.width, self.height);
    }

    pub fn put_pixel(&mut self, x: i32, y: i32, color: u32) {
        if x < 0 || y < 0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        if x >= self.width || y >= self.height {
            return;
        }
        self.pixels[y * self.width + x] = color & 0x00FF_FFFF;
        self.mark(x, y, x + 1, y + 1);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, width: u32, height: u32, color: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let left = (x as i64).max(0).min(self.width as i64) as usize;
        let top = (y as i64).max(0).min(self.height as i64) as usize;
        let right = (x as i64)
            .saturating_add(width as i64)
            .max(0)
            .min(self.width as i64) as usize;
        let bottom = (y as i64)
            .saturating_add(height as i64)
            .max(0)
            .min(self.height as i64) as usize;
        if left >= right || top >= bottom {
            return;
        }
        let color = color & 0x00FF_FFFF;
        for row in top..bottom {
            self.pixels[row * self.width + left..row * self.width + right].fill(color);
        }
        self.mark(left, top, right, bottom);
    }

    pub fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
        let max_x = self.width as i64 - 1;
        let max_y = self.height as i64 - 1;
        let (mut x0, mut y0, mut x1, mut y1) = (x0 as i64, y0 as i64, x1 as i64, y1 as i64);
        let outcode = |x: i64, y: i64| -> u8 {
            (if x < 0 {
                1
            } else if x > max_x {
                2
            } else {
                0
            }) | (if y < 0 {
                4
            } else if y > max_y {
                8
            } else {
                0
            })
        };
        loop {
            let a = outcode(x0, y0);
            let b = outcode(x1, y1);
            if (a | b) == 0 {
                break;
            }
            if a & b != 0 {
                return;
            }
            let code = if a != 0 { a } else { b };
            let (x, y) = if code & 8 != 0 {
                if y1 == y0 {
                    return;
                }
                (
                    x0 + (((x1 - x0) as i128 * (max_y - y0) as i128) / (y1 - y0) as i128) as i64,
                    max_y,
                )
            } else if code & 4 != 0 {
                if y1 == y0 {
                    return;
                }
                (
                    x0 + (((x1 - x0) as i128 * (0 - y0) as i128) / (y1 - y0) as i128) as i64,
                    0,
                )
            } else if code & 2 != 0 {
                if x1 == x0 {
                    return;
                }
                (
                    max_x,
                    y0 + (((y1 - y0) as i128 * (max_x - x0) as i128) / (x1 - x0) as i128) as i64,
                )
            } else {
                if x1 == x0 {
                    return;
                }
                (
                    0,
                    y0 + (((y1 - y0) as i128 * (0 - x0) as i128) / (x1 - x0) as i128) as i64,
                )
            };
            if code == a {
                x0 = x;
                y0 = y;
            } else {
                x1 = x;
                y1 = y;
            }
        }

        let (mut x, mut y) = (x0, y0);
        let dx = (x1 - x).abs();
        let sx = if x < x1 { 1 } else { -1 };
        let dy = -(y1 - y).abs();
        let sy = if y < y1 { 1 } else { -1 };
        let mut error = dx + dy;
        loop {
            self.put_pixel(x as i32, y as i32, color);
            if x == x1 && y == y1 {
                break;
            }
            let twice = error * 2;
            if twice >= dy {
                error += dy;
                x += sx;
            }
            if twice <= dx {
                error += dx;
                y += sy;
            }
        }
    }

    /// Draws printable ASCII using a compact built-in 5x7 bitmap font.
    pub fn draw_text(&mut self, mut x: i32, mut y: i32, text: &str, color: u32) {
        let origin_x = x;
        for byte in text.bytes() {
            if byte == b'\n' {
                x = origin_x;
                y = y.saturating_add(8);
                continue;
            }
            let rows = glyph(byte.to_ascii_uppercase());
            for (row, bits) in rows.iter().enumerate() {
                for column in 0..5 {
                    if bits & (1 << (4 - column)) != 0 {
                        self.put_pixel(
                            x.saturating_add(column as i32),
                            y.saturating_add(row as i32),
                            color,
                        );
                    }
                }
            }
            x = x.saturating_add(6);
            if x >= self.width as i32 {
                break;
            }
        }
    }
}

/// Owns a client buffer and a kernel surface. Kernel process teardown remains authoritative.
pub struct Surface {
    handle: Option<u64>,
    canvas: Canvas,
}

impl Surface {
    pub fn create(width: u32, height: u32, x: i32, y: i32) -> Result<Self, i64> {
        let info = crate::display_info()?;
        if info.pixel_format != crate::display_abi::DISPLAY_PIXEL_FORMAT_XRGB8888 {
            return Err(-22);
        }
        let canvas = Canvas::new(
            width as usize,
            height as usize,
            info.max_surface_bytes as usize,
        )?;
        let handle = crate::display_surface_create(width, height, x, y)?;
        Ok(Self {
            handle: Some(handle),
            canvas,
        })
    }

    pub fn canvas(&self) -> &Canvas {
        &self.canvas
    }
    pub fn canvas_mut(&mut self) -> &mut Canvas {
        &mut self.canvas
    }

    pub fn present(&mut self) -> Result<(), i64> {
        let Some(handle) = self.handle else {
            return Err(-9);
        };
        let Some(damage) = self.canvas.damage else {
            return Ok(());
        };
        let result = crate::display_surface_present(
            handle,
            &self.canvas.pixels,
            (
                damage.0 as u32,
                damage.1 as u32,
                (damage.2 - damage.0) as u32,
                (damage.3 - damage.1) as u32,
            ),
        );
        if result < 0 {
            Err(result)
        } else {
            self.canvas.damage = None;
            Ok(())
        }
    }

    pub fn destroy(&mut self) -> Result<(), i64> {
        let Some(handle) = self.handle else {
            return Ok(());
        };
        let result = crate::display_surface_destroy(handle);
        if result < 0 {
            Err(result)
        } else {
            self.handle = None;
            Ok(())
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = crate::display_surface_destroy(handle);
        }
    }
}

// Kept private to userland: this compact glyph table is a Canvas convenience,
// not part of the stable display ABI. Sharing the kernel TTY font would couple
// application rendering to terminal policy; the small bitmap data is duplicated
// intentionally until a separately versioned font resource contract is needed.
fn glyph(character: u8) -> [u8; 7] {
    match character {
        b'A' => [14, 17, 17, 31, 17, 17, 17],
        b'B' => [30, 17, 17, 30, 17, 17, 30],
        b'C' => [14, 17, 16, 16, 16, 17, 14],
        b'D' => [30, 17, 17, 17, 17, 17, 30],
        b'E' => [31, 16, 16, 30, 16, 16, 31],
        b'F' => [31, 16, 16, 30, 16, 16, 16],
        b'G' => [14, 17, 16, 23, 17, 17, 15],
        b'H' => [17, 17, 17, 31, 17, 17, 17],
        b'I' => [31, 4, 4, 4, 4, 4, 31],
        b'J' => [7, 2, 2, 2, 18, 18, 12],
        b'K' => [17, 18, 20, 24, 20, 18, 17],
        b'L' => [16, 16, 16, 16, 16, 16, 31],
        b'M' => [17, 27, 21, 21, 17, 17, 17],
        b'N' => [17, 25, 21, 19, 17, 17, 17],
        b'O' => [14, 17, 17, 17, 17, 17, 14],
        b'P' => [30, 17, 17, 30, 16, 16, 16],
        b'Q' => [14, 17, 17, 17, 21, 18, 13],
        b'R' => [30, 17, 17, 30, 20, 18, 17],
        b'S' => [15, 16, 16, 14, 1, 1, 30],
        b'T' => [31, 4, 4, 4, 4, 4, 4],
        b'U' => [17, 17, 17, 17, 17, 17, 14],
        b'V' => [17, 17, 17, 17, 17, 10, 4],
        b'W' => [17, 17, 17, 21, 21, 21, 10],
        b'X' => [17, 17, 10, 4, 10, 17, 17],
        b'Y' => [17, 17, 10, 4, 4, 4, 4],
        b'Z' => [31, 1, 2, 4, 8, 16, 31],
        b'0' => [14, 17, 19, 21, 25, 17, 14],
        b'1' => [4, 12, 4, 4, 4, 4, 14],
        b'2' => [14, 17, 1, 2, 4, 8, 31],
        b'3' => [30, 1, 1, 14, 1, 1, 30],
        b'4' => [2, 6, 10, 18, 31, 2, 2],
        b'5' => [31, 16, 16, 30, 1, 1, 30],
        b'6' => [14, 16, 16, 30, 17, 17, 14],
        b'7' => [31, 1, 2, 4, 8, 8, 8],
        b'8' => [14, 17, 17, 14, 17, 17, 14],
        b'9' => [14, 17, 17, 15, 1, 1, 14],
        b'.' => [0, 0, 0, 0, 0, 12, 12],
        b':' => [0, 12, 12, 0, 12, 12, 0],
        b'-' => [0, 0, 0, 31, 0, 0, 0],
        b' ' => [0; 7],
        _ => [14, 17, 1, 2, 4, 0, 4],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_rect_clips_negative_origin_and_large_extent() {
        let mut canvas = Canvas::new(4, 3, 48).unwrap();
        canvas.fill_rect(-2, -1, u32::MAX, u32::MAX, 0x12AB_CDEF);
        assert!(canvas.pixels.iter().all(|pixel| *pixel == 0x00AB_CDEF));
        assert_eq!(canvas.damage, Some((0, 0, 4, 3)));
    }

    #[test]
    fn line_clips_extreme_endpoints_without_overflow() {
        let mut canvas = Canvas::new(10, 10, 400).unwrap();
        canvas.line(i32::MIN, i32::MIN, i32::MAX, i32::MAX, 0x00FF_0000);
        for coordinate in 0..10 {
            assert_eq!(canvas.pixels[coordinate * 10 + coordinate], 0x00FF_0000);
        }
        assert_eq!(canvas.damage, Some((0, 0, 10, 10)));
    }

    #[test]
    fn text_draws_ascii_and_tracks_damage() {
        let mut canvas = Canvas::new(24, 16, 24 * 16 * 4).unwrap();
        canvas.draw_text(1, 1, "A\\nB", 0x00FF_FFFF);
        assert!(canvas.pixels.iter().any(|pixel| *pixel != 0));
        let (left, top, right, bottom) = canvas.damage.unwrap();
        assert_eq!((left, top), (1, 1));
        assert!(right > left && bottom > 8);
    }

    #[test]
    fn damage_is_the_union_of_mutations_and_clear_marks_full_canvas() {
        let mut canvas = Canvas::new(12, 8, 12 * 8 * 4).unwrap();
        canvas.put_pixel(2, 3, 0x0000_FF00);
        canvas.fill_rect(8, 1, 2, 2, 0x0000_00FF);
        assert_eq!(canvas.damage, Some((2, 1, 10, 4)));
        canvas.damage = None;
        canvas.clear(0x0012_3456);
        assert_eq!(canvas.damage, Some((0, 0, 12, 8)));
        assert!(canvas.pixels.iter().all(|pixel| *pixel == 0x0012_3456));
    }
}
