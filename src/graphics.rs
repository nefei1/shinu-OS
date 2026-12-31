use alloc::vec::Vec;
use core::mem::size_of;

const FRAMEBUFFER_RGB: u8 = 1;
const BYTES_PER_PIXEL: usize = size_of::<u32>();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum VideoError {
    UnsupportedPixelFormat,
    InvalidDimensions,
    InvalidPitch,
    InvalidColorMasks,
    NullFramebuffer,
    AllocationFailed,
    AlreadyInitialized,
}

#[derive(Clone, Copy, Debug)]
struct Channel {
    maximum: u32,
    shift: u8,
    mask: u32,
}

impl Channel {
    fn new(size: u8, shift: u8) -> Result<Self, VideoError> {
        if size == 0 || size > 8 || shift as u16 + size as u16 > 32 {
            return Err(VideoError::InvalidColorMasks);
        }

        let maximum = (1u32 << size) - 1;
        Ok(Self {
            maximum,
            shift,
            mask: maximum << shift,
        })
    }

    fn pack(self, value: u8) -> u32 {
        (((value as u32 * self.maximum) + 127) / 255) << self.shift
    }
}

/// A validated copy of the Limine framebuffer fields needed after boot setup.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FramebufferInfo {
    address: *mut u8,
    width: usize,
    height: usize,
    stride: usize,
    red: Channel,
    green: Channel,
    blue: Channel,
}

