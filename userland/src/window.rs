//! Bounded userland window policy and software composition primitives.
//!
//! This module is deliberately independent of syscall transport. The desktop
//! server can own one WindowManager and connect its validated IPC handlers to
//! these operations without putting window policy in the kernel.

use alloc::vec::Vec;

use crate::{graphics::Canvas, window_abi};

pub use window_abi::{WindowId, WindowRect};

const BACKGROUND: u32 = 0x0018_1B22;

struct WindowSlot {
    generation: u32,
    owner_pid: u64,
    active: bool,
    visible: bool,
    focused: bool,
    rect: WindowRect,
    title: [u8; window_abi::MAX_TITLE_BYTES],
    title_len: usize,
    pixels: Vec<u32>,
    frame_sequence: u64,
    z_order: u64,
}

impl WindowSlot {
    const fn new() -> Self {
        Self {
            generation: 0,
            owner_pid: 0,
            active: false,
            visible: false,
            focused: false,
            rect: WindowRect { x: 0, y: 0, width: 0, height: 0 },
            title: [0; window_abi::MAX_TITLE_BYTES],
            title_len: 0,
            pixels: Vec::new(),
            frame_sequence: 0,
            z_order: 0,
        }
    }

    fn clear(&mut self) {
        self.active = false;
        self.owner_pid = 0;
        self.visible = false;
        self.focused = false;
        self.rect = WindowRect::default();
        self.title.fill(0);
        self.title_len = 0;
        self.pixels = Vec::new();
        self.frame_sequence = 0;
        self.z_order = 0;
    }
}

/// Session-local manager. It owns no kernel framebuffer mapping.
pub struct WindowManager {
    slots: [WindowSlot; window_abi::MAX_WINDOWS_PER_SESSION],
    committed_bytes: usize,
    next_z_order: u64,
    focused: Option<WindowId>,
}

impl WindowManager {
    pub const fn new() -> Self {
        Self {
            slots: [
                WindowSlot::new(),
                WindowSlot::new(),
                WindowSlot::new(),
                WindowSlot::new(),
            ],
            committed_bytes: 0,
            next_z_order: 1,
            focused: None,
        }
    }

    pub const fn window_count(&self) -> usize {
        let mut count = 0;
        let mut index = 0;
        while index < self.slots.len() {
            if self.slots[index].active {
                count += 1;
            }
            index += 1;
        }
        count
    }

    pub const fn committed_bytes(&self) -> usize {
        self.committed_bytes
    }

    pub const fn focused(&self) -> Option<WindowId> {
        self.focused
    }

    fn slot(&self, id: WindowId) -> Result<&WindowSlot, i64> {
        let slot = self.slots.get(id.slot()).ok_or(-9i64)?;
        if !slot.active || slot.generation != id.generation() {
            return Err(-9);
        }
        Ok(slot)
    }

    fn slot_mut(&mut self, id: WindowId) -> Result<&mut WindowSlot, i64> {
        let slot = self.slots.get_mut(id.slot()).ok_or(-9i64)?;
        if !slot.active || slot.generation != id.generation() {
            return Err(-9);
        }
        Ok(slot)
    }

    fn allocate_z_order(&mut self) -> Result<u64, i64> {
        let current = self.next_z_order;
        self.next_z_order = self.next_z_order.checked_add(1).ok_or(-75i64)?;
        Ok(current)
    }

    /// Creates a window only after all geometry, title, quota, and allocation
    /// checks succeed. Existing windows are untouched on failure.
    /// Test/internal creation without a process identity.
    pub fn create(&mut self, rect: WindowRect, title: &[u8]) -> Result<WindowId, i64> {
        self.create_inner(0, rect, title)
    }

    /// Creates the unique top-level window owned by a live application PID.
    pub fn create_for_process(&mut self, owner_pid: u64, rect: WindowRect, title: &[u8]) -> Result<WindowId, i64> {
        if owner_pid == 0 || self.slots.iter().any(|slot| slot.active && slot.owner_pid == owner_pid) {
            return Err(-13);
        }
        self.create_inner(owner_pid, rect, title)
    }

