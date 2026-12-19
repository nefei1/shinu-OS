//! Stable, fixed-width userland keyboard and pointer input ABI.

pub const INPUT_ABI_VERSION: u32 = 1;

pub const SYSCALL_INPUT_INFO: u64 = 48;
pub const SYSCALL_INPUT_READ_EVENT: u64 = 49;
pub const SYSCALL_INPUT_SET_FOCUS: u64 = 50;

pub const INPUT_CAPABILITY_KEYBOARD: u32 = 1 << 0;
pub const INPUT_CAPABILITY_POINTER: u32 = 1 << 1;

pub const INPUT_INFO_FOCUSED: u32 = 1 << 0;

pub const INPUT_EVENT_KEY: u8 = 1;
pub const INPUT_EVENT_POINTER: u8 = 2;

pub const INPUT_EVENT_PRESSED: u8 = 1 << 0;
pub const INPUT_EVENT_RELEASED: u8 = 1 << 1;
pub const INPUT_EVENT_REPEAT: u8 = 1 << 2;

pub const INPUT_READ_NONBLOCK: u64 = 1 << 0;

pub const INPUT_POINTER_BUTTON_LEFT: u8 = 1 << 0;
pub const INPUT_POINTER_BUTTON_RIGHT: u8 = 1 << 1;
pub const INPUT_POINTER_BUTTON_MIDDLE: u8 = 1 << 2;

/// Stable key identifiers used by InputEvent.key_code and InputInfo.key_down.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u16)]
pub enum InputKeyCode {
    Unknown = 0,
    Escape = 1,
    Digit1 = 2,
    Digit2 = 3,
    Digit3 = 4,
    Digit4 = 5,
    Digit5 = 6,
    Digit6 = 7,
    Digit7 = 8,
    Digit8 = 9,
    Digit9 = 10,
    Digit0 = 11,
    Minus = 12,
    Equal = 13,
    Backspace = 14,
    Tab = 15,
    Q = 16,
    W = 17,
    E = 18,
    R = 19,
    T = 20,
    Y = 21,
    U = 22,
    I = 23,
    O = 24,
    P = 25,
    LeftBracket = 26,
    RightBracket = 27,
    Enter = 28,
    LeftControl = 29,
    A = 30,
    S = 31,
    D = 32,
    F = 33,
    G = 34,
    H = 35,
    J = 36,
    K = 37,
    L = 38,
    Semicolon = 39,
    Apostrophe = 40,
    Grave = 41,
    LeftShift = 42,
    Backslash = 43,
    Z = 44,
    X = 45,
    C = 46,
    V = 47,
    B = 48,
    N = 49,
    M = 50,
    Comma = 51,
    Period = 52,
    Slash = 53,
    RightShift = 54,
    KeypadMultiply = 55,
    LeftAlt = 56,
    Space = 57,
    CapsLock = 58,
    F1 = 59,
    F2 = 60,
    F3 = 61,
    F4 = 62,
    F5 = 63,
    F6 = 64,
    F7 = 65,
    F8 = 66,
    F9 = 67,
    F10 = 68,
    F11 = 69,
    F12 = 70,
    NumLock = 71,
    ScrollLock = 72,
    Keypad7 = 73,
    Keypad8 = 74,
    Keypad9 = 75,
    KeypadMinus = 76,
    Keypad4 = 77,
    Keypad5 = 78,
    Keypad6 = 79,
    KeypadPlus = 80,
    Keypad1 = 81,
    Keypad2 = 82,
    Keypad3 = 83,
    Keypad0 = 84,
    KeypadPeriod = 85,
    RightControl = 86,
    RightAlt = 87,
    KeypadEnter = 88,
    KeypadSlash = 89,
    Home = 90,
    Up = 91,
    PageUp = 92,
    Left = 93,
    Right = 94,
    End = 95,
    Down = 96,
    PageDown = 97,
    Insert = 98,
    Delete = 99,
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