impl FramebufferInfo {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        address: *mut u8,
        width: u64,
        height: u64,
        pitch: u64,
        bits_per_pixel: u16,
        memory_model: u8,
        red_size: u8,
        red_shift: u8,
        green_size: u8,
        green_shift: u8,
        blue_size: u8,
        blue_shift: u8,
    ) -> Result<Self, VideoError> {
        if memory_model != FRAMEBUFFER_RGB || bits_per_pixel != 32 {
            return Err(VideoError::UnsupportedPixelFormat);
        }

        if address.is_null() || (address as usize) % core::mem::align_of::<u32>() != 0 {
            return Err(VideoError::NullFramebuffer);
        }

        let width = usize::try_from(width).map_err(|_| VideoError::InvalidDimensions)?;
        let height = usize::try_from(height).map_err(|_| VideoError::InvalidDimensions)?;
        let pitch = usize::try_from(pitch).map_err(|_| VideoError::InvalidPitch)?;

        if width == 0 || height == 0 {
            return Err(VideoError::InvalidDimensions);
        }

        let minimum_pitch = width
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or(VideoError::InvalidPitch)?;
        if pitch < minimum_pitch || pitch % BYTES_PER_PIXEL != 0 {
            return Err(VideoError::InvalidPitch);
        }

        let stride = pitch / BYTES_PER_PIXEL;
        let scanout_pixels = stride
            .checked_mul(height)
            .ok_or(VideoError::InvalidDimensions)?;
        let scanout_bytes = pitch
            .checked_mul(height)
            .ok_or(VideoError::InvalidDimensions)?;
        let surface_pixels = width
            .checked_mul(height)
            .ok_or(VideoError::InvalidDimensions)?;
        let surface_bytes = surface_pixels
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or(VideoError::InvalidDimensions)?;

        if scanout_pixels > isize::MAX as usize
            || scanout_bytes > isize::MAX as usize
            || surface_bytes > isize::MAX as usize
            || (address as usize).checked_add(scanout_bytes).is_none()
        {
            return Err(VideoError::InvalidDimensions);
        }

        let red = Channel::new(red_size, red_shift)?;
        let green = Channel::new(green_size, green_shift)?;
        let blue = Channel::new(blue_size, blue_shift)?;

        if red.mask & green.mask != 0 || red.mask & blue.mask != 0 || green.mask & blue.mask != 0 {
            return Err(VideoError::InvalidColorMasks);
        }

        Ok(Self {
            address,
            width,
            height,
            stride,
            red,
            green,
            blue,
        })
    }

    fn pixel_format(self) -> PixelFormat {
        PixelFormat {
            red: self.red,
            green: self.green,
            blue: self.blue,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Rect {
    pub(crate) left: usize,
    pub(crate) top: usize,
    pub(crate) right: usize,
    pub(crate) bottom: usize,
}

pub(crate) const MAX_DAMAGE_REGIONS: usize = 16;

pub(crate) struct Damage {
    pub(crate) bounds: Option<Rect>,
    regions: [Rect; MAX_DAMAGE_REGIONS],
    count: usize,
}

impl Default for Damage {
    fn default() -> Self {
        Self {
            bounds: None,
            regions: [Rect::default(); MAX_DAMAGE_REGIONS],
            count: 0,
        }
    }
}

impl Damage {
    fn mark(&mut self, rect: Rect, full: Rect) {
        self.bounds = Some(match self.bounds {
            Some(current) => Rect {
                left: current.left.min(rect.left),
                top: current.top.min(rect.top),
                right: current.right.max(rect.right),
                bottom: current.bottom.max(rect.bottom),
            },
            None => rect,
        });

        let mut merged = rect;
        let mut index = 0;
        while index < self.count {
            let existing = self.regions[index];
            let union = Rect {
                left: existing.left.min(merged.left),
                top: existing.top.min(merged.top),
                right: existing.right.max(merged.right),
                bottom: existing.bottom.max(merged.bottom),
            };
            let area =
                |value: Rect| (value.right - value.left).saturating_mul(value.bottom - value.top);
            if area(union) <= area(existing).saturating_add(area(merged)) {
                merged = union;
                self.count -= 1;
                self.regions[index] = self.regions[self.count];
            } else {
                index += 1;
            }
        }

        if self.count == MAX_DAMAGE_REGIONS {
            // Fixed-capacity overflow conservatively repaints the complete surface.
            self.regions[0] = full;
            self.count = 1;
        } else {
            self.regions[self.count] = merged;
            self.count += 1;
        }
    }

    pub(crate) fn regions(&self) -> &[Rect] {
        &self.regions[..self.count]
    }

    pub(crate) fn clear(&mut self) {
        self.bounds = None;
        self.count = 0;
    }
}

pub(crate) struct Surface {
    pub(crate) width: usize,
    pub(crate) height: usize,
    pub(crate) pixels: Vec<u32>,
    pub(crate) damage: Damage,
}

impl Surface {
    pub(crate) fn new(width: usize, height: usize) -> Result<Self, VideoError> {
        let pixel_count = width
            .checked_mul(height)
            .ok_or(VideoError::InvalidDimensions)?;
        let byte_count = pixel_count
            .checked_mul(BYTES_PER_PIXEL)
            .ok_or(VideoError::InvalidDimensions)?;
        if byte_count > isize::MAX as usize {
            return Err(VideoError::InvalidDimensions);
        }

        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(pixel_count)
            .map_err(|_| VideoError::AllocationFailed)?;
        pixels.resize(pixel_count, 0);

        Ok(Self {
            width,
            height,
            pixels,
            damage: Damage::default(),
        })
    }

    pub(crate) fn clip_rect(
        &self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
    ) -> Option<Rect> {
        if width == 0 || height == 0 || x >= self.width || y >= self.height {
            return None;
        }

        // Subtraction before addition prevents x + width / y + height overflow.
        let right = x + width.min(self.width - x);
        let bottom = y + height.min(self.height - y);
        Some(Rect {
            left: x,
            top: y,
            right,
            bottom,
        })
    }

    pub(crate) fn put_pixel(&mut self, x: usize, y: usize, pixel: u32) {
        if x >= self.width || y >= self.height {
            return;
        }

        let index = y * self.width + x;
        self.pixels[index] = pixel & 0x00FF_FFFF;
        self.damage.mark(
            Rect {
                left: x,
                top: y,
                right: x + 1,
                bottom: y + 1,
            },
            Rect {
                left: 0,
                top: 0,
                right: self.width,
                bottom: self.height,
            },
        );
    }

    pub(crate) fn fill_rect(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        pixel: u32,
    ) {
        let Some(rect) = self.clip_rect(x, y, width, height) else {
            return;
        };

        let pixel = pixel & 0x00FF_FFFF;
        for row in rect.top..rect.bottom {
            let start = row * self.width + rect.left;
            let end = row * self.width + rect.right;
            self.pixels[start..end].fill(pixel);
        }

        self.damage.mark(
            rect,
            Rect {
                left: 0,
                top: 0,
                right: self.width,
                bottom: self.height,
            },
        );
    }

    pub(crate) fn pixel(&self, x: usize, y: usize) -> u32 {
        self.pixels[y * self.width + x]
    }

    pub(crate) fn copy_rows(&mut self, destination_y: usize, source_y: usize, row_count: usize) {
        if source_y >= self.height || destination_y >= self.height || row_count == 0 {
            return;
        }

        let rows = row_count
            .min(self.height - source_y)
            .min(self.height - destination_y);
        let Some(pixel_count) = self.width.checked_mul(rows) else {
            return;
        };
        let Some(source_start) = source_y.checked_mul(self.width) else {
            return;
        };
        let Some(source_end) = source_start.checked_add(pixel_count) else {
            return;
        };
        let Some(destination_start) = destination_y.checked_mul(self.width) else {
            return;
        };
        if source_end > self.pixels.len()
            || destination_start
                .checked_add(pixel_count)
                .is_none_or(|end| end > self.pixels.len())
        {
            return;
        }

        self.pixels
            .copy_within(source_start..source_end, destination_start);
        self.damage.mark(
            Rect {
                left: 0,
                top: destination_y,
                right: self.width,
                bottom: destination_y + rows,
            },
            Rect {
                left: 0,
                top: 0,
                right: self.width,
                bottom: self.height,
            },
        );
    }
}

#[derive(Clone, Copy)]
struct PixelFormat {
    red: Channel,
    green: Channel,
    blue: Channel,
}

impl PixelFormat {
    fn pack(self, color: (u8, u8, u8)) -> u32 {
        self.red.pack(color.0) | self.green.pack(color.1) | self.blue.pack(color.2)
    }
}

/// Owns the off-screen surface and delegates all physical framebuffer writes
/// to the private scanout backend. Drawing methods do not allocate.
pub(crate) struct Graphics {
    format: PixelFormat,
    surface: Surface,
    scanout: Scanout,
}

impl Graphics {
    pub(crate) fn new(info: FramebufferInfo) -> Result<Self, VideoError> {
        let surface = Surface::new(info.width, info.height)?;
        let scanout = Scanout {
            address: info.address.cast::<u32>(),
            stride: info.stride,
        };
        let format = info.pixel_format();

        Ok(Self {
            format,
            surface,
            scanout,
        })
    }

    pub(crate) fn width(&self) -> usize {
        self.surface.width
    }

    pub(crate) fn height(&self) -> usize {
        self.surface.height
    }

    pub(crate) fn put_pixel(&mut self, x: usize, y: usize, color: (u8, u8, u8)) {
        self.surface.put_pixel(x, y, self.format.pack(color));
    }

    pub(crate) fn fill_rect(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        color: (u8, u8, u8),
    ) {
        self.surface
            .fill_rect(x, y, width, height, self.format.pack(color));
    }

    /// Writes an opaque XRGB8888 pixel after converting it to the validated GOP masks.
    pub(crate) fn put_xrgb_pixel(&mut self, x: usize, y: usize, pixel: u32) {
        let red = ((pixel >> 16) & 0xFF) as u8;
        let green = ((pixel >> 8) & 0xFF) as u8;
        let blue = (pixel & 0xFF) as u8;
        self.surface
            .put_pixel(x, y, self.format.pack((red, green, blue)));
    }

    /// Copies a horizontal XRGB8888 span into the off-screen composition
    /// surface. The common GOP RGB layout avoids per-channel scaling; unusual
    /// but valid GOP masks retain the general conversion path.
    pub(crate) fn write_xrgb_row(&mut self, x: usize, y: usize, pixels: &[u32]) {
        if y >= self.surface.height || x >= self.surface.width || pixels.is_empty() {
            return;
        }
        let count = pixels.len().min(self.surface.width - x);
        let start = y * self.surface.width + x;
        let end = start + count;
        let destination = &mut self.surface.pixels[start..end];

        if self.format.red.maximum == 0xFF
            && self.format.red.shift == 16
            && self.format.green.maximum == 0xFF
            && self.format.green.shift == 8
            && self.format.blue.maximum == 0xFF
            && self.format.blue.shift == 0
        {
            // Kernel surface pixels are normalized when the user frame is
            // accepted, so the common RGB layout needs only a bulk row copy.
            destination.copy_from_slice(&pixels[..count]);
        } else {
            for (destination, &pixel) in destination.iter_mut().zip(&pixels[..count]) {
                let red = ((pixel >> 16) & 0xFF) as u8;
                let green = ((pixel >> 8) & 0xFF) as u8;
                let blue = (pixel & 0xFF) as u8;
                *destination = self.format.pack((red, green, blue));
            }
        }

        self.surface.damage.mark(
            Rect {
                left: x,
                top: y,
                right: x + count,
                bottom: y + 1,
            },
            Rect {
                left: 0,
                top: 0,
                right: self.surface.width,
                bottom: self.surface.height,
            },
        );
    }

    /// Copies an XRGB8888 rectangle and records its damage once.
    /// Source and destination coordinates must already be clipped by the caller.
    pub(crate) fn write_xrgb_region(
        &mut self,
        x: usize,
        y: usize,
        pixels: &[u32],
        source_width: usize,
        source_x: usize,
        source_y: usize,
        width: usize,
        height: usize,
    ) {
        if width == 0 || height == 0 || source_width == 0 {
            return;
        }
        let Some(source_right) = source_x.checked_add(width) else {
            return;
        };
        let Some(source_bottom) = source_y.checked_add(height) else {
            return;
        };
        let Some(destination_right) = x.checked_add(width) else {
            return;
        };
        let Some(destination_bottom) = y.checked_add(height) else {
            return;
        };
        let Some(source_end) = source_bottom.checked_mul(source_width) else {
            return;
        };
        if source_right > source_width
            || source_end > pixels.len()
            || destination_right > self.surface.width
            || destination_bottom > self.surface.height
        {
            return;
        }

        let direct_rgb = self.format.red.maximum == 0xFF
            && self.format.red.shift == 16
            && self.format.green.maximum == 0xFF
            && self.format.green.shift == 8
            && self.format.blue.maximum == 0xFF
            && self.format.blue.shift == 0;
        if direct_rgb
            && x == 0
            && source_x == 0
            && width == source_width
            && width == self.surface.width
        {
            // A full-width rectangle is contiguous in both buffers. Copy it
            // once instead of issuing one slice copy per row.
            let source_start = source_y * source_width;
            let destination_start = y * self.surface.width;
            let pixel_count = width * height;
            self.surface.pixels[destination_start..destination_start + pixel_count]
                .copy_from_slice(&pixels[source_start..source_start + pixel_count]);
        } else {
            for row in 0..height {
                let source_start = (source_y + row) * source_width + source_x;
                let destination_start = (y + row) * self.surface.width + x;
                let source = &pixels[source_start..source_start + width];
                let destination =
                    &mut self.surface.pixels[destination_start..destination_start + width];
                if direct_rgb {
                    // Kernel-owned surface pixels are normalized when the user
                    // frame is accepted, so composition needs only the bulk copy.
                    destination.copy_from_slice(source);
                } else {
                    for (destination, &pixel) in destination.iter_mut().zip(source) {
                        let red = ((pixel >> 16) & 0xFF) as u8;
                        let green = ((pixel >> 8) & 0xFF) as u8;
                        let blue = (pixel & 0xFF) as u8;
                        *destination = self.format.pack((red, green, blue));
                    }
                }
            }
        }

        self.surface.damage.mark(
            Rect {
                left: x,
                top: y,
                right: destination_right,
                bottom: destination_bottom,
            },
            Rect {
                left: 0,
                top: 0,
                right: self.surface.width,
                bottom: self.surface.height,
            },
        );
    }

    /// Copies rows within the off-screen surface using memmove semantics.
    pub(crate) fn copy_rows(&mut self, destination_y: usize, source_y: usize, row_count: usize) {
        self.surface.copy_rows(destination_y, source_y, row_count);
    }

    /// Presents the accumulated bounding rectangle, then clears the damage.
    /// The scanout operation is synchronous and best-effort; it does not
    /// provide VSync or tear-free guarantees.
    pub(crate) fn present(&mut self) {
        if self.surface.damage.bounds.is_some() {
            let mut streamed = false;
            for &damage in self.surface.damage.regions() {
                streamed |= self.scanout.present(&self.surface, damage);
            }
            if streamed {
                finish_scanout_writes();
            }
            self.surface.damage.clear();
        }
    }
}

// Limine maps x86-64 framebuffer regions as write-combining when PAT is
// available. Streaming stores avoid polluting the CPU cache with write-only
// scanout data; short spans retain memcpy's lower setup cost.
#[cfg(target_arch = "x86_64")]
unsafe fn copy_scanout_pixels(destination: *mut u32, source: *const u32, count: usize) -> bool {
    if count < 64 {
        unsafe { core::ptr::copy_nonoverlapping(source, destination, count) };
        return false;
    }

    let prefix = ((16 - (destination as usize & 15)) & 15) / size_of::<u32>();
    if prefix != 0 {
        unsafe { core::ptr::copy_nonoverlapping(source, destination, prefix) };
    }

    let mut index = prefix;
    while index + 4 <= count {
        // SAFETY: SSE2 is verified during CPU initialization; destination is
        // 16-byte aligned, source is readable for four pixels, and the two
        // buffers are distinct. The XMM clobber is explicit for the compiler.
        unsafe {
            core::arch::asm!(
                "movdqu xmm0, xmmword ptr [{source}]",
                "movntdq xmmword ptr [{destination}], xmm0",
                source = in(reg) source.add(index),
                destination = in(reg) destination.add(index),
                out("xmm0") _,
                options(nostack, preserves_flags),
            );
        }
        index += 4;
    }

    if index < count {
        unsafe {
            core::ptr::copy_nonoverlapping(source.add(index), destination.add(index), count - index)
        };
    }
    true
}

#[cfg(not(target_arch = "x86_64"))]
unsafe fn copy_scanout_pixels(destination: *mut u32, source: *const u32, count: usize) -> bool {
    unsafe { core::ptr::copy_nonoverlapping(source, destination, count) };
    false
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn finish_scanout_writes() {
    // SAFETY: SFENCE is available with the SSE2 feature verified at boot.
    unsafe { core::arch::asm!("sfence", options(nostack, preserves_flags)) };
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn finish_scanout_writes() {}

struct Scanout {
    address: *mut u32,
    stride: usize,
}

impl Scanout {
    fn present(&mut self, surface: &Surface, damage: Rect) -> bool {
        let row_width = damage.right - damage.left;
        let mut streamed = false;
        if damage.left == 0 && damage.right == surface.width && self.stride == surface.width {
            // With matching packed strides the entire full-width rectangle is
            // contiguous in scanout as well as in the retained surface.
            let source_start = damage.top * surface.width;
            let pixel_count = row_width * (damage.bottom - damage.top);
            // SAFETY: damage is clipped to the framebuffer dimensions;
            // FramebufferInfo validated the mapped writable range and stride;
            // source belongs to the distinct kernel-owned surface allocation,
            // so the source and destination ranges cannot overlap.
            streamed = unsafe {
                copy_scanout_pixels(
                    self.address.add(damage.top * self.stride),
                    surface.pixels.as_ptr().add(source_start),
                    pixel_count,
                )
            };
        } else {
            for row in damage.top..damage.bottom {
                let source_start = row * surface.width + damage.left;
                let destination_start = row * self.stride + damage.left;
                let source = &surface.pixels[source_start..source_start + row_width];

                // SAFETY: damage is clipped to the framebuffer dimensions;
                // FramebufferInfo validated the mapped writable range and stride;
                // source belongs to the distinct kernel-owned surface allocation,
                // so the source and destination ranges cannot overlap.
                streamed |= unsafe {
                    copy_scanout_pixels(
                        self.address.add(destination_start),
                        source.as_ptr(),
                        row_width,
                    )
                };
            }
        }

        streamed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL: u32 = 0xA5A5_5A5A;

    fn info(
        scanout: &mut [u32],
        width: u64,
        height: u64,
        pitch: u64,
        masks: [(u8, u8); 3],
    ) -> FramebufferInfo {
        FramebufferInfo::new(
            scanout.as_mut_ptr().cast::<u8>(),
            width,
            height,
            pitch,
            32,
            FRAMEBUFFER_RGB,
            masks[0].0,
            masks[0].1,
            masks[1].0,
            masks[1].1,
            masks[2].0,
            masks[2].1,
        )
        .unwrap()
    }

    fn rgb_info(scanout: &mut [u32], width: u64, height: u64, pitch: u64) -> FramebufferInfo {
        info(scanout, width, height, pitch, [(8, 16), (8, 8), (8, 0)])
    }

    #[test]
    fn packs_rgb_channels_and_leaves_reserved_bits_zero() {
        let mut scanout = [SENTINEL; 4];
        let normal_info = rgb_info(&mut scanout, 1, 1, 4);
        assert_eq!(normal_info.pixel_format().pack((255, 128, 0)), 0x00FF_8000);

        let mut reversed_scanout = [SENTINEL; 4];
        let reversed = info(&mut reversed_scanout, 1, 1, 4, [(8, 0), (8, 8), (8, 16)]);
        assert_eq!(reversed.pixel_format().pack((255, 128, 0)), 0x0000_80FF);

        let mut compact_scanout = [SENTINEL; 4];
        let compact = info(&mut compact_scanout, 1, 1, 4, [(5, 11), (6, 5), (5, 0)]);
        assert_eq!(compact.pixel_format().pack((255, 128, 0)), 0x0000_FC00);
    }

    #[test]
    fn validates_pixel_format_dimensions_pitch_and_masks() {
        let mut scanout = [SENTINEL; 16];
        let pointer = scanout.as_mut_ptr().cast::<u8>();

        assert_eq!(
            FramebufferInfo::new(pointer, 1, 1, 4, 24, FRAMEBUFFER_RGB, 8, 16, 8, 8, 8, 0)
                .unwrap_err(),
            VideoError::UnsupportedPixelFormat
        );
        assert_eq!(
            FramebufferInfo::new(pointer, 1, 1, 4, 32, 0, 8, 16, 8, 8, 8, 0).unwrap_err(),
            VideoError::UnsupportedPixelFormat
        );
        assert_eq!(
            FramebufferInfo::new(pointer, 0, 1, 4, 32, FRAMEBUFFER_RGB, 8, 16, 8, 8, 8, 0)
                .unwrap_err(),
            VideoError::InvalidDimensions
        );
        assert_eq!(
            FramebufferInfo::new(pointer, 2, 1, 7, 32, FRAMEBUFFER_RGB, 8, 16, 8, 8, 8, 0)
                .unwrap_err(),
            VideoError::InvalidPitch
        );
        assert_eq!(
            FramebufferInfo::new(pointer, 2, 1, 4, 32, FRAMEBUFFER_RGB, 8, 16, 8, 8, 8, 0)
                .unwrap_err(),
            VideoError::InvalidPitch
        );
        assert_eq!(
            FramebufferInfo::new(pointer, 1, 1, 4, 32, FRAMEBUFFER_RGB, 8, 0, 8, 0, 8, 16)
                .unwrap_err(),
            VideoError::InvalidColorMasks
        );
        assert_eq!(
            FramebufferInfo::new(pointer, 1, 1, 4, 32, FRAMEBUFFER_RGB, 8, 26, 8, 8, 8, 0)
                .unwrap_err(),
            VideoError::InvalidColorMasks
        );
        assert_eq!(
            FramebufferInfo::new(pointer, 1, 1, 4, 32, FRAMEBUFFER_RGB, 0, 16, 8, 8, 8, 0)
                .unwrap_err(),
            VideoError::InvalidColorMasks
        );
        assert_eq!(
            FramebufferInfo::new(
                core::ptr::null_mut(),
                1,
                1,
                4,
                32,
                FRAMEBUFFER_RGB,
                8,
                16,
                8,
                8,
                8,
                0
            )
            .unwrap_err(),
            VideoError::NullFramebuffer
        );
        assert_eq!(
            FramebufferInfo::new(
                (usize::MAX - 3) as *mut u8,
                1,
                2,
                4,
                32,
                FRAMEBUFFER_RGB,
                8,
                16,
                8,
                8,
                8,
                0,
            )
            .unwrap_err(),
            VideoError::InvalidDimensions
        );
    }

    #[test]
    fn writes_xrgb_region_and_tracks_damage_once() {
        let mut scanout = [SENTINEL; 16];
        let info = rgb_info(&mut scanout, 4, 4, 16);
        let mut graphics = Graphics::new(info).unwrap();
        let source = [
            0x0000_0001,
            0x0000_0002,
            0x0000_0003,
            0x0000_0004,
            0x0000_0011,
            0x0000_0012,
            0x0000_0013,
            0x0000_0014,
            0x0000_0021,
            0x0000_0022,
            0x0000_0023,
            0x0000_0024,
            0x0000_0031,
            0x0000_0032,
            0x0000_0033,
            0x0000_0034,
        ];

        graphics.write_xrgb_region(1, 1, &source, 4, 1, 1, 2, 2);

        assert_eq!(graphics.surface.pixels[5], 0x0000_0012);
        assert_eq!(graphics.surface.pixels[6], 0x0000_0013);
        assert_eq!(graphics.surface.pixels[9], 0x0000_0022);
        assert_eq!(graphics.surface.pixels[10], 0x0000_0023);
        assert_eq!(
            graphics.surface.damage.bounds,
            Some(Rect {
                left: 1,
                top: 1,
                right: 3,
                bottom: 3,
            })
        );
    }

    #[test]
    fn full_width_xrgb_region_copies_contiguous_rows() {
        let mut scanout = [SENTINEL; 16];
        let info = rgb_info(&mut scanout, 4, 4, 16);
        let mut graphics = Graphics::new(info).unwrap();
        let source = [1, 2, 3, 4, 11, 12, 13, 14, 21, 22, 23, 24, 31, 32, 33, 34];

        graphics.write_xrgb_region(0, 1, &source, 4, 0, 0, 4, 2);
        assert_eq!(
            &graphics.surface.pixels[4..12],
            &[1, 2, 3, 4, 11, 12, 13, 14]
        );
        graphics.present();
        assert_eq!(&scanout[4..12], &[1, 2, 3, 4, 11, 12, 13, 14]);
        assert_eq!(&scanout[..4], &[SENTINEL; 4]);
        assert_eq!(&scanout[12..], &[SENTINEL; 4]);
    }

    #[test]
    fn partial_scanout_streaming_copy_handles_unaligned_edges_and_row_tails() {
        const WIDTH: usize = 80;
        const HEIGHT: usize = 3;
        let mut scanout = [SENTINEL; WIDTH * HEIGHT];
        let info = rgb_info(
            &mut scanout,
            WIDTH as u64,
            HEIGHT as u64,
            (WIDTH * 4) as u64,
        );
        let mut graphics = Graphics::new(info).unwrap();

        graphics.fill_rect(3, 0, 70, 2, (0x12, 0x34, 0x56));
        graphics.present();

        for row in 0..HEIGHT {
            for column in 0..WIDTH {
                let expected = if row < 2 && (3..73).contains(&column) {
                    0x0012_3456
                } else {
                    SENTINEL
                };
                assert_eq!(scanout[row * WIDTH + column], expected);
            }
        }
    }

    #[test]
    fn full_width_scanout_copy_preserves_unmodified_rows() {
        let mut scanout = [SENTINEL; 16];
        let info = rgb_info(&mut scanout, 4, 4, 16);
        let mut graphics = Graphics::new(info).unwrap();

        graphics.fill_rect(0, 1, 4, 2, (0x12, 0x34, 0x56));
        graphics.present();

        assert_eq!(&scanout[..4], &[SENTINEL; 4]);
        assert_eq!(&scanout[4..12], &[0x0012_3456; 8]);
        assert_eq!(&scanout[12..], &[SENTINEL; 4]);
    }

    #[test]
    fn surface_writes_normalize_unused_xrgb_channel() {
        let mut surface = Surface::new(2, 2).unwrap();
        surface.put_pixel(0, 0, 0xAB12_3456);
        surface.fill_rect(1, 0, 1, 1, 0xCD65_4321);
        assert_eq!(surface.pixels[0], 0x0012_3456);
        assert_eq!(surface.pixels[1], 0x0065_4321);
    }

    #[test]
    fn clips_rectangles_and_ignores_out_of_bounds_pixels_without_overflow() {
        let mut scanout = [SENTINEL; 16];
        let info = rgb_info(&mut scanout, 4, 4, 16);
        let mut graphics = Graphics::new(info).unwrap();

        graphics.fill_rect(usize::MAX - 1, 0, usize::MAX, 1, (255, 0, 0));
        graphics.put_pixel(4, 0, (255, 0, 0));
        graphics.fill_rect(2, 2, usize::MAX, usize::MAX, (0, 0, 255));

        assert_eq!(graphics.surface.pixels[10], 0x0000_00FF);
        assert_eq!(graphics.surface.pixels[11], 0x0000_00FF);
        assert_eq!(graphics.surface.pixels[14], 0x0000_00FF);
        assert_eq!(graphics.surface.pixels[15], 0x0000_00FF);
        assert!(
            graphics.surface.pixels[..10]
                .iter()
                .all(|pixel| *pixel == 0)
        );
        assert_eq!(
            graphics.surface.damage.bounds,
            Some(Rect {
                left: 2,
                top: 2,
                right: 4,
                bottom: 4,
            })
        );
    }

    #[test]
    fn dirty_region_union_is_bounded_and_cleared_after_presentation() {
        let mut scanout = [SENTINEL; 16];
        let info = rgb_info(&mut scanout, 4, 4, 16);
        let mut graphics = Graphics::new(info).unwrap();

        graphics.put_pixel(1, 1, (255, 0, 0));
        graphics.fill_rect(3, 3, usize::MAX, usize::MAX, (0, 255, 0));
        assert_eq!(
            graphics.surface.damage.bounds,
            Some(Rect {
                left: 1,
                top: 1,
                right: 4,
                bottom: 4,
            })
        );

        graphics.present();
        assert_eq!(graphics.surface.damage.bounds, None);
        assert!(graphics.surface.damage.regions().is_empty());
    }

    #[test]
    fn presentation_respects_pitch_and_preserves_padding_and_untouched_pixels() {
        // A 3-pixel visible row with 2 padding pixels uses a 5-u32 scanout stride.
        let mut scanout = [SENTINEL; 10];
        let info = rgb_info(&mut scanout, 3, 2, 20);
        let mut graphics = Graphics::new(info).unwrap();

        graphics.fill_rect(1, 0, 1, 2, (255, 0, 0));
        graphics.present();

        assert_eq!(scanout[1], 0x00FF_0000);
        assert_eq!(scanout[6], 0x00FF_0000);
        for index in [0, 2, 3, 4, 5, 7, 8, 9] {
            assert_eq!(scanout[index], SENTINEL, "scanout index {index}");
        }
    }

    #[test]
    fn presentation_unrolled_scanout_writes_preserve_odd_width_tail_and_pitch() {
        let mut scanout = [SENTINEL; 18];
        let info = rgb_info(&mut scanout, 7, 2, 9 * 4);
        let mut graphics = Graphics::new(info).unwrap();

        graphics.fill_rect(1, 0, 5, 2, (0x12, 0x34, 0x56));
        graphics.present();

        for row in 0..2 {
            let base = row * 9;
            assert_eq!(scanout[base], SENTINEL);
            for column in 1..6 {
                assert_eq!(scanout[base + column], 0x0012_3456);
            }
            for column in 6..9 {
                assert_eq!(scanout[base + column], SENTINEL);
            }
        }
    }

    #[test]
    fn damage_region_capacity_overflow_falls_back_to_full_surface() {
        let mut scanout = [SENTINEL; 128 * 128];
        let info = rgb_info(&mut scanout, 128, 128, 128 * 4);
        let mut graphics = Graphics::new(info).unwrap();

        for index in 0..=MAX_DAMAGE_REGIONS {
            let offset = index * 7;
            graphics.fill_rect(offset, offset, 1, 1, (255, 0, 0));
        }

        assert_eq!(graphics.surface.damage.regions().len(), 1);
        assert_eq!(
            graphics.surface.damage.regions()[0],
            Rect {
                left: 0,
                top: 0,
                right: 128,
                bottom: 128
            }
        );
    }

    #[test]
    fn disjoint_damage_regions_present_without_copying_the_corridor() {
        let mut scanout = [SENTINEL; 32];
        let info = rgb_info(&mut scanout, 8, 4, 32);
        let mut graphics = Graphics::new(info).unwrap();

        graphics.fill_rect(0, 0, 1, 1, (255, 0, 0));
        graphics.fill_rect(6, 2, 1, 1, (0, 0, 255));
        assert_eq!(graphics.surface.damage.regions().len(), 2);

        graphics.present();

        assert_eq!(scanout[0], 0x00FF_0000);
        assert_eq!(scanout[2 * 8 + 6], 0x0000_00FF);
        assert_eq!(scanout[2 * 8 + 2], SENTINEL);
        assert_eq!(scanout[3 * 8 + 7], SENTINEL);
    }

    #[test]
    fn row_copy_uses_surface_stride_and_marks_destination_damage() {
        let mut scanout = [SENTINEL; 9];
        let info = rgb_info(&mut scanout, 3, 3, 12);
        let mut graphics = Graphics::new(info).unwrap();

        graphics.fill_rect(0, 0, 3, 1, (255, 0, 0));
        graphics.fill_rect(0, 1, 3, 1, (0, 255, 0));
        graphics.fill_rect(0, 2, 3, 1, (0, 0, 255));
        graphics.present();

        graphics.copy_rows(0, 1, 2);
        graphics.present();

        assert_eq!(&scanout[0..3], &[0x0000_FF00; 3]);
        assert_eq!(&scanout[3..6], &[0x0000_00FF; 3]);
        assert_eq!(&scanout[6..9], &[0x0000_00FF; 3]);
    }
}