    fn create_inner(&mut self, owner_pid: u64, rect: WindowRect, title: &[u8]) -> Result<WindowId, i64> {
        let bytes = rect.pixel_bytes().ok_or(-22i64)?;
        if !window_abi::title_valid(title) {
            return Err(-22);
        }
        if !window_abi::session_quota_allows(self.committed_bytes, bytes) {
            return Err(-12);
        }
        let index = self.slots.iter().position(|slot| !slot.active).ok_or(-24i64)?;
        let generation = self.slots[index].generation.checked_add(1).ok_or(-75i64)?;
        let pixels_count = bytes / 4;
        let mut pixels = Vec::new();
        pixels.try_reserve_exact(pixels_count).map_err(|_| -12i64)?;
        pixels.resize(pixels_count, BACKGROUND);
        let z_order = self.allocate_z_order()?;

        let slot = &mut self.slots[index];
        slot.generation = generation;
        slot.owner_pid = owner_pid;
        slot.active = true;
        slot.visible = true;
        slot.focused = false;
        slot.rect = rect;
        slot.title.fill(0);
        slot.title[..title.len()].copy_from_slice(title);
        slot.title_len = title.len();
        slot.pixels = pixels;
        slot.frame_sequence = 0;
        slot.z_order = z_order;
        self.committed_bytes += bytes;
        Ok(WindowId::new(index as u32, generation).ok_or(-5i64)?)
    }

    pub fn owner(&self, id: WindowId) -> Result<u64, i64> {
        Ok(self.slot(id)?.owner_pid)
    }

