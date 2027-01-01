use alloc::vec::Vec;

/// Bulk raster work observed during one explicitly enabled render interval.
#[derive(Clone, Copy, Default)]
pub struct CanvasRenderStats {
    pub copy_ops: u64,
    pub copy_pixels: u64,
    pub fill_ops: u64,
    pub fill_pixels: u64,
    /// Diagonal line calls rasterized by the scalar pixel path.
    pub line_ops: u64,
    /// Visible pixels written by diagonal line calls.
    pub line_pixels: u64,
    pub text_glyphs: u64,
    pub text_pixels: u64,
    /// Time spent rasterizing text while text telemetry is enabled.
    pub text_render_us: u64,
    /// Number of text raster calls measured in the diagnostic interval.
    pub text_render_calls: u64,
}

#[inline]
fn text_perf_counter_micros(enabled: bool) -> Option<u64> {
    #[cfg(target_os = "none")]
    {
        enabled.then(crate::performance_counter_micros)
    }
    #[cfg(not(target_os = "none"))]
    {
        let _ = enabled;
        None
    }
}

/// Client-side XRGB8888 pixel buffer with bounded damage tracking.
pub struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
    damage: Option<(usize, usize, usize, usize)>,
    damage_regions: [(usize, usize, usize, usize); crate::display_abi::MAX_DAMAGE_RECTS],
    damage_count: usize,
    clip: Option<(usize, usize, usize, usize)>,
    render_stats_enabled: bool,
    text_render_stats_enabled: bool,
    text_timing_enabled: bool,
    render_stats: CanvasRenderStats,
}

