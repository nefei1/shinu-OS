//! Versioned, fixed-width window-server IPC ABI.
//!
//! Window policy is owned by userland. These messages never expose physical
//! framebuffer addresses and fit the kernel's 64-byte IPC message limit.

#![allow(dead_code)]

pub const WINDOW_ABI_VERSION: u16 = 1;
pub const WINDOW_MESSAGE_SIZE: usize = 64;
pub const WINDOW_IPC_LIMIT: usize = 64;
pub const MAX_WINDOWS_PER_SESSION: usize = 4;
pub const MAX_WINDOW_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SESSION_WINDOW_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TITLE_BYTES: usize = 48;
pub const MIN_WINDOW_WIDTH: u32 = 96;
pub const MIN_WINDOW_HEIGHT: u32 = 64;

pub const WINDOW_FLAG_VISIBLE: u16 = 1 << 0;
pub const WINDOW_FLAG_RESIZABLE: u16 = 1 << 1;
pub const WINDOW_FLAG_DECORATED: u16 = 1 << 2;
pub const WINDOW_KNOWN_FLAGS: u16 =
    WINDOW_FLAG_VISIBLE | WINDOW_FLAG_RESIZABLE | WINDOW_FLAG_DECORATED;

#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WindowMessageKind {
    Create = 1,
    Present = 2,
    FrameAck = 3,
    SetTitle = 4,
    Close = 5,
    Resize = 6,
    ResizeAck = 7,
    Focus = 8,
    ClipboardGet = 9,
    ClipboardSet = 10,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowMessage {
    pub version: u16,
    pub kind: u16,
    pub size: u16,
    pub flags: u16,
    pub window_id: u64,
    pub generation: u64,
    pub sequence: u64,
    pub payload: [u8; 32],
}

impl WindowMessage {
    pub const fn empty(kind: WindowMessageKind) -> Self {
        Self {
            version: WINDOW_ABI_VERSION,
            kind: kind as u16,
            size: WINDOW_MESSAGE_SIZE as u16,
            flags: 0,
            window_id: 0,
            generation: 0,
            sequence: 0,
            payload: [0; 32],
        }
    }

    pub const fn header_valid(self) -> bool {
        self.version == WINDOW_ABI_VERSION
            && self.size as usize == WINDOW_MESSAGE_SIZE
            && self.flags == 0
            && self.kind >= WindowMessageKind::Create as u16
            && self.kind <= WindowMessageKind::ClipboardSet as u16
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl WindowRect {
    pub const fn valid(self) -> bool {
        self.width >= MIN_WINDOW_WIDTH
            && self.height >= MIN_WINDOW_HEIGHT
            && self.x.checked_add(self.width as i32).is_some()
            && self.y.checked_add(self.height as i32).is_some()
            && self.width.checked_mul(self.height).is_some()
    }

    pub const fn pixel_bytes(self) -> Option<usize> {
        if !self.valid() {
            return None;
        }
        match (self.width as usize).checked_mul(self.height as usize) {
            Some(pixels) => match pixels.checked_mul(4) {
                Some(bytes) if bytes <= MAX_WINDOW_BYTES => Some(bytes),
                _ => None,
            },
            None => None,
        }
    }

    pub const fn contains(self, x: i32, y: i32) -> bool {
        if !self.valid() {
            return false;
        }
        let right = match self.x.checked_add(self.width as i32) {
            Some(value) => value,
            None => return false,
        };
        let bottom = match self.y.checked_add(self.height as i32) {
            Some(value) => value,
            None => return false,
        };
        x >= self.x && y >= self.y && x < right && y < bottom
    }
}

/// A session-local ID. The high 32 bits are a non-zero generation and the
/// low 32 bits are a slot index. IDs are never accepted without both parts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WindowId(u64);

impl WindowId {
    pub const fn new(slot: u32, generation: u32) -> Option<Self> {
        if slot >= MAX_WINDOWS_PER_SESSION as u32 || generation == 0 {
            None
        } else {
            Some(Self(((generation as u64) << 32) | slot as u64))
        }
    }

    pub const fn raw(self) -> u64 { self.0 }
    pub const fn slot(self) -> usize { (self.0 as u32) as usize }
    pub const fn generation(self) -> u32 { (self.0 >> 32) as u32 }
    pub const fn matches(self, slot: usize, generation: u32) -> bool {
        self.slot() == slot && self.generation() == generation
    }
}

pub const fn session_quota_allows(current: usize, requested: usize) -> bool {
    match current.checked_add(requested) {
        Some(total) => total <= MAX_SESSION_WINDOW_BYTES,
        None => false,
    }
}

pub const fn title_valid(title: &[u8]) -> bool {
    if title.is_empty() || title.len() > MAX_TITLE_BYTES {
        return false;
    }
    let mut index = 0;
    while index < title.len() {
        if title[index] == 0 {
            return false;
        }
        index += 1;
    }
    core::str::from_utf8(title).is_ok()
}

const _: () = {
    assert!(core::mem::size_of::<WindowMessage>() == WINDOW_MESSAGE_SIZE);
    assert!(core::mem::align_of::<WindowMessage>() == 8);
    assert!(core::mem::size_of::<WindowRect>() == 16);
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_layout_and_header_are_stable() {
        assert_eq!(core::mem::size_of::<WindowMessage>(), 64);
        assert_eq!(core::mem::offset_of!(WindowMessage, window_id), 8);
        assert_eq!(core::mem::offset_of!(WindowMessage, sequence), 24);
        assert_eq!(core::mem::offset_of!(WindowMessage, payload), 32);
        assert!(WindowMessage::empty(WindowMessageKind::Create).header_valid());
        assert!(!WindowMessage { version: 2, ..WindowMessage::empty(WindowMessageKind::Create) }.header_valid());
        assert!(!WindowMessage { size: 56, ..WindowMessage::empty(WindowMessageKind::Create) }.header_valid());
        assert!(!WindowMessage { flags: 1, ..WindowMessage::empty(WindowMessageKind::Create) }.header_valid());
    }

    #[test]
    fn window_ids_reject_invalid_slots_and_zero_generations() {
        assert!(WindowId::new(0, 1).is_some());
        assert!(WindowId::new(3, u32::MAX).is_some());
        assert!(WindowId::new(4, 1).is_none());
        assert!(WindowId::new(0, 0).is_none());
        let id = WindowId::new(2, 9).unwrap();
        assert!(id.matches(2, 9));
        assert!(!id.matches(2, 8));
        assert!(!id.matches(1, 9));
    }

    #[test]
    fn geometry_uses_checked_arithmetic_and_enforces_storage_caps() {
        let valid = WindowRect { x: 10, y: 20, width: 640, height: 480 };
        assert_eq!(valid.pixel_bytes(), Some(640 * 480 * 4));
        assert!(valid.contains(10, 20));
        assert!(!valid.contains(650, 500));
        assert!(WindowRect { x: i32::MAX, ..valid }.pixel_bytes().is_none());
        assert!(WindowRect { width: 95, ..valid }.pixel_bytes().is_none());
        assert!(WindowRect { width: 2048, height: 2048, ..valid }.pixel_bytes().is_none());
    }

    #[test]
    fn titles_and_session_quota_are_bounded() {
        assert!(title_valid(b"Terminal"));
        assert!(!title_valid(b""));
        assert!(!title_valid(b"bad\0title"));
        assert!(!title_valid(&[0xFF]));
        assert!(session_quota_allows(8, 8));
        assert!(!session_quota_allows(MAX_SESSION_WINDOW_BYTES, 1));
        assert!(!session_quota_allows(usize::MAX, 1));
    }
}
