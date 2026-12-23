//! Versioned, fixed-width window-server IPC ABI.
//!
//! Window policy is owned by userland. These messages never expose physical
//! framebuffer addresses and fit the kernel's 64-byte IPC message limit.

#![allow(dead_code)]

pub const WINDOW_ABI_VERSION: u16 = 1;
pub const WINDOW_MESSAGE_SIZE: usize = 64;
pub const WINDOW_IPC_LIMIT: usize = 64;
pub const MAX_WINDOWS_PER_SESSION: usize = 4;
pub const MAX_WINDOW_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_SESSION_WINDOW_BYTES: usize = 1024 * 1024 * 1024;
pub const MAX_TITLE_BYTES: usize = 64;
pub const WINDOW_TITLE_CHUNK_BYTES: usize = 30;
pub const MIN_WINDOW_WIDTH: u32 = 96;
pub const MIN_WINDOW_HEIGHT: u32 = 64;
/// Height of the server-owned title bar above each client surface.
pub const WINDOW_TITLEBAR_HEIGHT: u32 = 22;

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
    /// Title chunks: payload[0] is total UTF-8 byte length, payload[1] is
    /// the contiguous byte offset, and payload[2..32] carries up to 30 bytes.
    /// The sequence field identifies all chunks in one title update.
    SetTitle = 4,
    Close = 5,
    Resize = 6,
    ResizeAck = 7,
    Focus = 8,
    ClipboardGet = 9,
    ClipboardSet = 10,
    ClipboardData = 11,
    ClipboardAck = 12,
    FrameAckPoll = 13,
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
            && self.kind <= WindowMessageKind::FrameAckPoll as u16
    }

    /// Binds an IPC message to the exact live sender and registered window.
    /// The kernel IPC sender PID is supplied separately and must never be
    /// trusted from client-controlled payload bytes.
    pub const fn valid_for(
        self,
        sender_pid: u64,
        expected_sender_pid: u64,
        expected_window_id: u64,
        expected_generation: u64,
    ) -> bool {
        self.header_valid()
            && sender_pid != 0
            && sender_pid == expected_sender_pid
            && self.window_id == expected_window_id
            && self.generation == expected_generation
    }

    /// PRESENT payload: damage x/y/width/height followed by the shared-buffer
    /// generation. All fields are little-endian fixed-width integers.
    pub fn present_damage(
        self,
        buffer_width: u32,
        buffer_height: u32,
        expected_buffer_generation: u64,
    ) -> Option<(u32, u32, u32, u32)> {
        if !self.header_valid()
            || self.kind != WindowMessageKind::Present as u16
            || self.sequence == 0
            || buffer_width == 0
            || buffer_height == 0
        {
            return None;
        }
        let read_u32 = |offset: usize| -> u32 {
            u32::from_le_bytes([
                self.payload[offset],
                self.payload[offset + 1],
                self.payload[offset + 2],
                self.payload[offset + 3],
            ])
        };
        let x = read_u32(0);
        let y = read_u32(4);
        let width = read_u32(8);
        let height = read_u32(12);
        let generation = u64::from_le_bytes([
            self.payload[16],
            self.payload[17],
            self.payload[18],
            self.payload[19],
            self.payload[20],
            self.payload[21],
            self.payload[22],
            self.payload[23],
        ]);
        if generation != expected_buffer_generation
            || width == 0
            || height == 0
            || x.checked_add(width)
                .is_none_or(|right| right > buffer_width)
            || y.checked_add(height)
                .is_none_or(|bottom| bottom > buffer_height)
        {
            return None;
        }
        Some((x, y, width, height))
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
    /// Client dimensions are measured below the server-owned title bar. The
    /// stored x/y remain the outer window's top-left corner.
    pub const fn valid(self) -> bool {
        self.width >= MIN_WINDOW_WIDTH
            && self.height >= MIN_WINDOW_HEIGHT
            && self.width <= i32::MAX as u32
            && self.height <= i32::MAX as u32 - WINDOW_TITLEBAR_HEIGHT
            && self.x.checked_add(self.width as i32).is_some()
            && self.outer_bottom_valid()
            && self.height.checked_add(WINDOW_TITLEBAR_HEIGHT).is_some()
            && self.width.checked_mul(self.height).is_some()
    }

    const fn outer_bottom_valid(self) -> bool {
        let Some(client_bottom) = self.y.checked_add(self.height as i32) else {
            return false;
        };
        client_bottom
            .checked_add(WINDOW_TITLEBAR_HEIGHT as i32)
            .is_some()
    }

    /// Desktop-space bounds including the title bar and client area.
    pub const fn outer_rect(self) -> Option<Self> {
        if !self.valid() {
            return None;
        }
        let Some(height) = self.height.checked_add(WINDOW_TITLEBAR_HEIGHT) else {
            return None;
        };
        Some(Self { height, ..self })
    }

    /// Desktop-space origin and dimensions of the client-owned surface.
    pub const fn client_rect(self) -> Option<Self> {
        if !self.valid() {
            return None;
        }
        let Some(y) = self.y.checked_add(WINDOW_TITLEBAR_HEIGHT as i32) else {
            return None;
        };
        Some(Self { y, ..self })
    }

    /// Tests against the complete decorated window, not only its client area.
    pub const fn contains_window(self, x: i32, y: i32) -> bool {
        if !self.valid() {
            return false;
        }
        let Some(right) = self.x.checked_add(self.width as i32) else {
            return false;
        };
        let Some(client_bottom) = self.y.checked_add(self.height as i32) else {
            return false;
        };
        let Some(bottom) = client_bottom.checked_add(WINDOW_TITLEBAR_HEIGHT as i32) else {
            return false;
        };
        x >= self.x && y >= self.y && x < right && y < bottom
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

    pub const fn raw(self) -> u64 {
        self.0
    }
    pub const fn slot(self) -> usize {
        (self.0 as u32) as usize
    }
    pub const fn generation(self) -> u32 {
        (self.0 >> 32) as u32
    }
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

pub fn title_valid(title: &[u8]) -> bool {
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
        assert!(
            !WindowMessage {
                version: 2,
                ..WindowMessage::empty(WindowMessageKind::Create)
            }
            .header_valid()
        );
        assert!(
            !WindowMessage {
                size: 56,
                ..WindowMessage::empty(WindowMessageKind::Create)
            }
            .header_valid()
        );
        assert!(
            !WindowMessage {
                flags: 1,
                ..WindowMessage::empty(WindowMessageKind::Create)
            }
            .header_valid()
        );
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
        let valid = WindowRect {
            x: 10,
            y: 20,
            width: 640,
            height: 480,
        };
        assert_eq!(valid.pixel_bytes(), Some(640 * 480 * 4));
        assert!(valid.contains(10, 20));
        assert!(!valid.contains(650, 500));
        assert_eq!(
            valid.outer_rect(),
            Some(WindowRect {
                height: 480 + WINDOW_TITLEBAR_HEIGHT,
                ..valid
            })
        );
        assert_eq!(
            valid.client_rect(),
            Some(WindowRect {
                y: 20 + WINDOW_TITLEBAR_HEIGHT as i32,
                ..valid
            })
        );
        assert!(valid.contains_window(10, 20));
        assert!(valid.contains_window(10, 20 + 480 + WINDOW_TITLEBAR_HEIGHT as i32 - 1));
        assert!(!valid.contains_window(10, 20 + 480 + WINDOW_TITLEBAR_HEIGHT as i32));
        assert!(
            WindowRect {
                x: i32::MAX,
                ..valid
            }
            .pixel_bytes()
            .is_none()
        );
        assert!(WindowRect { width: 95, ..valid }.pixel_bytes().is_none());
        assert!(
            WindowRect {
                width: 8193,
                height: 8192,
                ..valid
            }
            .pixel_bytes()
            .is_none()
        );
    }

    #[test]
    fn titles_and_session_quota_are_bounded() {
        assert!(title_valid(b"Terminal"));
        assert!(title_valid(&[b'a'; MAX_TITLE_BYTES]));
        assert!(!title_valid(&[b'a'; MAX_TITLE_BYTES + 1]));
        assert!(!title_valid(b""));
        assert!(!title_valid(b"bad\0title"));
        assert!(!title_valid(&[0xFF]));
        assert!(session_quota_allows(8, 8));
        assert!(!session_quota_allows(MAX_SESSION_WINDOW_BYTES, 1));
        assert!(!session_quota_allows(usize::MAX, 1));
    }
    #[test]
    fn frame_ack_poll_is_a_valid_versioned_control_message() {
        let mut message = WindowMessage::empty(WindowMessageKind::FrameAckPoll);
        message.window_id = 7;
        message.generation = 3;
        assert!(message.header_valid());
        assert!(message.valid_for(11, 11, 7, 3));
        assert!(!message.valid_for(12, 11, 7, 3));
    }

    #[test]
    fn messages_are_bound_to_live_sender_window_and_buffer_generation() {
        let mut message = WindowMessage::empty(WindowMessageKind::Present);
        message.window_id = 0x0000_0002_0000_0001;
        message.generation = 2;
        message.sequence = 7;
        message.payload[0..4].copy_from_slice(&10u32.to_le_bytes());
        message.payload[4..8].copy_from_slice(&12u32.to_le_bytes());
        message.payload[8..12].copy_from_slice(&20u32.to_le_bytes());
        message.payload[12..16].copy_from_slice(&30u32.to_le_bytes());
        message.payload[16..24].copy_from_slice(&9u64.to_le_bytes());
        assert!(message.valid_for(44, 44, message.window_id, 2));
        assert!(!message.valid_for(45, 44, message.window_id, 2));
        assert!(!message.valid_for(44, 44, message.window_id, 3));
        assert_eq!(message.present_damage(100, 100, 9), Some((10, 12, 20, 30)));
        assert_eq!(message.present_damage(25, 100, 9), None);
        assert_eq!(message.present_damage(100, 100, 10), None);
    }
}
