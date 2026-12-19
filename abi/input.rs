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

/// Stable key identifiers used by InputEvent.key_code and InputInfo.key_down.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u16)]
pub enum InputKeyCode {
    Escape = 0,
    Digit1 = 1,
    Digit2 = 2,
    Digit3 = 3,
    Digit4 = 4,
    Digit5 = 5,
    Digit6 = 6,
    Digit7 = 7,
    Digit8 = 8,
    Digit9 = 9,
    Digit0 = 10,
    Minus = 11,
    Equal = 12,
    Backspace = 13,
    Tab = 14,
    Q = 15,
    W = 16,
    E = 17,
    R = 18,
    T = 19,
    Y = 20,
    U = 21,
    I = 22,
    O = 23,
    P = 24,
    LeftBracket = 25,
    RightBracket = 26,
    Enter = 27,
    LeftControl = 28,
    A = 29,
    S = 30,
    D = 31,
    F = 32,
    G = 33,
    H = 34,
    J = 35,
    K = 36,
    L = 37,
    Semicolon = 38,
    Apostrophe = 39,
    Grave = 40,
    LeftShift = 41,
    Backslash = 42,
    Z = 43,
    X = 44,
    C = 45,
    V = 46,
    B = 47,
    N = 48,
    M = 49,
    Comma = 50,
    Period = 51,
    Slash = 52,
    RightShift = 53,
    KeypadMultiply = 54,
    LeftAlt = 55,
    Space = 56,
    CapsLock = 57,
    F1 = 58,
    F2 = 59,
    F3 = 60,
    F4 = 61,
    F5 = 62,
    F6 = 63,
    F7 = 64,
    F8 = 65,
    F9 = 66,
    F10 = 67,
    F11 = 68,
    F12 = 69,
    NumLock = 70,
    ScrollLock = 71,
    Keypad7 = 72,
    Keypad8 = 73,
    Keypad9 = 74,
    KeypadMinus = 75,
    Keypad4 = 76,
    Keypad5 = 77,
    Keypad6 = 78,
    KeypadPlus = 79,
    Keypad1 = 80,
    Keypad2 = 81,
    Keypad3 = 82,
    Keypad0 = 83,
    KeypadPeriod = 84,
    RightControl = 85,
    RightAlt = 86,
    KeypadEnter = 87,
    KeypadSlash = 88,
    Home = 89,
    Up = 90,
    PageUp = 91,
    Left = 92,
    Right = 93,
    End = 94,
    Down = 95,
    PageDown = 96,
    Insert = 97,
    Delete = 98,
}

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
        assert_eq!(InputKeyCode::A as u16, 30);
        assert_eq!(InputKeyCode::LeftShift as u16, 42);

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
