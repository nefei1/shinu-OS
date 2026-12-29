extern crate alloc;

mod graphics {
    use alloc::vec::Vec;

    pub(crate) const FRAMEBUFFER_RGB: u8 = 1;
    pub(crate) const MAX_DAMAGE_REGIONS: usize = 16;

    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct Rect {
        pub(crate) left: usize,
        pub(crate) top: usize,
        pub(crate) right: usize,
        pub(crate) bottom: usize,
    }

    #[derive(Clone, Copy, Debug)]
    pub(crate) enum VideoError {
        UnsupportedPixelFormat,
        InvalidDimensions,
        InvalidPitch,
        InvalidColorMasks,
        NullFramebuffer,
        AllocationFailed,
        AlreadyInitialized,
    }

    pub(crate) struct FramebufferInfo {
        address: *mut u8,
        width: usize,
        height: usize,
    }

    impl FramebufferInfo {
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn new(
            address: *mut u8,
            width: u64,
            height: u64,
            _pitch: u64,
            _bits_per_pixel: u16,
            _format: u8,
            _red_size: u8,
            _red_position: u8,
            _green_size: u8,
            _green_position: u8,
            _blue_size: u8,
            _blue_position: u8,
        ) -> Result<Self, VideoError> {
            if address.is_null() || width == 0 || height == 0 {
                return Err(VideoError::InvalidDimensions);
            }
            let width = usize::try_from(width).map_err(|_| VideoError::InvalidDimensions)?;
            let height = usize::try_from(height).map_err(|_| VideoError::InvalidDimensions)?;
            Ok(Self {
                address,
                width,
                height,
            })
        }
    }

    pub(crate) struct Damage {
        pub(crate) bounds: Option<Rect>,
        regions: [Rect; MAX_DAMAGE_REGIONS],
        count: usize,
    }

    impl Damage {
        fn mark(&mut self, rect: Rect) {
            self.bounds = Some(match self.bounds {
                Some(old) => Rect {
                    left: old.left.min(rect.left),
                    top: old.top.min(rect.top),
                    right: old.right.max(rect.right),
                    bottom: old.bottom.max(rect.bottom),
                },
                None => rect,
            });
            self.regions[0] = self.bounds.unwrap();
            self.count = 1;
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
        height: usize,
        pub(crate) pixels: Vec<u32>,
        pub(crate) damage: Damage,
    }

    impl Surface {
        pub(crate) fn new(width: usize, height: usize) -> Result<Self, VideoError> {
            let count = width
                .checked_mul(height)
                .ok_or(VideoError::InvalidDimensions)?;
            if width == 0 || height == 0 {
                return Err(VideoError::InvalidDimensions);
            }
            let mut pixels = Vec::new();
            pixels
                .try_reserve_exact(count)
                .map_err(|_| VideoError::AllocationFailed)?;
            pixels.resize(count, 0);
            Ok(Self {
                width,
                height,
                pixels,
                damage: Damage {
                    bounds: None,
                    regions: [Rect::default(); MAX_DAMAGE_REGIONS],
                    count: 0,
                },
            })
        }

        fn mark(&mut self, left: usize, top: usize, right: usize, bottom: usize) {
            if left >= right || top >= bottom {
                return;
            }
            self.damage.mark(Rect {
                left,
                top,
                right,
                bottom,
            });
        }

        pub(crate) fn put_pixel(&mut self, x: usize, y: usize, pixel: u32) {
            if x < self.width && y < self.height {
                self.pixels[y * self.width + x] = pixel;
                self.mark(x, y, x + 1, y + 1);
            }
        }

        pub(crate) fn fill_rect(
            &mut self,
            x: usize,
            y: usize,
            width: usize,
            height: usize,
            pixel: u32,
        ) {
            let right = x.saturating_add(width).min(self.width);
            let bottom = y.saturating_add(height).min(self.height);
            for row in y.min(self.height)..bottom {
                for column in x.min(self.width)..right {
                    self.pixels[row * self.width + column] = pixel;
                }
            }
            self.mark(x.min(self.width), y.min(self.height), right, bottom);
        }

        pub(crate) fn pixel(&self, x: usize, y: usize) -> u32 {
            self.pixels[y * self.width + x]
        }

        pub(crate) fn copy_rows(&mut self, destination_y: usize, source_y: usize, rows: usize) {
            if destination_y.saturating_add(rows) > self.height
                || source_y.saturating_add(rows) > self.height
            {
                return;
            }
            let start = source_y * self.width;
            let end = (source_y + rows) * self.width;
            let destination = destination_y * self.width;
            self.pixels.copy_within(start..end, destination);
            self.mark(0, destination_y, self.width, destination_y + rows);
        }
    }

    pub(crate) struct Graphics {
        address: *mut u32,
        width: usize,
        height: usize,
        pixels: Vec<u32>,
    }

    impl Graphics {
        pub(crate) fn new(info: FramebufferInfo) -> Result<Self, VideoError> {
            let count = info
                .width
                .checked_mul(info.height)
                .ok_or(VideoError::InvalidDimensions)?;
            let mut pixels = Vec::new();
            pixels
                .try_reserve_exact(count)
                .map_err(|_| VideoError::AllocationFailed)?;
            pixels.resize(count, 0);
            Ok(Self {
                address: info.address.cast::<u32>(),
                width: info.width,
                height: info.height,
                pixels,
            })
        }

        pub(crate) fn width(&self) -> usize {
            self.width
        }
        pub(crate) fn height(&self) -> usize {
            self.height
        }

        pub(crate) fn put_xrgb_pixel(&mut self, x: usize, y: usize, pixel: u32) {
            if x < self.width && y < self.height {
                self.pixels[y * self.width + x] = pixel & 0x00FF_FFFF;
            }
        }

        pub(crate) fn write_xrgb_row(&mut self, x: usize, y: usize, pixels: &[u32]) {
            if y >= self.height || x >= self.width || pixels.is_empty() {
                return;
            }
            let count = pixels.len().min(self.width - x);
            let start = y * self.width + x;
            let end = start + count;
            for (destination, &pixel) in self.pixels[start..end].iter_mut().zip(&pixels[..count]) {
                *destination = pixel & 0x00FF_FFFF;
            }
        }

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
                || destination_right > self.width
                || destination_bottom > self.height
            {
                return;
            }
            for row in 0..height {
                let source_start = (source_y + row) * source_width + source_x;
                let destination_start = (y + row) * self.width + x;
                self.pixels[destination_start..destination_start + width]
                    .copy_from_slice(&pixels[source_start..source_start + width]);
            }
        }

        pub(crate) fn present(&mut self) {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    self.pixels.as_ptr(),
                    self.address,
                    self.pixels.len(),
                );
            }
        }
    }
}

mod scheduler {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct ProcessId(u64);

    impl ProcessId {
        pub(crate) fn from_raw(raw: u64) -> Option<Self> {
            (raw != 0).then_some(Self(raw))
        }
    }
}

mod paging {
    pub(crate) fn current_user_range_accessible(_address: u64, _length: usize) -> bool {
        true
    }

    pub(crate) fn current_user_strided_range_accessible(
        _row_start: u64,
        _row_stride: usize,
        _row_offset: usize,
        _row_bytes: usize,
        _rows: usize,
    ) -> bool {
        true
    }
}

#[path = "../../../src/display.rs"]
mod display;