impl Canvas {
    pub fn new(width: usize, height: usize, max_bytes: usize) -> Result<Self, i64> {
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
            damage_regions: [(0, 0, 0, 0); crate::display_abi::MAX_DAMAGE_RECTS],
            damage_count: 0,
            clip: None,
            render_stats_enabled: false,
            text_render_stats_enabled: false,
            text_timing_enabled: false,
            render_stats: CanvasRenderStats::default(),
        })
    }

    pub const fn width(&self) -> usize {
        self.width
    }

    pub const fn height(&self) -> usize {
        self.height
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    pub(crate) const fn damage_rect(&self) -> Option<(usize, usize, usize, usize)> {
        self.damage
    }

    pub(crate) fn clear_damage(&mut self) {
        self.damage = None;
        self.damage_count = 0;
    }

    /// Enables bounded bulk-operation counters for the next compositor pass.
    /// Ordinary client drawing does not pay counter-update costs while disabled.
    pub fn reset_render_stats(&mut self) {
        self.render_stats = CanvasRenderStats::default();
        self.render_stats_enabled = true;
        self.text_render_stats_enabled = true;
        self.text_timing_enabled = false;
    }

    /// Enables only text-raster counters, avoiding fill/copy accounting overhead.
    pub fn reset_text_render_stats(&mut self) {
        self.render_stats_enabled = false;
        self.render_stats.text_glyphs = 0;
        self.render_stats.text_pixels = 0;
        self.render_stats.text_render_us = 0;
        self.render_stats.text_render_calls = 0;
        self.text_render_stats_enabled = true;
        self.text_timing_enabled = false;
    }

    /// Enables text counters and high-resolution timing for a diagnostic render.
    pub fn reset_render_stats_with_text_timing(&mut self) {
        self.reset_render_stats();
        self.text_timing_enabled = true;
    }

    /// Enables only text-raster counters and high-resolution timing.
    pub fn reset_text_render_stats_with_timing(&mut self) {
        self.reset_text_render_stats();
        self.text_timing_enabled = true;
    }

    /// Returns and disables text-raster counters without touching other counters.
    pub fn take_text_render_stats(&mut self) -> (u64, u64, u64, u64) {
        self.text_render_stats_enabled = false;
        self.text_timing_enabled = false;
        (
            core::mem::replace(&mut self.render_stats.text_glyphs, 0),
            core::mem::replace(&mut self.render_stats.text_pixels, 0),
            core::mem::replace(&mut self.render_stats.text_render_us, 0),
            core::mem::replace(&mut self.render_stats.text_render_calls, 0),
        )
    }

    /// Returns and disables the counters collected since reset_render_stats.
    pub fn take_render_stats(&mut self) -> CanvasRenderStats {
        self.render_stats_enabled = false;
        self.text_render_stats_enabled = false;
        self.text_timing_enabled = false;
        core::mem::replace(&mut self.render_stats, CanvasRenderStats::default())
    }

    pub(crate) fn pixel(&self, x: usize, y: usize) -> Option<u32> {
        if x >= self.width || y >= self.height {
            return None;
        }
        self.pixels
            .get(y.checked_mul(self.width)?.checked_add(x)?)
            .copied()
    }

    /// Restricts subsequent drawing operations to one canvas-local rectangle.
    /// The clip is intersected with the canvas and is allocation-free.
    pub fn set_clip_rect(&mut self, x: i32, y: i32, width: u32, height: u32) {
        let left = (x as i64).max(0).min(self.width as i64);
        let top = (y as i64).max(0).min(self.height as i64);
        let right = (x as i64)
            .saturating_add(width as i64)
            .max(0)
            .min(self.width as i64);
        let bottom = (y as i64)
            .saturating_add(height as i64)
            .max(0)
            .min(self.height as i64);
        self.clip = Some((
            left as usize,
            top as usize,
            right.max(left) as usize,
            bottom.max(top) as usize,
        ));
    }

    pub fn reset_clip(&mut self) {
        self.clip = None;
    }

    fn mark(&mut self, mut left: usize, mut top: usize, mut right: usize, mut bottom: usize) {
        if let Some((clip_left, clip_top, clip_right, clip_bottom)) = self.clip {
            left = left.max(clip_left);
            top = top.max(clip_top);
            right = right.min(clip_right);
            bottom = bottom.min(clip_bottom);
        }
        if left >= right || top >= bottom {
            return;
        }

        // A previous invalidation already covers this entire draw. In
        // particular, terminal redraws commonly clear the full canvas before
        // issuing thousands of glyph updates; do not rescan/normalize the
        // bounded region list for each glyph in that case.
        if self.damage_regions[..self.damage_count]
            .iter()
            .any(|&(region_left, region_top, region_right, region_bottom)| {
                region_left <= left
                    && region_top <= top
                    && region_right >= right
                    && region_bottom >= bottom
            })
        {
            return;
        }

        self.damage = Some(match self.damage {
            Some((l, t, r, b)) => (l.min(left), t.min(top), r.max(right), b.max(bottom)),
            None => (left, top, right, bottom),
        });

        let mut merged = (left, top, right, bottom);
        // A merge can expand the candidate so that it becomes exactly
        // mergeable with a region already examined in this pass. Restart
        // until stable; otherwise overlapping regions survive and cause
        // duplicate compositor work on the same output pixels.
        let mut changed = true;
        while changed {
            changed = false;
            let mut index = 0;
            while index < self.damage_count {
                let existing = self.damage_regions[index];
                let union = (
                    existing.0.min(merged.0),
                    existing.1.min(merged.1),
                    existing.2.max(merged.2),
                    existing.3.max(merged.3),
                );
                let area = |rect: (usize, usize, usize, usize)| {
                    (rect.2 - rect.0).saturating_mul(rect.3 - rect.1)
                };
                let overlap_left = existing.0.max(merged.0);
                let overlap_top = existing.1.max(merged.1);
                let overlap_right = existing.2.min(merged.2);
                let overlap_bottom = existing.3.min(merged.3);
                let overlap = if overlap_left < overlap_right && overlap_top < overlap_bottom {
                    area((overlap_left, overlap_top, overlap_right, overlap_bottom))
                } else {
                    0
                };
                let exact_coverage = area(existing)
                    .saturating_add(area(merged))
                    .saturating_sub(overlap);
                if area(union) <= exact_coverage {
                    merged = union;
                    self.damage_count -= 1;
                    self.damage_regions[index] = self.damage_regions[self.damage_count];
                    changed = true;
                } else {
                    index += 1;
                }
            }
        }
        if self.damage_count < crate::display_abi::MAX_DAMAGE_RECTS {
            self.damage_regions[self.damage_count] = merged;
            self.damage_count += 1;
            return;
        }

        // Preserve sparse damage when the fixed ABI region budget is full.
        // Merge the pair with the least additional bounding-box area instead
        // of promoting a seventeenth small update to a full-canvas present.
        type DamageRect = (usize, usize, usize, usize);
        let area = |rect: DamageRect| (rect.2 - rect.0).saturating_mul(rect.3 - rect.1);
        let union = |left: DamageRect, right: DamageRect| {
            (
                left.0.min(right.0),
                left.1.min(right.1),
                left.2.max(right.2),
                left.3.max(right.3),
            )
        };
        let merge_cost = |left: DamageRect, right: DamageRect| {
            let combined = union(left, right);
            let overlap_left = left.0.max(right.0);
            let overlap_top = left.1.max(right.1);
            let overlap_right = left.2.min(right.2);
            let overlap_bottom = left.3.min(right.3);
            let overlap = if overlap_left < overlap_right && overlap_top < overlap_bottom {
                area((overlap_left, overlap_top, overlap_right, overlap_bottom))
            } else {
                0
            };
            let exact_coverage = area(left)
                .saturating_add(area(right))
                .saturating_sub(overlap);
            (area(combined).saturating_sub(exact_coverage), combined)
        };

        let mut candidates =
            [(0usize, 0usize, 0usize, 0usize); crate::display_abi::MAX_DAMAGE_RECTS + 1];
        candidates[..crate::display_abi::MAX_DAMAGE_RECTS].copy_from_slice(&self.damage_regions);
        candidates[crate::display_abi::MAX_DAMAGE_RECTS] = merged;

        let mut best = (usize::MAX, 0usize, 1usize, (0usize, 0usize, 0usize, 0usize));
        for left in 0..candidates.len() {
            for right in left + 1..candidates.len() {
                let (cost, combined) = merge_cost(candidates[left], candidates[right]);
                if cost < best.0 {
                    best = (cost, left, right, combined);
                }
            }
        }

        let (_, left, right, combined) = best;
        candidates[left] = combined;
        let last = candidates.len() - 1;
        if right != last {
            candidates[right] = candidates[last];
        }

        // The selected union can newly overlap or touch a third region.
        // Normalize it before publishing the bounded region array.
        let mut count = crate::display_abi::MAX_DAMAGE_RECTS;
        let mut merged_index = left;
        let mut changed = true;
        while changed {
            changed = false;
            let mut index = 0;
            while index < count {
                if index == merged_index {
                    index += 1;
                    continue;
                }
                let (extra_area, neighbor_union) =
                    merge_cost(candidates[merged_index], candidates[index]);
                if extra_area == 0 {
                    candidates[merged_index] = neighbor_union;
                    count -= 1;
                    candidates[index] = candidates[count];
                    if merged_index == count {
                        merged_index = index;
                    }
                    changed = true;
                } else {
                    index += 1;
                }
            }
        }

        self.damage_regions[..count].copy_from_slice(&candidates[..count]);
        self.damage_count = count;
    }

    pub fn clear(&mut self, color: u32) {
        let color = color & 0x00FF_FFFF;
        if let Some((left, top, right, bottom)) = self.clip {
            if self.render_stats_enabled && left < right && top < bottom {
                self.render_stats.fill_ops = self.render_stats.fill_ops.saturating_add(1);
                self.render_stats.fill_pixels = self
                    .render_stats
                    .fill_pixels
                    .saturating_add((right - left).saturating_mul(bottom - top) as u64);
            }
            if left == 0 && right == self.width {
                self.pixels[top * self.width..bottom * self.width].fill(color);
            } else {
                // A clipped clear uses the same contiguous row-span strategy
                // as fill_rect: calculate the first offset once and advance
                // by the canvas stride for subsequent rows.
                let mut row_start = top * self.width + left;
                let row_width = right - left;
                let row_count = bottom - top;
                for row in 0..row_count {
                    self.pixels[row_start..row_start + row_width].fill(color);
                    if row + 1 < row_count {
                        row_start += self.width;
                    }
                }
            }
            self.mark(left, top, right, bottom);
        } else {
            if self.render_stats_enabled {
                self.render_stats.fill_ops = self.render_stats.fill_ops.saturating_add(1);
                self.render_stats.fill_pixels = self
                    .render_stats
                    .fill_pixels
                    .saturating_add(self.pixels.len() as u64);
            }
            self.pixels.fill(color);
            self.mark(0, 0, self.width, self.height);
        }
    }

    /// Copies a clipped rectangle from a tightly packed, normalized XRGB8888 source buffer.
    /// Damage is recorded once for the whole copied area rather than once per pixel.
    pub(crate) fn copy_rect_from_slice(
        &mut self,
        dest_x: usize,
        dest_y: usize,
        source: &[u32],
        source_width: usize,
        source_x: usize,
        source_y: usize,
        width: usize,
        height: usize,
    ) -> bool {
        if width == 0 || height == 0 || source_width == 0 {
            return false;
        }
        let Some(source_right) = source_x.checked_add(width) else {
            return false;
        };
        let Some(source_bottom) = source_y.checked_add(height) else {
            return false;
        };
        if source_right > source_width {
            return false;
        }
        let Some(source_end) = source_bottom
            .checked_sub(1)
            .and_then(|row| row.checked_mul(source_width))
            .and_then(|offset| offset.checked_add(source_right))
        else {
            return false;
        };
        if source_end > source.len() {
            return false;
        }
        let Some(dest_right) = dest_x.checked_add(width) else {
            return false;
        };
        let Some(dest_bottom) = dest_y.checked_add(height) else {
            return false;
        };
        let (clip_left, clip_top, clip_right, clip_bottom) =
            self.clip.unwrap_or((0, 0, self.width, self.height));
        let left = dest_x.max(clip_left);
        let top = dest_y.max(clip_top);
        let right = dest_right.min(clip_right).min(self.width);
        let bottom = dest_bottom.min(clip_bottom).min(self.height);
        if left >= right || top >= bottom {
            return true;
        }

        let copied_width = right - left;
        let copied_height = bottom - top;
        if self.render_stats_enabled {
            self.render_stats.copy_ops = self.render_stats.copy_ops.saturating_add(1);
            self.render_stats.copy_pixels = self
                .render_stats
                .copy_pixels
                .saturating_add(copied_width.saturating_mul(copied_height) as u64);
        }
        let source_left = source_x + (left - dest_x);
        if left == 0
            && copied_width == self.width
            && source_left == 0
            && source_width == self.width
        {
            // A full-width rectangle is contiguous in both tightly packed
            // buffers. Copy all clipped rows in one slice operation rather
            // than rebuilding row offsets and issuing one copy per scanline.
            let source_start = (source_y + (top - dest_y)) * source_width;
            let destination_start = top * self.width;
            let copied_pixels = copied_width * copied_height;
            self.pixels[destination_start..destination_start + copied_pixels]
                .copy_from_slice(&source[source_start..source_start + copied_pixels]);
        } else {
            // The checked source extent above proves that every requested row
            // and its clipped span are inside the source slice. Compute the
            // first row offsets once, then advance by each buffer's stride;
            // avoid repeating row-coordinate subtraction and multiplication
            // in the hot copy loop.
            let mut source_start = source_y * source_width + source_left;
            let mut destination_start = top * self.width + left;
            for row in 0..copied_height {
                let source_pixels = &source[source_start..source_start + copied_width];
                let destination_pixels =
                    &mut self.pixels[destination_start..destination_start + copied_width];
                // WindowManager sanitizes client XRGB pixels at ingestion, so
                // this path can use the optimized contiguous row copy.
                destination_pixels.copy_from_slice(source_pixels);
                if row + 1 < copied_height {
                    source_start += source_width;
                    destination_start += self.width;
                }
            }
        }
        self.mark(left, top, right, bottom);
        true
    }

    pub fn put_pixel(&mut self, x: i32, y: i32, color: u32) {
        if x < 0 || y < 0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        if x >= self.width || y >= self.height {
            return;
        }
        if self.clip.is_some_and(|(left, top, right, bottom)| {
            x < left || x >= right || y < top || y >= bottom
        }) {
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
        let (left, top, right, bottom) =
            if let Some((clip_left, clip_top, clip_right, clip_bottom)) = self.clip {
                (
                    left.max(clip_left),
                    top.max(clip_top),
                    right.min(clip_right),
                    bottom.min(clip_bottom),
                )
            } else {
                (left, top, right, bottom)
            };
        if left >= right || top >= bottom {
            return;
        }
        let color = color & 0x00FF_FFFF;
        if self.render_stats_enabled {
            self.render_stats.fill_ops = self.render_stats.fill_ops.saturating_add(1);
            self.render_stats.fill_pixels = self
                .render_stats
                .fill_pixels
                .saturating_add((right - left).saturating_mul(bottom - top) as u64);
        }
        if left == 0 && right == self.width {
            self.pixels[top * self.width..bottom * self.width].fill(color);
        } else {
            // Resolve the first destination span once and advance by the
            // canvas stride instead of multiplying the row index twice for
            // every scanline in a clipped fill.
            let mut row_start = top * self.width + left;
            let row_width = right - left;
            let row_count = bottom - top;
            for row in 0..row_count {
                self.pixels[row_start..row_start + row_width].fill(color);
                if row + 1 < row_count {
                    row_start += self.width;
                }
            }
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

        // Axis-aligned lines are common decoration primitives. Route them
        // through the clipped row/span fill kernel instead of stepping every
        // pixel through Bresenham and registering damage one row at a time.
        if y0 == y1 {
            let left = x0.min(x1);
            let width = x0.max(x1) - left + 1;
            if let Ok(width) = u32::try_from(width) {
                self.fill_rect(left as i32, y0 as i32, width, 1, color);
                return;
            }
        } else if x0 == x1 {
            let top = y0.min(y1);
            let height = y0.max(y1) - top + 1;
            if let Ok(height) = u32::try_from(height) {
                self.fill_rect(x0 as i32, top as i32, 1, height, color);
                return;
            }
        }

        let (mut x, mut y) = (x0, y0);
        let dx = (x1 - x).abs();
        let sx = if x < x1 { 1 } else { -1 };
        let dy = -(y1 - y).abs();
        let sy = if y < y1 { 1 } else { -1 };
        let mut error = dx + dy;
        let (clip_left, clip_top, clip_right, clip_bottom) =
            self.clip.unwrap_or((0, 0, self.width, self.height));
        let color = color & 0x00FF_FFFF;
        let mut damage_y = None;
        let mut damage_left = 0usize;
        let mut line_pixels = 0u64;
        let mut damage_right = 0usize;

        loop {
            let pixel_x = x as usize;
            let pixel_y = y as usize;
            if pixel_x >= clip_left
                && pixel_x < clip_right
                && pixel_y >= clip_top
                && pixel_y < clip_bottom
            {
                self.pixels[pixel_y * self.width + pixel_x] = color;
                if self.render_stats_enabled {
                    line_pixels = line_pixels.saturating_add(1);
                }
                if damage_y == Some(pixel_y)
                    && (pixel_x + 1 == damage_left
                        || pixel_x == damage_right
                        || (pixel_x >= damage_left && pixel_x < damage_right))
                {
                    damage_left = damage_left.min(pixel_x);
                    damage_right = damage_right.max(pixel_x + 1);
                } else {
                    if let Some(previous_y) = damage_y {
                        self.mark(damage_left, previous_y, damage_right, previous_y + 1);
                    }
                    damage_y = Some(pixel_y);
                    damage_left = pixel_x;
                    damage_right = pixel_x + 1;
                }
            } else if let Some(previous_y) = damage_y {
                self.mark(damage_left, previous_y, damage_right, previous_y + 1);
                damage_y = None;
            }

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

        if let Some(last_y) = damage_y {
            self.mark(damage_left, last_y, damage_right, last_y + 1);
        }
        if line_pixels != 0 {
            self.render_stats.line_ops = self.render_stats.line_ops.saturating_add(1);
            self.render_stats.line_pixels = self.render_stats.line_pixels.saturating_add(line_pixels);
        }
    }

    /// Draws text from the built-in 5x7 bitmap font using contiguous row spans.
    ///
    /// Damage is registered once per glyph rather than once per lit pixel. The
    /// glyph's clipped bounding box is conservative: transparent pixels inside
    /// that box may be recomposed, but no changed pixel can escape invalidation.
    pub fn draw_text(&mut self, mut x: i32, mut y: i32, text: &str, color: u32) {
        let origin_x = x;
        let color = color & 0x00FF_FFFF;
        // The clip remains constant for the complete text operation. Resolve
        // it once rather than rebuilding the same tuple for every glyph.
        let (clip_left, clip_top, clip_right, clip_bottom) =
            self.clip.unwrap_or((0, 0, self.width, self.height));
        if clip_left >= clip_right || clip_top >= clip_bottom {
            return;
        }
        let text_started = text_perf_counter_micros(self.text_timing_enabled);
        // Accumulate the actual rasterized bounds for one text line and
        // normalize damage once per line, not once per glyph. Glyphs advance
        // six pixels in a five-pixel cell. Spaces terminate a batch so the
        // conservative bounds never span blank words or large whitespace runs.
        let mut line_damage_left = self.width;
        let mut line_damage_top = self.height;
        let mut line_damage_right = 0usize;
        let mut line_damage_bottom = 0usize;
        for character in text.chars() {
            if character == '\n' {
                if line_damage_left < line_damage_right && line_damage_top < line_damage_bottom {
                    self.mark(
                        line_damage_left,
                        line_damage_top,
                        line_damage_right,
                        line_damage_bottom,
                    );
                }
                line_damage_left = self.width;
                line_damage_top = self.height;
                line_damage_right = 0;
                line_damage_bottom = 0;
                x = origin_x;
                y = y.saturating_add(8);
                continue;
            }

            let glyph_x = i64::from(x);
            let glyph_y = i64::from(y);
            // Text advances downward at each newline. Once the current line
            // begins below the clip, no later line can become visible.
            if glyph_y >= clip_bottom as i64 {
                break;
            }
            // Entirely clipped glyphs only advance the pen. Avoid glyph
            // lookup and all seven bitmap-row scans when the 5x7 cell is
            // outside the visible canvas/clip rectangle.
            if glyph_x + 5 <= clip_left as i64
                || glyph_x >= clip_right as i64
                || glyph_y + 7 <= clip_top as i64
                || glyph_y >= clip_bottom as i64
            {
                x = x.saturating_add(6);
                // Keep scanning for a newline: the next line resets x to
                // origin_x and may become visible even when this line has
                // already advanced beyond the right edge.
                continue;
            }

            // The space glyph is the only all-zero entry in the built-in
            // table. Handle it before lookup instead of scanning seven rows.
            if character == ' ' {
                if line_damage_left < line_damage_right && line_damage_top < line_damage_bottom {
                    self.mark(
                        line_damage_left,
                        line_damage_top,
                        line_damage_right,
                        line_damage_bottom,
                    );
                }
                line_damage_left = self.width;
                line_damage_top = self.height;
                line_damage_right = 0;
                line_damage_bottom = 0;
                x = x.saturating_add(6);
                // Keep scanning for a newline: the next line resets x to
                // origin_x and may become visible even when this line has
                // already advanced beyond the right edge.
                continue;
            }
            let rows = glyph(character);
            // Resolve the glyph's horizontal visibility once. Every set-bit
            // run is contained by this interval, so the inner raster loop
            // does not repeat canvas and clip-bound conversions.
            let glyph_left = glyph_x.max(clip_left as i64);
            let glyph_right = (glyph_x + 5).min(clip_right as i64);
            let mut glyph_pixels = 0u64;

            if glyph_left < glyph_right {
                for (row, bits) in rows.iter().copied().enumerate() {
                    let pixel_y = glyph_y + row as i64;
                    if pixel_y < clip_top as i64 || pixel_y >= clip_bottom as i64 {
                        continue;
                    }
                    let pixel_y = pixel_y as usize;
                    let row_start = pixel_y * self.width;

                    let mut column = 0usize;
                    while column < 5 {
                        if bits & (1 << (4 - column)) == 0 {
                            column += 1;
                            continue;
                        }

                        let run_start = column;
                        while column < 5 && bits & (1 << (4 - column)) != 0 {
                            column += 1;
                        }

                        let left = (glyph_x + run_start as i64).max(glyph_left) as usize;
                        let right = (glyph_x + column as i64).min(glyph_right) as usize;
                        if left >= right {
                            continue;
                        }

                        let start = row_start + left;
                        self.pixels[start..start + (right - left)].fill(color);
                        if self.text_render_stats_enabled {
                            glyph_pixels = glyph_pixels.saturating_add((right - left) as u64);
                        }
                        line_damage_left = line_damage_left.min(left);
                        line_damage_top = line_damage_top.min(pixel_y);
                        line_damage_right = line_damage_right.max(right);
                        line_damage_bottom = line_damage_bottom.max(pixel_y + 1);
                    }
                }
            }

            if glyph_pixels != 0 && self.text_render_stats_enabled {
                self.render_stats.text_glyphs = self.render_stats.text_glyphs.saturating_add(1);
                self.render_stats.text_pixels = self.render_stats.text_pixels.saturating_add(glyph_pixels);
            }

            x = x.saturating_add(6);
        }
        if line_damage_left < line_damage_right && line_damage_top < line_damage_bottom {
            self.mark(line_damage_left, line_damage_top, line_damage_right, line_damage_bottom);
        }
        if let Some(started) = text_started {
            self.render_stats.text_render_calls =
                self.render_stats.text_render_calls.saturating_add(1);
            self.render_stats.text_render_us = self
                .render_stats
                .text_render_us
                .saturating_add(crate::performance_counter_micros().saturating_sub(started));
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

    /// Returns the bytes represented by the next present's damage rectangles.
    /// Overlapping rectangles are counted independently because each is copied.
    pub fn pending_damage_bytes(&self) -> u64 {
        self.canvas.damage_regions[..self.canvas.damage_count]
            .iter()
            .map(|&(left, top, right, bottom)| {
                right
                    .saturating_sub(left)
                    .saturating_mul(bottom.saturating_sub(top))
                    .saturating_mul(core::mem::size_of::<u32>()) as u64
            })
            .fold(0u64, u64::saturating_add)
    }

    pub fn present(&mut self) -> Result<(), i64> {
        let Some(handle) = self.handle else {
            return Err(-9);
        };
        if self.canvas.damage_count == 0 {
            return Ok(());
        }
        let mut damages = [crate::display_abi::SurfaceDamageRect::default();
            crate::display_abi::MAX_DAMAGE_RECTS];
        for (index, &(left, top, right, bottom)) in self.canvas.damage_regions
            [..self.canvas.damage_count]
            .iter()
            .enumerate()
        {
            let (Ok(x), Ok(y), Ok(width), Ok(height)) = (
                u32::try_from(left),
                u32::try_from(top),
                u32::try_from(right - left),
                u32::try_from(bottom - top),
            ) else {
                return Err(-22);
            };
            damages[index] = crate::display_abi::SurfaceDamageRect {
                x,
                y,
                width,
                height,
            };
        }
        let result = crate::display_surface_present(
            handle,
            &self.canvas.pixels,
            &damages[..self.canvas.damage_count],
        );
        if result < 0 {
            Err(result)
        } else {
            self.canvas.clear_damage();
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
fn glyph(character: char) -> [u8; 7] {
    match character {
        'a' => [0, 0, 14, 1, 15, 17, 15],
        'b' => [16, 16, 30, 17, 17, 17, 30],
        'c' => [0, 0, 14, 16, 16, 17, 14],
        'd' => [1, 1, 15, 17, 17, 17, 15],
        'e' => [0, 0, 14, 17, 31, 16, 14],
        'f' => [6, 9, 8, 28, 8, 8, 8],
        'g' => [0, 0, 15, 17, 15, 1, 14],
        'h' => [16, 16, 30, 17, 17, 17, 17],
        'i' => [4, 0, 12, 4, 4, 4, 14],
        'j' => [2, 0, 6, 2, 2, 18, 12],
        'k' => [16, 16, 18, 20, 24, 20, 18],
        'l' => [12, 4, 4, 4, 4, 4, 14],
        'm' => [0, 0, 26, 21, 21, 21, 21],
        'n' => [0, 0, 30, 17, 17, 17, 17],
        'o' => [0, 0, 14, 17, 17, 17, 14],
        'p' => [0, 0, 30, 17, 30, 16, 16],
        'q' => [0, 0, 15, 17, 15, 1, 1],
        'r' => [0, 0, 22, 25, 16, 16, 16],
        's' => [0, 0, 15, 16, 14, 1, 30],
        't' => [8, 8, 28, 8, 8, 9, 6],
        'u' => [0, 0, 17, 17, 17, 19, 13],
        'v' => [0, 0, 17, 17, 17, 10, 4],
        'w' => [0, 0, 17, 17, 21, 21, 10],
        'x' => [0, 0, 17, 10, 4, 10, 17],
        'y' => [0, 0, 17, 17, 15, 1, 14],
        'z' => [0, 0, 31, 2, 4, 8, 31],
        'А' => [14, 17, 17, 31, 17, 17, 17],
        'а' => [0, 0, 14, 1, 15, 17, 15],
        'Б' => [31, 16, 16, 30, 17, 17, 30],
        'б' => [0, 14, 16, 30, 17, 17, 14],
        'В' => [30, 17, 17, 30, 17, 17, 30],
        'в' => [0, 0, 30, 17, 30, 17, 30],
        'Г' => [31, 16, 16, 16, 16, 16, 16],
        'г' => [0, 0, 31, 16, 16, 16, 16],
        'Д' => [7, 9, 17, 17, 17, 31, 17],
        'д' => [0, 0, 14, 10, 10, 31, 17],
        'Е' => [31, 16, 16, 30, 16, 16, 31],
        'е' => [0, 0, 14, 16, 30, 16, 14],
        'Ё' => [10, 0, 31, 16, 30, 16, 31],
        'ё' => [10, 0, 14, 16, 30, 16, 14],
        'Ж' => [21, 21, 14, 4, 14, 21, 21],
        'ж' => [0, 0, 21, 14, 4, 14, 21],
        'З' => [30, 1, 1, 14, 1, 1, 30],
        'з' => [0, 0, 30, 1, 14, 1, 30],
        'И' => [17, 25, 21, 19, 17, 17, 17],
        'и' => [0, 0, 17, 25, 21, 19, 17],
        'Й' => [10, 0, 17, 25, 21, 19, 17],
        'й' => [10, 0, 0, 17, 25, 21, 19],
        'К' => [17, 18, 20, 24, 20, 18, 17],
        'к' => [0, 0, 17, 18, 28, 18, 17],
        'Л' => [7, 9, 17, 17, 17, 17, 17],
        'л' => [0, 0, 7, 9, 17, 17, 17],
        'М' => [17, 27, 21, 21, 17, 17, 17],
        'м' => [0, 0, 17, 27, 21, 17, 17],
        'Н' => [17, 17, 17, 31, 17, 17, 17],
        'н' => [0, 0, 17, 17, 31, 17, 17],
        'О' => [14, 17, 17, 17, 17, 17, 14],
        'о' => [0, 0, 14, 17, 17, 17, 14],
        'П' => [31, 17, 17, 17, 17, 17, 17],
        'п' => [0, 0, 31, 17, 17, 17, 17],
        'Р' => [30, 17, 17, 30, 16, 16, 16],
        'р' => [30, 17, 30, 16, 16, 16, 16],
        'С' => [14, 17, 16, 16, 16, 17, 14],
        'с' => [0, 0, 14, 16, 16, 16, 14],
        'Т' => [31, 4, 4, 4, 4, 4, 4],
        'т' => [0, 0, 31, 4, 4, 4, 4],
        'У' => [17, 17, 10, 4, 4, 8, 16],
        'у' => [17, 17, 15, 1, 2, 4, 8],
        'Ф' => [4, 14, 21, 21, 14, 4, 4],
        'ф' => [0, 4, 14, 21, 14, 4, 4],
        'Х' => [17, 17, 10, 4, 10, 17, 17],
        'х' => [0, 0, 17, 10, 4, 10, 17],
        'Ц' => [17, 17, 17, 17, 17, 31, 1],
        'ц' => [0, 0, 17, 17, 17, 31, 1],
        'Ч' => [17, 17, 17, 15, 1, 1, 1],
        'ч' => [0, 0, 17, 17, 15, 1, 1],
        'Ш' => [21, 21, 21, 21, 21, 21, 31],
        'ш' => [0, 0, 21, 21, 21, 21, 31],
        'Щ' => [21, 21, 21, 21, 21, 31, 1],
        'щ' => [0, 0, 21, 21, 21, 31, 1],
        'Ъ' => [24, 8, 14, 9, 9, 9, 14],
        'ъ' => [0, 0, 24, 8, 14, 9, 14],
        'Ы' => [17, 17, 29, 19, 21, 21, 29],
        'ы' => [0, 0, 17, 17, 29, 19, 29],
        'Ь' => [16, 16, 30, 17, 17, 17, 30],
        'ь' => [0, 0, 16, 16, 30, 17, 30],
        'Э' => [14, 17, 1, 7, 1, 17, 14],
        'э' => [0, 0, 14, 1, 7, 1, 14],
        'Ю' => [19, 21, 21, 29, 21, 21, 19],
        'ю' => [0, 0, 19, 21, 29, 21, 19],
        'Я' => [15, 17, 17, 15, 5, 9, 17],
        'я' => [0, 0, 15, 17, 15, 5, 9],
        'A' => [14, 17, 17, 31, 17, 17, 17],
        'B' => [30, 17, 17, 30, 17, 17, 30],
        'C' => [14, 17, 16, 16, 16, 17, 14],
        'D' => [30, 17, 17, 17, 17, 17, 30],
        'E' => [31, 16, 16, 30, 16, 16, 31],
        'F' => [31, 16, 16, 30, 16, 16, 16],
        'G' => [14, 17, 16, 23, 17, 17, 15],
        'H' => [17, 17, 17, 31, 17, 17, 17],
        'I' => [31, 4, 4, 4, 4, 4, 31],
        'J' => [7, 2, 2, 2, 18, 18, 12],
        'K' => [17, 18, 20, 24, 20, 18, 17],
        'L' => [16, 16, 16, 16, 16, 16, 31],
        'M' => [17, 27, 21, 21, 17, 17, 17],
        'N' => [17, 25, 21, 19, 17, 17, 17],
        'O' => [14, 17, 17, 17, 17, 17, 14],
        'P' => [30, 17, 17, 30, 16, 16, 16],
        'Q' => [14, 17, 17, 17, 21, 18, 13],
        'R' => [30, 17, 17, 30, 20, 18, 17],
        'S' => [15, 16, 16, 14, 1, 1, 30],
        'T' => [31, 4, 4, 4, 4, 4, 4],
        'U' => [17, 17, 17, 17, 17, 17, 14],
        'V' => [17, 17, 17, 17, 17, 10, 4],
        'W' => [17, 17, 17, 21, 21, 21, 10],
        'X' => [17, 17, 10, 4, 10, 17, 17],
        'Y' => [17, 17, 10, 4, 4, 4, 4],
        'Z' => [31, 1, 2, 4, 8, 16, 31],
        '0' => [14, 17, 19, 21, 25, 17, 14],
        '1' => [4, 12, 4, 4, 4, 4, 14],
        '2' => [14, 17, 1, 2, 4, 8, 31],
        '3' => [30, 1, 1, 14, 1, 1, 30],
        '4' => [2, 6, 10, 18, 31, 2, 2],
        '5' => [31, 16, 16, 30, 1, 1, 30],
        '6' => [14, 16, 16, 30, 17, 17, 14],
        '7' => [31, 1, 2, 4, 8, 8, 8],
        '8' => [14, 17, 17, 14, 17, 17, 14],
        '9' => [14, 17, 17, 15, 1, 1, 14],
        '.' => [0, 0, 0, 0, 0, 12, 12],
        ',' => [0, 0, 0, 0, 0, 12, 8],
        ':' => [0, 12, 12, 0, 12, 12, 0],
        ';' => [0, 12, 12, 0, 12, 8, 16],
        '!' => [4, 4, 4, 4, 4, 0, 4],
        '?' => [14, 17, 1, 2, 4, 0, 4],
        '-' => [0, 0, 0, 31, 0, 0, 0],
        '_' => [0, 0, 0, 0, 0, 0, 31],
        '=' => [0, 31, 0, 31, 0, 0, 0],
        '+' => [0, 4, 4, 31, 4, 4, 0],
        '*' => [0, 21, 14, 31, 14, 21, 0],
        '/' => [1, 2, 2, 4, 8, 8, 16],
        '\\' => [16, 8, 8, 4, 2, 2, 1],
        '|' => [4, 4, 4, 4, 4, 4, 4],
        '<' => [2, 4, 8, 16, 8, 4, 2],
        '>' => [8, 4, 2, 1, 2, 4, 8],
        '(' => [2, 4, 8, 8, 8, 4, 2],
        ')' => [8, 4, 2, 2, 2, 4, 8],
        '[' => [14, 8, 8, 8, 8, 8, 14],
        ']' => [14, 2, 2, 2, 2, 2, 14],
        '{' => [3, 4, 4, 24, 4, 4, 3],
        '}' => [24, 4, 4, 3, 4, 4, 24],
        '\'' => [4, 4, 8, 0, 0, 0, 0],
        '"' => [10, 10, 10, 0, 0, 0, 0],
        '#' => [10, 31, 10, 10, 31, 10, 0],
        '$' => [4, 15, 20, 14, 5, 30, 4],
        '%' => [24, 25, 2, 4, 8, 19, 3],
        '&' => [12, 18, 20, 8, 21, 18, 13],
        '@' => [14, 17, 23, 21, 23, 16, 14],
        '^' => [4, 10, 17, 0, 0, 0, 0],
        '~' => [0, 0, 9, 22, 0, 0, 0],
        '`' => [8, 4, 0, 0, 0, 0, 0],
        ' ' => [0; 7],
        _ => [31, 17, 17, 17, 17, 17, 31],
    }
}


/// Rasterizes the desktop's opaque pointer cursor using a small set of clipped
/// row-span fills. Adjacent cursor rows share identical spans, avoiding the
/// per-scanline fill dispatch used by the original cursor loop.
pub fn draw_pointer_cursor(canvas: &mut Canvas, x: i32, y: i32) {
    canvas.fill_rect(x, y, 2, 3, 0x00FF_FFFF);
    canvas.fill_rect(x.saturating_add(1), y.saturating_add(3), 2, 3, 0x00FF_FFFF);
    canvas.fill_rect(x.saturating_add(2), y.saturating_add(6), 2, 3, 0x00FF_FFFF);
    canvas.fill_rect(x.saturating_add(3), y.saturating_add(9), 2, 3, 0x00FF_FFFF);
    canvas.fill_rect(x.saturating_add(4), y.saturating_add(8), 5, 2, 0x00FF_FFFF);
    canvas.fill_rect(x.saturating_add(6), y.saturating_add(10), 4, 2, 0x00FF_FFFF);
    canvas.fill_rect(x.saturating_add(4), y.saturating_add(12), 2, 1, 0x00FF_FFFF);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_damage_sequences_never_drop_invalidated_pixels() {
        const WIDTH: usize = 32;
        const HEIGHT: usize = 24;
        const SEQUENCES: usize = 64;
        const MARKS_PER_SEQUENCE: usize = 48;
        const REGION_LIMIT: usize = crate::display_abi::MAX_DAMAGE_RECTS;

        for sequence in 0..SEQUENCES {
            let mut canvas = Canvas::new(WIDTH, HEIGHT, WIDTH * HEIGHT * 4).unwrap();
            let mut dirty = alloc::vec::Vec::new();
            dirty.resize(WIDTH * HEIGHT, false);
            let mut state = 0x9E37_79B9u32 ^ sequence as u32;

            for mark_index in 0..MARKS_PER_SEQUENCE {
                // Deterministic pseudo-random rectangles exercise varied
                // overlap, adjacency, fragmentation, and capacity overflow.
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let left = state as usize % WIDTH;
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let top = state as usize % HEIGHT;
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let right = (left + 1 + state as usize % 9).min(WIDTH);
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let bottom = (top + 1 + state as usize % 7).min(HEIGHT);

                canvas.mark(left, top, right, bottom);
                for y in top..bottom {
                    for x in left..right {
                        dirty[y * WIDTH + x] = true;
                    }
                }

                assert!(
                    canvas.damage_count <= REGION_LIMIT,
                    "sequence {sequence}, mark {mark_index}: damage region budget exceeded",
                );
                for y in 0..HEIGHT {
                    for x in 0..WIDTH {
                        if !dirty[y * WIDTH + x] {
                            continue;
                        }
                        let covered = canvas.damage_regions[..canvas.damage_count]
                            .iter()
                            .any(|&(region_left, region_top, region_right, region_bottom)| {
                                region_left <= x
                                    && x < region_right
                                    && region_top <= y
                                    && y < region_bottom
                            });
                        assert!(
                            covered,
                            "sequence {sequence}, mark {mark_index}: lost dirty pixel ({x},{y})",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn clip_limits_clear_rect_text_and_damage_without_touching_other_pixels() {
        let mut canvas = Canvas::new(12, 8, 12 * 8 * 4).unwrap();
        canvas.clear(0x0000_0011);
        canvas.damage = None;
        canvas.set_clip_rect(4, 2, 3, 3);
        canvas.fill_rect(0, 0, 12, 8, 0x0000_0033);
        canvas.clear(0x0000_0022);
        canvas.put_pixel(3, 2, 0x0000_0044);
        canvas.draw_text(4, 2, "A", 0x0000_FFFF);
        canvas.reset_clip();

        for y in 0..8 {
            for x in 0..12 {
                let pixel = canvas.pixel(x, y).unwrap();
                if (4..7).contains(&x) && (2..5).contains(&y) {
                    assert!(pixel == 0x0000_0022 || pixel == 0x0000_FFFF);
                } else {
                    assert_eq!(pixel, 0x0000_0011);
                }
            }
        }
        assert_eq!(canvas.damage, Some((4, 2, 7, 5)));
    }

    #[test]
    fn copy_rect_from_slice_clips_and_marks_damage_once() {
        let mut canvas = Canvas::new(6, 5, 6 * 5 * 4).unwrap();
        let source: alloc::vec::Vec<u32> = (0..20).collect();
        canvas.set_clip_rect(2, 1, 3, 3);
        assert!(canvas.copy_rect_from_slice(1, 0, &source, 5, 0, 0, 5, 4));
        canvas.reset_clip();

        assert_eq!(canvas.damage, Some((2, 1, 5, 4)));
        assert_eq!(canvas.pixel(2, 1), Some(6));
        assert_eq!(canvas.pixel(4, 3), Some(18));
        assert_eq!(canvas.pixel(1, 1), Some(0));
        assert!(!canvas.copy_rect_from_slice(0, 0, &source, 4, 0, 0, 5, 1));
        assert!(!canvas.copy_rect_from_slice(0, 0, &source, 5, usize::MAX, 0, 1, 1));
    }

    #[test]
    fn copy_rect_rejects_overflowing_and_truncated_ranges_without_mutation() {
        let mut canvas = Canvas::new(4, 3, 4 * 3 * 4).unwrap();
        let source = [0x0011_2233u32; 8];

        assert!(!canvas.copy_rect_from_slice(
            0,
            0,
            &source,
            4,
            usize::MAX,
            0,
            2,
            1,
        ));
        assert!(!canvas.copy_rect_from_slice(
            usize::MAX,
            0,
            &source,
            4,
            0,
            0,
            2,
            1,
        ));
        assert!(!canvas.copy_rect_from_slice(
            0,
            0,
            &source,
            4,
            0,
            usize::MAX,
            1,
            2,
        ));
        assert!(!canvas.copy_rect_from_slice(
            0,
            0,
            &source,
            4,
            0,
            0,
            4,
            3,
        ));
        assert!(!canvas.copy_rect_from_slice(
            0,
            usize::MAX,
            &source,
            4,
            0,
            0,
            1,
            2,
        ));
        assert!(!canvas.copy_rect_from_slice(
            0,
            0,
            &source,
            4,
            0,
            usize::MAX / 4 + 1,
            1,
            1,
        ));

        assert!(canvas.pixels.iter().all(|pixel| *pixel == 0));
        assert_eq!(canvas.damage, None);
    }

    #[test]
    fn copy_rect_clipping_matches_scalar_reference_across_origins_and_sizes() {
        let source: alloc::vec::Vec<u32> = (0..48).map(|value| 0x0001_0000 + value).collect();
        let destination_origins = [0usize, 2, 5];
        let source_origins = [0usize, 2];
        let extents = [1usize, 3];
        let clips = [None, Some((1usize, 1usize, 6usize, 5usize))];

        for &dest_y in &destination_origins {
            for &dest_x in &destination_origins {
                for &source_y in &source_origins {
                    for &source_x in &source_origins {
                        for &height in &extents {
                            for &width in &extents {
                                for &clip in &clips {
                                    let mut canvas = Canvas::new(7, 6, 7 * 6 * 4).unwrap();
                                    if let Some((left, top, right, bottom)) = clip {
                                        canvas.set_clip_rect(
                                            left,
                                            top,
                                            right - left,
                                            bottom - top,
                                        );
                                    }

                                    assert!(canvas.copy_rect_from_slice(
                                        dest_x,
                                        dest_y,
                                        &source,
                                        8,
                                        source_x,
                                        source_y,
                                        width,
                                        height,
                                    ));

                                    let (clip_left, clip_top, clip_right, clip_bottom) =
                                        clip.unwrap_or((0, 0, 7, 6));
                                    let expected_left =
                                        (dest_x as i64).max(clip_left as i64).max(0).min(7);
                                    let expected_top =
                                        (dest_y as i64).max(clip_top as i64).max(0).min(6);
                                    let expected_right = (dest_x as i64 + width as i64)
                                        .min(clip_right as i64)
                                        .min(7);
                                    let expected_bottom = (dest_y as i64 + height as i64)
                                        .min(clip_bottom as i64)
                                        .min(6);
                                    let expected_damage = (expected_left < expected_right
                                        && expected_top < expected_bottom)
                                        .then_some((
                                            expected_left as usize,
                                            expected_top as usize,
                                            expected_right as usize,
                                            expected_bottom as usize,
                                        ));

                                    for y in 0..6usize {
                                        for x in 0..7usize {
                                            let in_clip = clip.is_none_or(
                                                |(left, top, right, bottom)| {
                                                    (left..right).contains(&x)
                                                        && (top..bottom).contains(&y)
                                                },
                                            );
                                            let source_x_at_pixel =
                                                x as i64 - dest_x as i64 + source_x as i64;
                                            let source_y_at_pixel =
                                                y as i64 - dest_y as i64 + source_y as i64;
                                            let inside_copy = in_clip
                                                && (dest_x..dest_x + width).contains(&x)
                                                && (dest_y..dest_y + height).contains(&y);
                                            let expected = if inside_copy {
                                                source[source_y_at_pixel as usize * 8
                                                    + source_x_at_pixel as usize]
                                            } else {
                                                0
                                            };
                                            assert_eq!(
                                                canvas.pixel(x, y),
                                                Some(expected),
                                                "dest=({dest_x},{dest_y}) source=({source_x},{source_y}) size=({width},{height}) clip={clip:?} pixel=({x},{y})",
                                            );
                                        }
                                    }
                                    assert_eq!(
                                        canvas.damage, expected_damage,
                                        "damage mismatch for dest=({dest_x},{dest_y}) size=({width},{height}) clip={clip:?}",
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn copy_rect_full_width_uses_contiguous_rows_after_vertical_clipping() {
        let mut canvas = Canvas::new(4, 5, 4 * 5 * 4).unwrap();
        let source: alloc::vec::Vec<u32> = (0..24).collect();
        canvas.reset_render_stats();
        canvas.set_clip_rect(0, 2, 4, 2);
        assert!(canvas.copy_rect_from_slice(0, 1, &source, 4, 0, 0, 4, 4));
        canvas.reset_clip();

        assert_eq!(&canvas.pixels[8..16], &source[4..12]);
        assert_eq!(canvas.pixel(0, 1), Some(0));
        assert_eq!(canvas.pixel(0, 4), Some(0));
        let stats = canvas.take_render_stats();
        assert_eq!(stats.copy_ops, 1);
        assert_eq!(stats.copy_pixels, 8);
    }

    #[test]
    fn fill_rect_clips_negative_origin_and_large_extent() {
        let mut canvas = Canvas::new(4, 3, 48).unwrap();
        canvas.fill_rect(-2, -1, u32::MAX, u32::MAX, 0x12AB_CDEF);
        assert!(canvas.pixels.iter().all(|pixel| *pixel == 0x00AB_CDEF));
        assert_eq!(canvas.damage, Some((0, 0, 4, 3)));
    }

    #[test]
    fn full_width_clipped_fills_cover_only_selected_rows() {
        let mut canvas = Canvas::new(5, 6, 5 * 6 * 4).unwrap();
        canvas.reset_render_stats();
        canvas.set_clip_rect(0, 2, 5, 3);
        canvas.fill_rect(0, 0, 5, 6, 0x0011_2233);
        canvas.clear(0x0044_5566);
        canvas.reset_clip();

        for y in 0..6 {
            for x in 0..5 {
                let expected = if (2..5).contains(&y) {
                    0x0044_5566
                } else {
                    0
                };
                assert_eq!(canvas.pixel(x, y), Some(expected));
            }
        }
        let stats = canvas.take_render_stats();
        assert_eq!(stats.fill_ops, 2);
        assert_eq!(stats.fill_pixels, 30);
    }

    #[test]
    fn partial_width_clear_matches_scalar_reference_for_clipped_rows() {
        let clips = [
            (0usize, 0usize, 7usize, 6usize),
            (1, 1, 6, 5),
            (3, 0, 7, 4),
            (0, 2, 4, 6),
        ];

        for (case, &(left, top, right, bottom)) in clips.iter().enumerate() {
            let mut canvas = Canvas::new(7, 6, 7 * 6 * 4).unwrap();
            canvas.fill_rect(0, 0, 7, 6, 0x0011_2233);
            canvas.clear_damage();
            canvas.set_clip_rect(
                left as i32,
                top as i32,
                (right - left) as u32,
                (bottom - top) as u32,
            );
            canvas.clear(0x0044_5566);
            canvas.reset_clip();

            for y in 0..6usize {
                for x in 0..7usize {
                    let expected = if (left..right).contains(&x) && (top..bottom).contains(&y) {
                        0x0044_5566
                    } else {
                        0x0011_2233
                    };
                    assert_eq!(
                        canvas.pixel(x, y),
                        Some(expected),
                        "clear case {case}, pixel=({x},{y})",
                    );
                }
            }
            assert_eq!(canvas.damage, Some((left, top, right, bottom)));
            assert_eq!(canvas.damage_count, 1);
            assert_eq!(canvas.damage_regions[0], (left, top, right, bottom));
        }
    }

    #[test]
    fn clipped_partial_width_fills_match_scalar_reference_across_origins() {
        let origins = [-2i32, 0, 3];
        let extents = [(1u32, 1u32), (4, 3), (u32::MAX, 2)];
        let clips = [None, Some((1usize, 1usize, 6usize, 5usize))];

        for &y in &origins {
            for &x in &origins {
                for &(width, height) in &extents {
                    for &clip in &clips {
                        let mut canvas = Canvas::new(7, 6, 7 * 6 * 4).unwrap();
                        if let Some((left, top, right, bottom)) = clip {
                            canvas.set_clip_rect(
                                left as i32,
                                top as i32,
                                (right - left) as u32,
                                (bottom - top) as u32,
                            );
                        }
                        canvas.fill_rect(x, y, width, height, 0x0012_3456);

                        let clip_bounds = clip.unwrap_or((0, 0, 7, 6));
                        let left = (i64::from(x)).max(clip_bounds.0 as i64).max(0);
                        let top = (i64::from(y)).max(clip_bounds.1 as i64).max(0);
                        let right = (i64::from(x) + i64::from(width))
                            .min(clip_bounds.2 as i64)
                            .min(7);
                        let bottom = (i64::from(y) + i64::from(height))
                            .min(clip_bounds.3 as i64)
                            .min(6);
                        let expected_damage = (left < right && top < bottom)
                            .then_some((left as usize, top as usize, right as usize, bottom as usize));

                        for pixel_y in 0..6usize {
                            for pixel_x in 0..7usize {
                                let expected = if (left..right).contains(&(pixel_x as i64))
                                    && (top..bottom).contains(&(pixel_y as i64))
                                {
                                    0x0012_3456
                                } else {
                                    0
                                };
                                assert_eq!(
                                    canvas.pixel(pixel_x, pixel_y),
                                    Some(expected),
                                    "origin=({x},{y}) extent=({width},{height}) clip={clip:?} pixel=({pixel_x},{pixel_y})",
                                );
                            }
                        }
                        assert_eq!(
                            canvas.damage, expected_damage,
                            "damage mismatch for origin=({x},{y}) extent=({width},{height}) clip={clip:?}",
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn axis_aligned_lines_use_clipped_span_fills() {
        let mut canvas = Canvas::new(12, 10, 12 * 10 * 4).unwrap();
        canvas.reset_render_stats();
        canvas.set_clip_rect(2, 2, 7, 6);
        canvas.line(0, 4, 10, 4, 0x0012_3456);
        canvas.line(5, 0, 5, 9, 0x0065_4321);
        canvas.reset_clip();

        assert_eq!(canvas.pixel(2, 4), Some(0x0012_3456));
        assert_eq!(canvas.pixel(8, 4), Some(0x0012_3456));
        assert_eq!(canvas.pixel(5, 2), Some(0x0065_4321));
        assert_eq!(canvas.pixel(5, 7), Some(0x0065_4321));
        assert_eq!(canvas.pixel(1, 4), Some(0));
        assert_eq!(canvas.pixel(5, 1), Some(0));
        let stats = canvas.take_render_stats();
        assert_eq!(stats.fill_ops, 2);
        assert_eq!(stats.fill_pixels, 13);
    }

    #[test]
    fn line_applies_clip_and_tracks_only_visible_row_spans() {
        let mut canvas = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        canvas.set_clip_rect(3, 2, 3, 4);
        canvas.line(0, 0, 7, 7, 0x12AB_CDEF);
        canvas.reset_clip();

        assert_eq!(canvas.damage, Some((3, 3, 6, 6)));
        assert_eq!(canvas.damage_count, 3);
        for coordinate in 0..8 {
            let expected = if (3..6).contains(&coordinate) {
                0x00AB_CDEF
            } else {
                0
            };
            assert_eq!(canvas.pixel(coordinate, coordinate), Some(expected));
        }
        for y in 0..8 {
            for x in 0..8 {
                if x != y || !(3..6).contains(&x) {
                    assert_eq!(canvas.pixel(x, y), Some(0));
                }
            }
        }
    }

    #[test]
    fn line_damage_covers_every_clipped_pixel_across_all_octants() {
        let endpoints = [
            (1, 1, 14, 5),
            (1, 1, 5, 14),
            (14, 1, 1, 5),
            (14, 1, 10, 14),
            (1, 14, 14, 10),
            (1, 14, 5, 1),
            (14, 14, 1, 10),
            (14, 14, 10, 1),
            (2, 8, 13, 8),
            (8, 2, 8, 13),
            (13, 8, 2, 8),
            (8, 13, 8, 2),
        ];

        for (case, (x0, y0, x1, y1)) in endpoints.into_iter().enumerate() {
            let mut canvas = Canvas::new(16, 16, 16 * 16 * 4).unwrap();
            let clip_left = case % 4;
            let clip_top = (case / 2) % 4;
            let clip_width = 8;
            let clip_height = 9;
            canvas.set_clip_rect(clip_left, clip_top, clip_width, clip_height);
            canvas.line(x0, y0, x1, y1, 0x0012_3456);
            canvas.reset_clip();

            for y in 0..16 {
                for x in 0..16 {
                    if canvas.pixel(x, y) != Some(0) {
                        assert!(
                            canvas.damage_regions[..canvas.damage_count]
                                .iter()
                                .any(|&(left, top, right, bottom)| {
                                    left <= x && x < right && top <= y && y < bottom
                                }),
                            "case {case}: changed pixel ({x}, {y}) is outside registered damage"
                        );
                        assert!(
                            x >= clip_left
                                && x < clip_left + clip_width
                                && y >= clip_top
                                && y < clip_top + clip_height,
                            "case {case}: line wrote outside its active clip at ({x}, {y})"
                        );
                    }
                }
            }
        }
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
    fn contained_draws_do_not_repeat_damage_region_normalization() {
        let mut canvas = Canvas::new(32, 24, 32 * 24 * 4).unwrap();
        canvas.fill_rect(0, 0, 32, 24, 0x11);
        let before = canvas.damage_regions[..canvas.damage_count].to_vec();
        let bounds = canvas.damage;

        for row in 0..8 {
            canvas.draw_text(2, row * 8, "Repeated text", 0x22);
        }

        assert_eq!(canvas.damage_regions[..canvas.damage_count], before);
        assert_eq!(canvas.damage, bounds);
        assert_eq!(canvas.damage_count, 1);
    }

    #[test]
    fn text_span_rasterization_matches_pixel_reference_and_preserves_clipped_damage() {
        let mut optimized = Canvas::new(32, 18, 32 * 18 * 4).unwrap();
        let mut reference = Canvas::new(32, 18, 32 * 18 * 4).unwrap();
        optimized.set_clip_rect(2, 1, 25, 15);
        reference.set_clip_rect(2, 1, 25, 15);

        optimized.draw_text(-1, 0, "Aй\nb?", 0x12AB_CDEF);
        let mut x = -1i32;
        let mut y = 0i32;
        for character in "Aй\nb?".chars() {
            if character == '\n' {
                x = -1;
                y = y.saturating_add(8);
                continue;
            }
            for (row, bits) in glyph(character).iter().copied().enumerate() {
                for column in 0..5 {
                    if bits & (1 << (4 - column)) != 0 {
                        reference.put_pixel(
                            x.saturating_add(column as i32),
                            y.saturating_add(row as i32),
                            0x12AB_CDEF,
                        );
                    }
                }
            }
            x = x.saturating_add(6);
        }
        optimized.reset_clip();
        reference.reset_clip();

        assert_eq!(optimized.pixels, reference.pixels);
        let actual = optimized.damage.unwrap();
        let reference = reference.damage.unwrap();
        assert!(actual.0 <= reference.0);
        assert!(actual.1 <= reference.1);
        assert!(actual.2 >= reference.2);
        assert!(actual.3 >= reference.3);
    }

    #[test]
    fn text_batches_damage_per_line_without_losing_pixels_or_coverage() {
        let mut canvas = Canvas::new(80, 20, 80 * 20 * 4).unwrap();
        canvas.draw_text(1, 1, "ABCDEFGHIJ\nKLMNOPQRST", 0x00AB_CDEF);

        // Each line is registered as one damage region rather than one region
        // per glyph. The one-pixel inter-glyph spacing is intentionally
        // included in the conservative line bounds.
        assert_eq!(canvas.damage_count, 2);
        assert_eq!(canvas.damage_regions[0], (1, 1, 60, 8));
        assert_eq!(canvas.damage_regions[1], (1, 9, 60, 16));
        for y in 0..20 {
            for x in 0..80 {
                if canvas.pixel(x, y).unwrap() != 0 {
                    assert!(canvas.damage_regions[..canvas.damage_count]
                        .iter()
                        .any(|&(left, top, right, bottom)| {
                            left <= x && x < right && top <= y && y < bottom
                        }));
                }
            }
        }
    }

    #[test]
    fn text_damage_batches_stop_at_whitespace() {
        let mut canvas = Canvas::new(40, 10, 40 * 10 * 4).unwrap();
        canvas.draw_text(1, 1, "AB CD", 0x0012_3456);

        // Adjacent glyphs share one conservative line span, but the blank
        // space splits the line so damage never covers an entire word gap.
        assert_eq!(canvas.damage_count, 2);
        assert_eq!(canvas.damage_regions[0], (1, 1, 12, 8));
        assert_eq!(canvas.damage_regions[1], (19, 1, 30, 8));
        for y in 0..10 {
            for x in 0..40 {
                if canvas.pixel(x, y).unwrap() != 0 {
                    assert!(canvas.damage_regions[..canvas.damage_count]
                        .iter()
                        .any(|&(left, top, right, bottom)| {
                            left <= x && x < right && top <= y && y < bottom
                        }));
                }
            }
        }
    }

    #[test]
    fn text_damage_coverage_and_pixels_hold_across_clip_and_utf8_matrix() {
        let cases = [
            ("", 0, 0),
            ("A B", -2, 1),
            ("AB\nCD", 1, 0),
            ("Жё й", 0, 2),
            ("A\n\nB", 3, 1),
            ("🛰Z", -1, 0),
        ];
        let clips = [
            (0, 0, 24, 24),
            (2, 3, 13, 9),
            (8, 0, 8, 24),
            (0, 8, 24, 7),
            (-3, -2, 10, 12),
            (24, 0, 4, 24),
        ];

        for (case_index, (text, origin_x, origin_y)) in cases.into_iter().enumerate() {
            for (clip_index, (clip_x, clip_y, clip_width, clip_height)) in
                clips.into_iter().enumerate()
            {
                let mut optimized = Canvas::new(24, 24, 24 * 24 * 4).unwrap();
                let mut reference = Canvas::new(24, 24, 24 * 24 * 4).unwrap();
                optimized.set_clip_rect(clip_x, clip_y, clip_width, clip_height);
                reference.set_clip_rect(clip_x, clip_y, clip_width, clip_height);

                optimized.draw_text(origin_x, origin_y, text, 0x0012_3456);
                let mut x = origin_x;
                let mut y = origin_y;
                for character in text.chars() {
                    if character == '\n' {
                        x = origin_x;
                        y = y.saturating_add(8);
                        continue;
                    }
                    for (row, bits) in glyph(character).iter().copied().enumerate() {
                        for column in 0..5 {
                            if bits & (1 << (4 - column)) != 0 {
                                reference.put_pixel(
                                    x.saturating_add(column as i32),
                                    y.saturating_add(row as i32),
                                    0x0012_3456,
                                );
                            }
                        }
                    }
                    x = x.saturating_add(6);
                }
                optimized.reset_clip();
                reference.reset_clip();

                assert_eq!(
                    optimized.pixels,
                    reference.pixels,
                    "pixel mismatch for text case {case_index}, clip {clip_index}"
                );
                for pixel_y in 0..24 {
                    for pixel_x in 0..24 {
                        if optimized.pixel(pixel_x, pixel_y) != Some(0) {
                            assert!(
                                optimized.damage_regions[..optimized.damage_count]
                                    .iter()
                                    .any(|&(left, top, right, bottom)| {
                                        left <= pixel_x
                                            && pixel_x < right
                                            && top <= pixel_y
                                            && pixel_y < bottom
                                    }),
                                "uncovered text pixel ({pixel_x}, {pixel_y}) for text case {case_index}, clip {clip_index}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn text_continues_after_right_clipped_line_to_render_visible_next_line() {
        let mut actual = Canvas::new(32, 16, 32 * 16 * 4).unwrap();
        let mut reference = Canvas::new(32, 16, 32 * 16 * 4).unwrap();
        actual.draw_text(30, 0, "AB\nA", 0x0012_3456);

        for origin_y in [0i32, 8] {
            for (row, bits) in glyph('A').iter().copied().enumerate() {
                for column in 0..5 {
                    if bits & (1 << (4 - column)) != 0 {
                        reference.put_pixel(
                            30 + column as i32,
                            origin_y + row as i32,
                            0x0012_3456,
                        );
                    }
                }
            }
        }

        assert_eq!(actual.pixels, reference.pixels);
        assert!(actual.pixels[8 * 32..].iter().any(|&pixel| pixel != 0));
        for y in 0..16 {
            for x in 0..32 {
                if actual.pixel(x, y).is_some_and(|pixel| pixel != 0) {
                    assert!(actual.damage_regions[..actual.damage_count]
                        .iter()
                        .any(|&(left, top, right, bottom)| {
                            left <= x && x < right && top <= y && y < bottom
                        }));
                }
            }
        }
    }


    #[test]
    fn batched_pointer_cursor_matches_scanline_reference_and_tracks_damage() {
        for (x, y, clip) in [
            (4, 5, None),
            (-3, 2, None),
            (20, 19, None),
            (3, 4, Some((5, 6, 9, 10))),
            (-2, -1, Some((0, 0, 7, 8))),
            (28, 27, Some((25, 24, 32, 32))),
        ] {
            let mut actual = Canvas::new(32, 32, 32 * 32 * 4).unwrap();
            let mut reference = Canvas::new(32, 32, 32 * 32 * 4).unwrap();
            if let Some((left, top, right, bottom)) = clip {
                actual.set_clip_rect(left, top, right - left, bottom - top);
                reference.set_clip_rect(left, top, right - left, bottom - top);
            }

            actual.reset_render_stats();
            draw_pointer_cursor(&mut actual, x, y);

            for row in 0..13 {
                reference.fill_rect(
                    x.saturating_add(row / 3),
                    y.saturating_add(row),
                    2,
                    1,
                    0x00FF_FFFF,
                );
            }
            reference.fill_rect(x.saturating_add(4), y.saturating_add(8), 5, 2, 0x00FF_FFFF);
            reference.fill_rect(x.saturating_add(6), y.saturating_add(10), 4, 2, 0x00FF_FFFF);

            assert_eq!(actual.pixels, reference.pixels, "cursor pixels at ({x}, {y})");
            for (index, pixel) in actual.pixels.iter().enumerate() {
                if *pixel != 0 {
                    let px = index % actual.width;
                    let py = index / actual.width;
                    assert!(
                        actual.damage_regions[..actual.damage_count]
                            .iter()
                            .any(|&(left, top, right, bottom)| {
                                left <= px && px < right && top <= py && py < bottom
                            }),
                        "cursor damage omitted changed pixel ({px}, {py})"
                    );
                }
            }
            let stats = actual.take_render_stats();
            assert!(stats.fill_ops <= 7, "cursor must use at most seven span fills");
            if (x, y, clip) == (4, 5, None) {
                assert_eq!(stats.fill_ops, 7, "fully visible cursor should use seven span fills");
            }
        }
    }

    #[test]
    fn text_draws_ascii_and_tracks_damage() {
        let mut canvas = Canvas::new(24, 16, 24 * 16 * 4).unwrap();
        canvas.draw_text(1, 1, "A\nB", 0x00FF_FFFF);
        assert!(canvas.pixels.iter().any(|pixel| *pixel != 0));
        let (left, top, right, bottom) = canvas.damage.unwrap();
        assert_eq!((left, top), (1, 1));
        assert!(right > left && bottom > 8);
    }

    #[test]
    fn common_ascii_symbols_have_dedicated_glyphs() {
        for character in "!?,;_ =+*/\\\\|<>()[ ]{}'\"#$%&@^~`".chars() {
            if character == ' ' {
                continue;
            }
            assert_ne!(
                glyph(character),
                [31, 17, 17, 17, 17, 17, 31],
                "{character}"
            );
        }
    }

    #[test]
    fn unsupported_glyph_uses_visible_replacement_box() {
        assert_eq!(glyph('🛰'), [31, 17, 17, 17, 17, 17, 31]);
    }

    #[test]
    fn russian_lowercase_glyphs_are_distinct_from_uppercase() {
        for (lower, upper) in [
            ('а', 'А'),
            ('б', 'Б'),
            ('в', 'В'),
            ('г', 'Г'),
            ('д', 'Д'),
            ('е', 'Е'),
            ('ё', 'Ё'),
            ('ж', 'Ж'),
            ('з', 'З'),
            ('и', 'И'),
            ('й', 'Й'),
            ('к', 'К'),
            ('л', 'Л'),
            ('м', 'М'),
            ('н', 'Н'),
            ('о', 'О'),
            ('п', 'П'),
            ('р', 'Р'),
            ('с', 'С'),
            ('т', 'Т'),
            ('у', 'У'),
            ('ф', 'Ф'),
            ('х', 'Х'),
            ('ц', 'Ц'),
            ('ч', 'Ч'),
            ('ш', 'Ш'),
            ('щ', 'Щ'),
            ('ъ', 'Ъ'),
            ('ы', 'Ы'),
            ('ь', 'Ь'),
            ('э', 'Э'),
            ('ю', 'Ю'),
            ('я', 'Я'),
        ] {
            assert_ne!(glyph(lower), glyph(upper), "case was lost for {lower}");
        }
    }

    #[test]
    fn text_renderer_preserves_case_and_renders_cyrillic_utf8() {
        let mut lower = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        let mut upper = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        lower.draw_text(0, 0, "a", 0x00FF_FFFF);
        upper.draw_text(0, 0, "A", 0x00FF_FFFF);
        assert_ne!(lower.pixels, upper.pixels);

        let mut russian_lower = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        let mut russian_upper = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        russian_lower.draw_text(0, 0, "й", 0x00FF_FFFF);
        russian_upper.draw_text(0, 0, "Й", 0x00FF_FFFF);
        assert_ne!(russian_lower.pixels, russian_upper.pixels);

        let mut russian = Canvas::new(48, 8, 48 * 8 * 4).unwrap();
        russian.draw_text(0, 0, "Привет", 0x00FF_FFFF);
        assert!(russian.pixels.iter().any(|pixel| *pixel != 0));
        assert_eq!(russian.damage, Some((0, 0, 35, 7)));
    }

    #[test]
    fn overlapping_damage_regions_merge_without_excessive_area_growth() {
        let mut canvas = Canvas::new(64, 64, 64 * 64 * 4).unwrap();
        canvas.fill_rect(4, 5, 12, 10, 0x11);
        canvas.fill_rect(10, 5, 12, 10, 0x22);

        assert_eq!(canvas.damage_count, 1);
        assert_eq!(canvas.damage_regions[0], (4, 5, 22, 15));
    }

    #[test]
    fn damage_merging_revisits_regions_after_a_later_merge_expands_the_union() {
        let mut canvas = Canvas::new(16, 8, 16 * 8 * 4).unwrap();

        // The new lower-right rectangle cannot merge exactly with the first
        // region. It does merge with the second region, and that expanded
        // rectangle then becomes exactly adjacent to the first one.
        canvas.mark(0, 0, 4, 4);
        canvas.mark(4, 0, 8, 2);
        canvas.mark(4, 2, 8, 4);

        assert_eq!(canvas.damage_count, 1);
        assert_eq!(canvas.damage_regions[0], (0, 0, 8, 4));
    }

    #[test]
    fn overlapping_l_shaped_damage_keeps_their_exact_regions_separate() {
        let mut canvas = Canvas::new(32, 32, 32 * 32 * 4).unwrap();
        canvas.fill_rect(0, 0, 10, 10, 0x11);
        canvas.fill_rect(5, 5, 10, 10, 0x22);

        assert_eq!(canvas.damage_count, 2);
        assert!(canvas.damage_regions[..canvas.damage_count].contains(&(0, 0, 10, 10)));
        assert!(canvas.damage_regions[..canvas.damage_count].contains(&(5, 5, 15, 15)));
    }

    #[test]
    fn damage_region_overflow_coalesces_the_least_overdraw_pair_and_can_be_cleared() {
        let mut canvas = Canvas::new(128, 128, 128 * 128 * 4).unwrap();
        let mut original =
            [(0usize, 0usize, 0usize, 0usize); crate::display_abi::MAX_DAMAGE_RECTS + 1];
        for (index, region) in original.iter_mut().enumerate() {
            let offset = index * 7;
            *region = (offset, offset, offset + 2, offset + 2);
            canvas.fill_rect(offset as i32, offset as i32, 2, 2, 0x11);
        }

        assert_eq!(canvas.damage_count, crate::display_abi::MAX_DAMAGE_RECTS);
        assert!(canvas.damage_regions[..canvas.damage_count].contains(&(0, 0, 9, 9)));
        for dirty in original {
            for y in dirty.1..dirty.3 {
                for x in dirty.0..dirty.2 {
                    assert!(
                        canvas.damage_regions[..canvas.damage_count]
                            .iter()
                            .any(|region| {
                                x >= region.0 && x < region.2 && y >= region.1 && y < region.3
                            }),
                        "lost invalidation at ({x}, {y})"
                    );
                }
            }
        }
        assert_ne!(canvas.damage_regions[0], (0, 0, 128, 128));
        canvas.clear_damage();
        assert_eq!(canvas.damage, None);
        assert_eq!(canvas.damage_count, 0);
    }

    #[test]
    fn disjoint_damage_regions_remain_separate_for_batched_present() {
        let mut canvas = Canvas::new(12, 8, 12 * 8 * 4).unwrap();
        canvas.put_pixel(1, 1, 0x00FF_0000);
        canvas.put_pixel(10, 6, 0x0000_FF00);

        assert_eq!(canvas.damage_count, 2);
        assert!(canvas.damage_regions[..canvas.damage_count].contains(&(1, 1, 2, 2)));
        assert!(canvas.damage_regions[..canvas.damage_count].contains(&(10, 6, 11, 7)));
        assert_eq!(canvas.damage, Some((1, 1, 11, 7)));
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

    #[test]
    fn render_stats_count_only_visible_text_glyph_pixels_when_enabled() {
        let mut canvas = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        canvas.draw_text(0, 0, "A", 0x00FF_FFFF);
        let disabled = canvas.take_render_stats();
        assert_eq!(disabled.text_glyphs, 0);
        assert_eq!(disabled.text_pixels, 0);

        canvas.reset_render_stats();
        canvas.draw_text(0, 0, "A ", 0x00FF_FFFF);
        let stats = canvas.take_render_stats();
        let expected_pixels = glyph('A')
            .iter()
            .map(|row| u64::from(row.count_ones()))
            .sum::<u64>();
        assert_eq!(stats.text_glyphs, 1);
        assert_eq!(stats.text_pixels, expected_pixels);

        canvas.reset_clip();
        canvas.set_clip_rect(0, 0, 0, 0);
        canvas.draw_text(0, 0, "A", 0x0000_0000);
        let clipped = canvas.take_render_stats();
        assert_eq!(clipped.text_glyphs, 0);
        assert_eq!(clipped.text_pixels, 0);
    }

    #[test]
    fn text_only_render_stats_do_not_enable_bulk_operation_counters() {
        let mut canvas = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        canvas.reset_render_stats();
        canvas.reset_text_render_stats();
        canvas.fill_rect(0, 0, 4, 4, 0x0011_2233);
        canvas.draw_text(0, 0, "A", 0x00FF_FFFF);

        let (glyphs, pixels, _render_us, _render_calls) = canvas.take_text_render_stats();
        assert_eq!(glyphs, 1);
        assert_eq!(
            pixels,
            glyph('A')
                .iter()
                .map(|row| u64::from(row.count_ones()))
                .sum::<u64>()
        );

        let stats = canvas.take_render_stats();
        assert_eq!(stats.fill_ops, 0);
        assert_eq!(stats.fill_pixels, 0);
        assert_eq!(stats.text_glyphs, 0);
        assert_eq!(stats.text_pixels, 0);
    }

    #[test]
    fn render_stats_separate_diagonal_lines_from_axis_aligned_fill_spans() {
        let mut canvas = Canvas::new(8, 8, 8 * 8 * 4).unwrap();
        canvas.reset_render_stats();
        canvas.set_clip_rect(2, 2, 2, 2);
        canvas.line(0, 0, 4, 4, 0x00FF_FFFF);
        canvas.reset_clip();
        canvas.line(1, 6, 4, 6, 0x0000_FF00);

        let stats = canvas.take_render_stats();
        assert_eq!(stats.line_ops, 1);
        assert_eq!(stats.line_pixels, 2);
        // Horizontal lines use the shared bulk-fill path.
        assert_eq!(stats.fill_ops, 1);
        assert_eq!(stats.fill_pixels, 4);
        assert_eq!(canvas.pixels[2 * 8 + 2], 0x00FF_FFFF);
        assert_eq!(canvas.pixels[3 * 8 + 3], 0x00FF_FFFF);
        assert_eq!(canvas.pixels[6 * 8 + 1], 0x0000_FF00);
        assert_eq!(canvas.pixels[6 * 8 + 4], 0x0000_FF00);
    }

    #[test]
    fn render_stats_count_only_clipped_bulk_copy_and_fill_work() {
        let mut canvas = Canvas::new(8, 6, 8 * 6 * 4).unwrap();
        let source = [0x0011_2233; 4 * 3];

        // Counters are opt-in: normal drawing does not accumulate telemetry.
        canvas.fill_rect(0, 0, 2, 2, 0x0000_0000);
        assert_eq!(canvas.take_render_stats().fill_pixels, 0);

        canvas.reset_render_stats();
        canvas.clear(0x0000_0000);
        canvas.set_clip_rect(2, 1, 2, 2);
        assert!(canvas.copy_rect_from_slice(1, 1, &source, 4, 0, 0, 4, 3));
        canvas.fill_rect(0, 0, 8, 6, 0x00FF_FFFF);
        canvas.reset_clip();

        let stats = canvas.take_render_stats();
        assert_eq!(stats.copy_ops, 1);
        assert_eq!(stats.copy_pixels, 4);
        assert_eq!(stats.fill_ops, 2);
        assert_eq!(stats.fill_pixels, 48 + 4);
        canvas.fill_rect(0, 0, 1, 1, 0);
        assert_eq!(canvas.take_render_stats().fill_ops, 0);
    }
}
