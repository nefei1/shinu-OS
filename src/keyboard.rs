use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    i8042,
    input::{self, KeyCode, KeyEvent, KeyState, Modifiers},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InitError {
    ControllerTimeout,
    DeviceRejected,
    UnexpectedResponse(u8),
}

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static TTY_OVERFLOW_REPORTED: AtomicUsize = AtomicUsize::new(0);
const TTY_OVERFLOW_DIAGNOSTIC: &[u8] = b"SHINU_TTY_EVENT_QUEUE_OVERFLOW\r\n";

fn claim_tty_overflow_report(dropped: usize, reported: &AtomicUsize) -> bool {
    loop {
        let previous = reported.load(Ordering::Acquire);
        if dropped <= previous {
            return false;
        }
        if reported
            .compare_exchange(previous, dropped, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

fn report_tty_overflow() {
    if claim_tty_overflow_report(input::TTY_EVENTS.dropped(), &TTY_OVERFLOW_REPORTED) {
        #[cfg(target_os = "none")]
        crate::serial_write(TTY_OVERFLOW_DIAGNOSTIC);
    }
}

#[derive(Clone, Copy)]
struct KeyboardParser {
    extended: bool,
    pause_remaining: u8,
    held: [u64; 2],
    left_shift: bool,
    right_shift: bool,
    left_control: bool,
    right_control: bool,
    left_alt: bool,
    right_alt: bool,
    caps_lock: bool,
}

impl KeyboardParser {
    const fn new() -> Self {
        Self {
            extended: false,
            pause_remaining: 0,
            held: [0; 2],
            left_shift: false,
            right_shift: false,
            left_control: false,
            right_control: false,
            left_alt: false,
            right_alt: false,
            caps_lock: false,
        }
    }

    fn is_held(&self, code: KeyCode) -> bool {
        let index = code as usize;
        self.held[index / 64] & (1u64 << (index % 64)) != 0
    }

    fn set_held(&mut self, code: KeyCode, held: bool) {
        let index = code as usize;
        let mask = 1u64 << (index % 64);
        if held {
            self.held[index / 64] |= mask;
        } else {
            self.held[index / 64] &= !mask;
        }
    }

    fn modifiers(&self) -> Modifiers {
        Modifiers(
            (if self.left_shift || self.right_shift {
                Modifiers::SHIFT
            } else {
                0
            }) | (if self.left_control || self.right_control {
                Modifiers::CONTROL
            } else {
                0
            }) | (if self.left_alt || self.right_alt {
                Modifiers::ALT
            } else {
                0
            }) | (if self.caps_lock {
                Modifiers::CAPS_LOCK
            } else {
                0
            }),
        )
    }

    fn reset_after_transport_error(&mut self) {
        self.extended = false;
        self.pause_remaining = 0;
        self.held = [0; 2];
        self.left_shift = false;
        self.right_shift = false;
        self.left_control = false;
        self.right_control = false;
        self.left_alt = false;
        self.right_alt = false;
    }

    fn feed(&mut self, byte: u8) -> Option<KeyEvent> {
        if self.pause_remaining != 0 {
            self.pause_remaining -= 1;
            return None;
        }
        if byte == 0xE1 {
            self.extended = false;
            self.pause_remaining = 5;
            return None;
        }
        if byte == 0xE0 {
            self.extended = true;
            return None;
        }

        let extended = core::mem::replace(&mut self.extended, false);
        let released = byte & 0x80 != 0;
        let scan = byte & 0x7F;
        let code = map_key(scan, extended);

        let was_held = self.is_held(code);
        self.set_held(code, !released);
        let pressed = !released;

        match code {
            KeyCode::LeftShift => self.left_shift = pressed,
            KeyCode::RightShift => self.right_shift = pressed,
            KeyCode::LeftControl => self.left_control = pressed,
            KeyCode::RightControl => self.right_control = pressed,
            KeyCode::LeftAlt => self.left_alt = pressed,
            KeyCode::RightAlt => self.right_alt = pressed,
            KeyCode::CapsLock if pressed && !was_held => self.caps_lock = !self.caps_lock,
            _ => {}
        }

        let modifiers = self.modifiers();
        let character = if pressed {
            translate_scancode(scan, extended, modifiers)
        } else {
            None
        };

        Some(KeyEvent {
            code,
            state: if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            modifiers,
            character,
            repeat: pressed && was_held,
        })
    }
}

struct ParserCell(UnsafeCell<KeyboardParser>);
unsafe impl Sync for ParserCell {}
static PARSER: ParserCell = ParserCell(UnsafeCell::new(KeyboardParser::new()));

fn map_key(scan: u8, extended: bool) -> KeyCode {
    if extended {
        return match scan {
            0x1C => KeyCode::KeypadEnter,
            0x1D => KeyCode::RightControl,
            0x35 => KeyCode::KeypadSlash,
            0x38 => KeyCode::RightAlt,
            0x47 => KeyCode::Home,
            0x48 => KeyCode::Up,
            0x49 => KeyCode::PageUp,
            0x4B => KeyCode::Left,
            0x4D => KeyCode::Right,
            0x4F => KeyCode::End,
            0x50 => KeyCode::Down,
            0x51 => KeyCode::PageDown,
            0x52 => KeyCode::Insert,
            0x53 => KeyCode::Delete,
            _ => KeyCode::Unknown,
        };
    }

    match scan {
        0x01 => KeyCode::Escape,
        0x02 => KeyCode::Digit1,
        0x03 => KeyCode::Digit2,
        0x04 => KeyCode::Digit3,
        0x05 => KeyCode::Digit4,
        0x06 => KeyCode::Digit5,
        0x07 => KeyCode::Digit6,
        0x08 => KeyCode::Digit7,
        0x09 => KeyCode::Digit8,
        0x0A => KeyCode::Digit9,
        0x0B => KeyCode::Digit0,
        0x0C => KeyCode::Minus,
        0x0D => KeyCode::Equal,
        0x0E => KeyCode::Backspace,
        0x0F => KeyCode::Tab,
        0x10 => KeyCode::Q,
        0x11 => KeyCode::W,
        0x12 => KeyCode::E,
        0x13 => KeyCode::R,
        0x14 => KeyCode::T,
        0x15 => KeyCode::Y,
        0x16 => KeyCode::U,
        0x17 => KeyCode::I,
        0x18 => KeyCode::O,
        0x19 => KeyCode::P,
        0x1A => KeyCode::LeftBracket,
        0x1B => KeyCode::RightBracket,
        0x1C => KeyCode::Enter,
        0x1D => KeyCode::LeftControl,
        0x1E => KeyCode::A,
        0x1F => KeyCode::S,
        0x20 => KeyCode::D,
        0x21 => KeyCode::F,
        0x22 => KeyCode::G,
        0x23 => KeyCode::H,
        0x24 => KeyCode::J,
        0x25 => KeyCode::K,
        0x26 => KeyCode::L,
        0x27 => KeyCode::Semicolon,
        0x28 => KeyCode::Apostrophe,
        0x29 => KeyCode::Grave,
        0x2A => KeyCode::LeftShift,
        0x2B => KeyCode::Backslash,
        0x2C => KeyCode::Z,
        0x2D => KeyCode::X,
        0x2E => KeyCode::C,
        0x2F => KeyCode::V,
        0x30 => KeyCode::B,
        0x31 => KeyCode::N,
        0x32 => KeyCode::M,
        0x33 => KeyCode::Comma,
        0x34 => KeyCode::Period,
        0x35 => KeyCode::Slash,
        0x36 => KeyCode::RightShift,
        0x37 => KeyCode::KeypadMultiply,
        0x38 => KeyCode::LeftAlt,
        0x39 => KeyCode::Space,
        0x3A => KeyCode::CapsLock,
        0x3B => KeyCode::F1,
        0x3C => KeyCode::F2,
        0x3D => KeyCode::F3,
        0x3E => KeyCode::F4,
        0x3F => KeyCode::F5,
        0x40 => KeyCode::F6,
        0x41 => KeyCode::F7,
        0x42 => KeyCode::F8,
        0x43 => KeyCode::F9,
        0x44 => KeyCode::F10,
        0x45 => KeyCode::NumLock,
        0x46 => KeyCode::ScrollLock,
        0x47 => KeyCode::Keypad7,
        0x48 => KeyCode::Keypad8,
        0x49 => KeyCode::Keypad9,
        0x4A => KeyCode::KeypadMinus,
        0x4B => KeyCode::Keypad4,
        0x4C => KeyCode::Keypad5,
        0x4D => KeyCode::Keypad6,
        0x4E => KeyCode::KeypadPlus,
        0x4F => KeyCode::Keypad1,
        0x50 => KeyCode::Keypad2,
        0x51 => KeyCode::Keypad3,
        0x52 => KeyCode::Keypad0,
        0x53 => KeyCode::KeypadPeriod,
        0x57 => KeyCode::F11,
        0x58 => KeyCode::F12,
        _ => KeyCode::Unknown,
    }
}

fn translate_scancode(scan: u8, extended: bool, modifiers: Modifiers) -> Option<u8> {
    if extended {
        return match scan {
            0x1C => Some(b'\n'),
            _ => None,
        };
    }
    let shift = modifiers.contains(Modifiers::SHIFT);
    let caps = modifiers.contains(Modifiers::CAPS_LOCK);
    let letter = match scan {
        0x10 => Some(b'q'),
        0x11 => Some(b'w'),
        0x12 => Some(b'e'),
        0x13 => Some(b'r'),
        0x14 => Some(b't'),
        0x15 => Some(b'y'),
        0x16 => Some(b'u'),
        0x17 => Some(b'i'),
        0x18 => Some(b'o'),
        0x19 => Some(b'p'),
        0x1E => Some(b'a'),
        0x1F => Some(b's'),
        0x20 => Some(b'd'),
        0x21 => Some(b'f'),
        0x22 => Some(b'g'),
        0x23 => Some(b'h'),
        0x24 => Some(b'j'),
        0x25 => Some(b'k'),
        0x26 => Some(b'l'),
        0x2C => Some(b'z'),
        0x2D => Some(b'x'),
        0x2E => Some(b'c'),
        0x2F => Some(b'v'),
        0x30 => Some(b'b'),
        0x31 => Some(b'n'),
        0x32 => Some(b'm'),
        _ => None,
    };
    if let Some(letter) = letter {
        return Some(if shift ^ caps {
            letter.to_ascii_uppercase()
        } else {
            letter
        });
    }
    Some(match scan {
        0x02 => {
            if shift {
                b'!'
            } else {
                b'1'
            }
        }
        0x03 => {
            if shift {
                b'@'
            } else {
                b'2'
            }
        }
        0x04 => {
            if shift {
                b'#'
            } else {
                b'3'
            }
        }
        0x05 => {
            if shift {
                b'$'
            } else {
                b'4'
            }
        }
        0x06 => {
            if shift {
                b'%'
            } else {
                b'5'
            }
        }
        0x07 => {
            if shift {
                b'^'
            } else {
                b'6'
            }
        }
        0x08 => {
            if shift {
                b'&'
            } else {
                b'7'
            }
        }
        0x09 => {
            if shift {
                b'*'
            } else {
                b'8'
            }
        }
        0x0A => {
            if shift {
                b'('
            } else {
                b'9'
            }
        }
        0x0B => {
            if shift {
                b')'
            } else {
                b'0'
            }
        }
        0x0C => {
            if shift {
                b'_'
            } else {
                b'-'
            }
        }
        0x0D => {
            if shift {
                b'+'
            } else {
                b'='
            }
        }
        0x0E => 0x08,
        0x0F => b'\t',
        0x1A => {
            if shift {
                b'{'
            } else {
                b'['
            }
        }
        0x1B => {
            if shift {
                b'}'
            } else {
                b']'
            }
        }
        0x1C => b'\n',
        0x27 => {
            if shift {
                b':'
            } else {
                b';'
            }
        }
        0x28 => {
            if shift {
                b'"'
            } else {
                b'\''
            }
        }
        0x29 => {
            if shift {
                b'~'
            } else {
                b'`'
            }
        }
        0x2B => {
            if shift {
                b'|'
            } else {
                b'\\'
            }
        }
        0x33 => {
            if shift {
                b'<'
            } else {
                b','
            }
        }
        0x34 => {
            if shift {
                b'>'
            } else {
                b'.'
            }
        }
        0x35 => {
            if shift {
                b'?'
            } else {
                b'/'
            }
        }
        0x39 => b' ',
        _ => return None,
    })
}

pub fn initialize() -> Result<(), InitError> {
    INITIALIZED.store(false, Ordering::Release);
    input::set_keyboard_available(false);
    i8042::send_device_command(false, 0xF4).map_err(|error| match error {
        i8042::ControllerError::DeviceRejected => InitError::DeviceRejected,
        i8042::ControllerError::UnexpectedResponse(value) => InitError::UnexpectedResponse(value),
        _ => InitError::ControllerTimeout,
    })?;
    unsafe {
        *PARSER.0.get() = KeyboardParser::new();
    }
    INITIALIZED.store(true, Ordering::Release);
    Ok(())
}

pub fn is_initialized() -> bool {
    INITIALIZED.load(Ordering::Acquire)
}

/// Pops character and history-navigation presses for the canonical TTY.
pub fn pop_tty_event() -> Option<KeyEvent> {
    let event = input::TTY_EVENTS.pop();
    report_tty_overflow();
    event
}

pub fn has_pending_tty_event() -> bool {
    !input::TTY_EVENTS.is_empty()
}

pub fn pop_char() -> Option<u8> {
    loop {
        let event = pop_tty_event()?;
        if let Some(character) = event.character {
            return Some(character);
        }
    }
}

// TTY_EVENTS is separate from KEY_EVENTS. publish_key_event() notifies
// readers of the latter; notify again only after this queue contains the
// character so an SMP waiter cannot consume the earlier notification,
// observe an empty TTY queue, and park past the event.
fn publish_tty_event_after_enqueue<const N: usize>(
    queue: &input::SpscQueue<KeyEvent, N>,
    event: KeyEvent,
    notify: impl FnOnce(),
) -> bool {
    let published = queue.push(event);
    notify();
    published
}

/// Feeds one translated set-1 byte. Kept public for deterministic host tests.
pub fn handle_scancode(byte: u8) -> bool {
    let (event, key_down, modifiers) = unsafe {
        let parser = &mut *PARSER.0.get();
        let event = parser.feed(byte);
        (event, parser.held, parser.modifiers())
    };
    let Some(event) = event else {
        return false;
    };
    let focus = input::focus_snapshot();
    let _ = input::publish_key_event(event, key_down, modifiers);
    let tty_input = event.state == KeyState::Pressed
        && (event.character.is_some() || matches!(event.code, KeyCode::Up | KeyCode::Down));
    // The focused ring-3 process owns keyboard input exclusively. Keep the
    // canonical TTY queue independent by admitting characters only while its
    // focus generation remains unchanged across event publication.
    let tty_accepted =
        tty_input && input::tty_reader_accepts_focus(focus.0) && input::focus_snapshot() == focus;
    let tty_published = if tty_accepted {
        publish_tty_event_after_enqueue(&input::TTY_EVENTS, event, || {
            #[cfg(target_os = "none")]
            crate::scheduler::notify_input_ready();
        })
    } else {
        false
    };

    // Keep a narrow IRQ-safe trace for the QEMU focus-handoff regression. The
    // raw UART writer avoids scheduler/preemption locks in interrupt context.
    #[cfg(feature = "smp-test-hooks")]
    if event.state == KeyState::Pressed
        && matches!(event.code, KeyCode::Enter | KeyCode::KeypadEnter)
    {
        let marker = if !tty_input {
            b"SHINU_KEYBOARD_ENTER_REJECTED reason=not-tty-input\n" as &[u8]
        } else if !tty_accepted {
            b"SHINU_KEYBOARD_ENTER_REJECTED reason=focus-gate\n" as &[u8]
        } else if tty_published {
            b"SHINU_KEYBOARD_ENTER_QUEUED\n" as &[u8]
        } else {
            b"SHINU_KEYBOARD_ENTER_REJECTED reason=queue-full\n" as &[u8]
        };
        crate::serial_write_raw(marker);
    }
    true
}

/// IRQ1 handler body. It reads one byte and publishes a normalized key event.
pub fn handle_interrupt() -> bool {
    if !is_initialized() {
        return false;
    }
    match i8042::read_irq_byte() {
        i8042::IrqReadResult::Byte(byte) => {
            #[cfg(feature = "smp-test-hooks")]
            if byte == 0x1C {
                crate::serial_write_raw(b"SHINU_KEYBOARD_RAW_ENTER_MAKE\n");
            } else if byte == 0x9C {
                crate::serial_write_raw(b"SHINU_KEYBOARD_RAW_ENTER_BREAK\n");
            }
            handle_scancode(byte)
        }
        i8042::IrqReadResult::Corrupt => {
            unsafe {
                (&mut *PARSER.0.get()).reset_after_transport_error();
            }
            input::reset_keyboard_state();
            true
        }
        i8042::IrqReadResult::Empty => {
            #[cfg(feature = "smp-test-hooks")]
            if input::tty_reader_accepts_focus(input::focus_snapshot().0) {
                crate::serial_write_raw(b"SHINU_KEYBOARD_IRQ_EMPTY\n");
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tty_waiter_notification_follows_tty_queue_publication() {
        let queue = input::SpscQueue::<KeyEvent, 1>::new();
        let event = KeyEvent {
            code: KeyCode::A,
            state: KeyState::Pressed,
            modifiers: Modifiers(0),
            character: Some(b'a'),
            repeat: false,
        };
        let mut notified = false;
        assert!(publish_tty_event_after_enqueue(&queue, event, || {
            assert_eq!(queue.peek(), Some(event));
            notified = true;
        }));
        assert!(notified);
    }

    #[test]
    fn tty_queue_overflow_diagnostic_is_bounded_and_reported_once_per_drop_count() {
        let reported = AtomicUsize::new(0);
        assert!(claim_tty_overflow_report(1, &reported));
        assert!(!claim_tty_overflow_report(1, &reported));
        assert!(claim_tty_overflow_report(4, &reported));
        assert!(!claim_tty_overflow_report(3, &reported));
        assert_eq!(reported.load(Ordering::Acquire), 4);
    }

    #[test]
    fn tty_overflow_diagnostic_uses_a_real_crlf() {
        assert_eq!(
            TTY_OVERFLOW_DIAGNOSTIC,
            b"SHINU_TTY_EVENT_QUEUE_OVERFLOW\r\n"
        );
    }

    #[test]
    fn press_release_and_extended_navigation_are_events() {
        let mut parser = KeyboardParser::new();
        let press = parser.feed(0x1E).unwrap();
        assert_eq!(press.code, KeyCode::A);
        assert_eq!(press.state, KeyState::Pressed);
        assert_eq!(press.character, Some(b'a'));
        let release = parser.feed(0x9E).unwrap();
        assert_eq!(release.state, KeyState::Released);
        assert_eq!(release.character, None);
        parser.feed(0xE0);
        let arrow = parser.feed(0x48).unwrap();
        assert_eq!(arrow.code, KeyCode::Up);
    }

    #[test]
    fn repeated_make_code_is_marked_without_repeating_lock_toggles() {
        let mut parser = KeyboardParser::new();
        let first = parser.feed(0x1E).unwrap();
        let repeat = parser.feed(0x1E).unwrap();
        assert!(!first.repeat);
        assert!(repeat.repeat);
        assert_eq!(repeat.character, Some(b'a'));
    }

    #[test]
    fn left_and_right_shift_are_independent_and_caps_does_not_repeat() {
        let mut parser = KeyboardParser::new();
        parser.feed(0x2A);
        parser.feed(0x36);
        parser.feed(0xAA);
        assert_eq!(parser.feed(0x1E).unwrap().character, Some(b'A'));
        parser.feed(0xB6);
        parser.feed(0x3A);
        let caps_repeat = parser.feed(0x3A).unwrap();
        assert!(caps_repeat.repeat);
        assert!(caps_repeat.modifiers.contains(Modifiers::CAPS_LOCK));
    }

    #[test]
    fn control_shift_chord_modifiers_are_captured_on_target_key() {
        let mut parser = KeyboardParser::new();
        let control = parser.feed(0x1D).unwrap();
        assert_eq!(control.code, KeyCode::LeftControl);
        assert!(control.modifiers.contains(Modifiers::CONTROL));

        let shift = parser.feed(0x2A).unwrap();
        assert_eq!(shift.code, KeyCode::LeftShift);
        assert!(shift.modifiers.contains(Modifiers::CONTROL));
        assert!(shift.modifiers.contains(Modifiers::SHIFT));

        let target = parser.feed(0x2E).unwrap();
        assert_eq!(target.code, KeyCode::C);
        assert!(target.modifiers.contains(Modifiers::CONTROL));
        assert!(target.modifiers.contains(Modifiers::SHIFT));

        parser.feed(0xAE);
        parser.feed(0xAA);
        let control_release = parser.feed(0x9D).unwrap();
        assert_eq!(control_release.modifiers.0, 0);
    }

    #[test]
    fn transport_error_clears_partial_extended_sequence() {
        let mut parser = KeyboardParser::new();
        parser.feed(0xE0);
        parser.reset_after_transport_error();
        let event = parser.feed(0x48).unwrap();
        assert_eq!(event.code, KeyCode::Keypad8);
        assert_eq!(event.character, None);
    }

    #[test]
    fn pause_sequence_is_ignored_and_parser_recovers() {
        let mut parser = KeyboardParser::new();
        parser.feed(0xE1);
        for byte in [0x1D, 0x45, 0xE1, 0x9D, 0xC5] {
            assert_eq!(parser.feed(byte), None);
        }
        assert_eq!(parser.feed(0x1E).unwrap().character, Some(b'a'));
    }
}