    /// Removes every window belonging to a process. This is idempotent and
    /// makes process-exit cleanup independent of client cooperation.
    pub fn close_process(&mut self, owner_pid: u64) -> Result<usize, i64> {
        if owner_pid == 0 { return Err(-22); }
        let mut ids = [None; window_abi::MAX_WINDOWS_PER_SESSION];
        let mut count = 0;
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.active && slot.owner_pid == owner_pid {
                ids[count] = WindowId::new(index as u32, slot.generation);
                count += 1;
            }
        }
        for id in ids.into_iter().flatten() {
            self.close(id)?;
        }
        Ok(count)
    }

    pub fn close(&mut self, id: WindowId) -> Result<(), i64> {
        let slot = self.slot(id)?;
        let bytes = slot.pixels.len().checked_mul(4).ok_or(-75i64)?;
        let remaining_bytes = self.committed_bytes.checked_sub(bytes).ok_or(-5i64)?;
        let was_focused = self.focused == Some(id);
        self.slots[id.slot()].clear();
        self.committed_bytes = remaining_bytes;
        if was_focused {
            self.focused = None;
            let mut candidate: Option<(u64, WindowId)> = None;
            for (index, slot) in self.slots.iter().enumerate() {
                if slot.active && slot.visible {
                    let id = WindowId::new(index as u32, slot.generation).ok_or(-5i64)?;
                    if candidate.map_or(true, |(z, _)| slot.z_order > z) {
                        candidate = Some((slot.z_order, id));
                    }
                }
            }
            if let Some((_, next)) = candidate {
                self.focus(next)?;
            }
        }
        Ok(())
    }

    /// Resizes transactionally: allocate and validate replacement storage
    /// before swapping out the currently visible frame.
    pub fn resize(&mut self, id: WindowId, rect: WindowRect) -> Result<(), i64> {
        self.slot(id)?;
        let new_bytes = rect.pixel_bytes().ok_or(-22i64)?;
        let old_bytes = self.slots[id.slot()].pixels.len().checked_mul(4).ok_or(-75i64)?;
        let base = self.committed_bytes.checked_sub(old_bytes).ok_or(-5i64)?;
        if !window_abi::session_quota_allows(base, new_bytes) {
            return Err(-12);
        }
        let next_sequence = self.slots[id.slot()]
            .frame_sequence
            .checked_add(1)
            .ok_or(-75i64)?;
        let mut replacement = Vec::new();
        replacement.try_reserve_exact(new_bytes / 4).map_err(|_| -12i64)?;
        replacement.resize(new_bytes / 4, BACKGROUND);
        let slot = &mut self.slots[id.slot()];
        slot.pixels = replacement;
        slot.rect = rect;
        slot.frame_sequence = next_sequence;
        self.committed_bytes = base + new_bytes;
        Ok(())
    }

    pub fn move_to(&mut self, id: WindowId, x: i32, y: i32) -> Result<(), i64> {
        let slot = self.slot_mut(id)?;
        let rect = WindowRect { x, y, ..slot.rect };
        if !rect.valid() {
            return Err(-22);
        }
        slot.rect = rect;
        Ok(())
    }

    pub fn set_title(&mut self, id: WindowId, title: &[u8]) -> Result<(), i64> {
        if !window_abi::title_valid(title) {
            return Err(-22);
        }
        let slot = self.slot_mut(id)?;
        slot.title.fill(0);
        slot.title[..title.len()].copy_from_slice(title);
        slot.title_len = title.len();
        Ok(())
    }

    pub fn title(&self, id: WindowId) -> Result<&str, i64> {
        let slot = self.slot(id)?;
        core::str::from_utf8(&slot.title[..slot.title_len]).map_err(|_| -5)
    }

    pub fn set_visible(&mut self, id: WindowId, visible: bool) -> Result<(), i64> {
        let revoke_focus = !visible && self.focused == Some(id);
        self.slot_mut(id)?.visible = visible;
        if revoke_focus {
            self.slots[id.slot()].focused = false;
            self.focused = None;
        }
        Ok(())
    }

    pub fn focus(&mut self, id: WindowId) -> Result<(), i64> {
        self.slot(id)?;
        if !self.slots[id.slot()].visible {
            return Err(-13);
        }
        let z_order = self.allocate_z_order()?;
        if let Some(previous) = self.focused {
            if let Ok(slot) = self.slot_mut(previous) {
                slot.focused = false;
            }
        }
        let slot = self.slot_mut(id)?;
        slot.focused = true;
        slot.z_order = z_order;
        self.focused = Some(id);
        Ok(())
    }

    /// Accepts a complete client frame. The sequence must increase exactly
    /// once, preventing stale or replayed frame submissions.
    pub fn present(&mut self, id: WindowId, sequence: u64, pixels: &[u32]) -> Result<(), i64> {
        let slot = self.slot_mut(id)?;
        if sequence == 0 || sequence != slot.frame_sequence.checked_add(1).ok_or(-75i64)? {
            return Err(-22);
        }
        if pixels.len() != slot.pixels.len() {
            return Err(-22);
        }
        slot.pixels.copy_from_slice(pixels);
        slot.frame_sequence = sequence;
        Ok(())
    }

    pub fn frame_sequence(&self, id: WindowId) -> Result<u64, i64> {
        Ok(self.slot(id)?.frame_sequence)
    }

    /// Returns the topmost visible window at a desktop-space coordinate.
    pub fn hit_test(&self, x: i32, y: i32) -> Option<WindowId> {
        let mut candidate: Option<(u64, WindowId)> = None;
        for (index, slot) in self.slots.iter().enumerate() {
            if !slot.active || !slot.visible || !slot.rect.contains(x, y) {
                continue;
            }
            let id = WindowId::new(index as u32, slot.generation)?;
            if candidate.map_or(true, |(z, _)| slot.z_order > z) {
                candidate = Some((slot.z_order, id));
            }
        }
        candidate.map(|(_, id)| id)
    }

    /// Software-composites visible client buffers in ascending z-order.
    /// Window coordinates are clipped by the destination canvas.
    pub fn composite(&self, output: &mut Canvas) {
        output.clear(BACKGROUND);
        let mut drawn = [false; window_abi::MAX_WINDOWS_PER_SESSION];
        for _ in 0..self.window_count() {
            let mut next: Option<(usize, u64)> = None;
            for (index, slot) in self.slots.iter().enumerate() {
                if !slot.active || !slot.visible || drawn[index] {
                    continue;
                }
                if next.map_or(true, |(_, z)| slot.z_order < z) {
                    next = Some((index, slot.z_order));
                }
            }
            let Some((index, _)) = next else { break; };
            drawn[index] = true;
            let slot = &self.slots[index];
            for source_y in 0..slot.rect.height as usize {
                let destination_y = slot.rect.y as i64 + source_y as i64;
                if destination_y < 0 || destination_y >= output.height() as i64 {
                    continue;
                }
                for source_x in 0..slot.rect.width as usize {
                    let destination_x = slot.rect.x as i64 + source_x as i64;
                    if destination_x < 0 || destination_x >= output.width() as i64 {
                        continue;
                    }
                    if let Some(color) = slot.pixels.get(source_y * slot.rect.width as usize + source_x) {
                        output.put_pixel(destination_x as i32, destination_y as i32, *color);
                    }
                }
            }

            // Decorations are part of the userland compositor, never the
            // kernel scanout layer. They are drawn after client pixels so a
            // client cannot overwrite its own title bar or close affordance.
            let x = slot.rect.x;
            let y = slot.rect.y;
            let width = slot.rect.width;
            let height = slot.rect.height;
            let title_color = if slot.focused { 0x0038_5A86 } else { 0x0030_343D };
            let border_color = if slot.focused { 0x006A_B7F5 } else { 0x0052_5864 };
            output.fill_rect(x, y, width, 22, title_color);
            output.fill_rect(x, y, width, 2, border_color);
            output.fill_rect(x, y, 2, height, border_color);
            output.fill_rect(x.saturating_add(width as i32).saturating_sub(2), y, 2, height, border_color);
            output.fill_rect(x, y.saturating_add(height as i32).saturating_sub(2), width, 2, border_color);
            let title = core::str::from_utf8(&slot.title[..slot.title_len]).unwrap_or("Window");
            output.draw_text(x.saturating_add(7), y.saturating_add(7), title, 0x00F2_F4F8);
            let close_x = x.saturating_add(width as i32).saturating_sub(19);
            output.fill_rect(close_x, y.saturating_add(4), 14, 14, 0x00B9_3C46);
            output.line(close_x.saturating_add(4), y.saturating_add(7), close_x.saturating_add(10), y.saturating_add(13), 0x00FF_FFFF);
            output.line(close_x.saturating_add(10), y.saturating_add(7), close_x.saturating_add(4), y.saturating_add(13), 0x00FF_FFFF);
        }
    }
}

