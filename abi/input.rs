//! Stable, fixed-width userland keyboard and pointer input ABI.

pub const INPUT_ABI_VERSION: u32 = 1;

pub const INPUT_CAPABILITY_KEYBOARD: u32 = 1 << 0;
pub const INPUT_CAPABILITY_POINTER: u32 = 1 << 1;

pub const INPUT_INFO_FOCUSED: u32 = 1 << 0;

pub const INPUT_EVENT_KEY: u8 = 1;
pub const INPUT_EVENT_POINTER: u8 = 2;

pub const INPUT_EVENT_PRESSED: u8 = 1 << 0;
pub const INPUT_EVENT_RELEASED: u8 = 1 << 1;
pub const INPUT_EVENT_REPEAT: u8 = 1 << 2;

pub const INPUT_READ_NONBLOCK: u64 = 1 << 0;

pub const INPUT_MODIFIER_SHIFT: u8 = 1 << 0;
pub const INPUT_MODIFIER_CONTROL: u8 = 1 << 1;
pub const INPUT_MODIFIER_ALT: u8 = 1 << 2;
pub const INPUT_MODIFIER_CAPS_LOCK: u8 = 1 << 3;

/// Capabilities and a focused-process state snapshot. Key bits use the
/// stable KeyCode numeric values, split into two little-endian u64 words.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct InputInfo {
    pub version: u32,
    pub size: u32,
    pub capabilities: u32,
    pub flags: u32,
    pub dropped_events: u64,
    pub pointer_x: i32,
    pub pointer_y: i32,
    pub pointer_buttons: u8,
    pub modifiers: u8,
    pub reserved: [u8; 6],
    pub key_down: [u64; 2],
}

/// One normalized keyboard or pointer event. Device-specific transport data
/// is intentionally absent. Reserved bytes are always zero on output.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct InputEvent {
    pub version: u32,
    pub size: u32,
    pub kind: u8,
    pub flags: u8,
    pub key_code: u16,
    pub modifiers: u8,
    pub reserved0: [u8; 3],
    pub sequence: u64,
    pub focus_generation: u64,
    pub ascii: u8,
    pub reserved1: [u8; 3],
    pub pointer_x: i32,
    pub pointer_y: i32,
    pub delta_x: i16,
    pub delta_y: i16,
    pub buttons: u8,
    pub reserved2: [u8; 7],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_abi_layout_is_fixed() {
        assert_eq!(core::mem::size_of::<InputInfo>(), 56);
        assert_eq!(core::mem::align_of::<InputInfo>(), 8);
        assert_eq!(core::mem::offset_of!(InputInfo, dropped_events), 16);
        assert_eq!(core::mem::offset_of!(InputInfo, key_down), 40);

        assert_eq!(core::mem::size_of::<InputEvent>(), 56);
        assert_eq!(core::mem::align_of::<InputEvent>(), 8);
        assert_eq!(core::mem::offset_of!(InputEvent, sequence), 16);
        assert_eq!(core::mem::offset_of!(InputEvent, focus_generation), 24);
        assert_eq!(core::mem::offset_of!(InputEvent, pointer_x), 36);
        assert_eq!(core::mem::offset_of!(InputEvent, buttons), 48);
    }

    #[test]
    fn event_and_modifier_flags_do_not_overlap() {
        assert_eq!(INPUT_EVENT_PRESSED & INPUT_EVENT_RELEASED, 0);
        assert_eq!(INPUT_EVENT_REPEAT & INPUT_EVENT_RELEASED, 0);
        assert_eq!(INPUT_MODIFIER_SHIFT & INPUT_MODIFIER_CONTROL, 0);
        assert_eq!(INPUT_MODIFIER_ALT & INPUT_MODIFIER_CAPS_LOCK, 0);
    }
}