impl Default for WindowManager {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> WindowRect {
        WindowRect { x, y, width, height }
    }

    #[test]
    fn create_focus_hit_test_and_close_use_generation_safe_ids() {
        let mut manager = WindowManager::new();
        let first = manager.create(rect(0, 0, 100, 80), b"First").unwrap();
        let second = manager.create(rect(20, 20, 100, 80), b"Second").unwrap();
        assert_eq!(manager.hit_test(25, 25), Some(second));
        manager.focus(first).unwrap();
        assert_eq!(manager.focused(), Some(first));
        assert_eq!(manager.hit_test(25, 25), Some(first));
        manager.close(first).unwrap();
        assert_eq!(manager.window_count(), 1);
        assert_eq!(manager.title(first), Err(-9));
        let replacement = manager.create(rect(0, 0, 100, 80), b"Replacement").unwrap();
        assert_ne!(replacement, first);
        assert_eq!(manager.title(replacement), Ok("Replacement"));
        assert_eq!(manager.hit_test(25, 25), Some(replacement));
        assert_eq!(manager.title(second), Ok("Second"));
    }

    #[test]
    fn resize_is_transactional_and_quota_is_released_on_close() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(0, 0, 640, 480), b"Terminal").unwrap();
        let original_bytes = manager.committed_bytes();
        assert_eq!(manager.resize(id, rect(0, 0, 2048, 2048)), Err(-22));
        assert_eq!(manager.committed_bytes(), original_bytes);
        assert_eq!(manager.resize(id, rect(0, 0, 800, 600)), Ok(()));
        assert_eq!(manager.committed_bytes(), 800 * 600 * 4);
        manager.close(id).unwrap();
        assert_eq!(manager.committed_bytes(), 0);
    }

    #[test]
    fn frame_sequence_rejects_replay_and_wrong_buffer_length() {
        let mut manager = WindowManager::new();
        let id = manager.create(rect(0, 0, 100, 80), b"Client").unwrap();
        let frame = alloc::vec![0x0012_3456; 100 * 80];
        assert_eq!(manager.present(id, 1, &frame), Ok(()));
        assert_eq!(manager.present(id, 1, &frame), Err(-22));
        assert_eq!(manager.present(id, 2, &frame[..10]), Err(-22));
        assert_eq!(manager.frame_sequence(id), Ok(1));
    }

    #[test]
    fn compositor_clips_and_respects_z_order_visibility_and_decorations() {
        let mut manager = WindowManager::new();
        let back = manager.create(rect(-2, 0, 100, 80), b"Back").unwrap();
        let front = manager.create(rect(0, 0, 100, 80), b"Front").unwrap();
        let back_frame = alloc::vec![0x0000_FF00; 100 * 80];
        let front_frame = alloc::vec![0x0000_00FF; 100 * 80];
        manager.present(back, 1, &back_frame).unwrap();
        manager.present(front, 1, &front_frame).unwrap();
        manager.focus(front).unwrap();
        let mut output = Canvas::new(100, 80, 100 * 80 * 4).unwrap();
        manager.composite(&mut output);
        assert_eq!(output.pixel(0, 0), Some(0x0038_5A86));
        assert_eq!(output.pixel(30, 30), Some(0x0000_00FF));
        manager.set_visible(front, false).unwrap();
        manager.composite(&mut output);
        assert_eq!(output.pixel(30, 30), Some(0x0000_FF00));
        assert_eq!(manager.hit_test(30, 30), Some(back));
    }
    #[test]
    fn process_owns_at_most_one_window_and_exit_cleanup_is_idempotent() {
        let mut manager = WindowManager::new();
        let first = manager.create_for_process(100, rect(0, 0, 320, 240), b"First").unwrap();
        assert_eq!(manager.owner(first), Ok(100));
        assert_eq!(manager.create_for_process(100, rect(10, 10, 320, 240), b"Second"), Err(-13));
        let other = manager.create_for_process(101, rect(20, 20, 320, 240), b"Other").unwrap();
        assert_eq!(manager.close_process(100), Ok(1));
        assert_eq!(manager.close_process(100), Ok(0));
        assert_eq!(manager.title(first), Err(-9));
        assert_eq!(manager.owner(other), Ok(101));
        assert_eq!(manager.window_count(), 1);
    }

}
