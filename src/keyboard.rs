use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

const DATA_PORT: u16 = 0x60;
const STATUS_PORT: u16 = 0x64;
const QUEUE_SIZE: usize = 256;
const QUEUE_MASK: usize = QUEUE_SIZE - 1;
const WAIT_LIMIT: usize = 1_000_000;

static QUEUE: [AtomicU8; QUEUE_SIZE] =
    [const { AtomicU8::new(0) }; QUEUE_SIZE];
static HEAD: AtomicUsize = AtomicUsize::new(0);
static TAIL: AtomicUsize = AtomicUsize::new(0);

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static LEFT_SHIFT: AtomicBool = AtomicBool::new(false);
static RIGHT_SHIFT: AtomicBool = AtomicBool::new(false);
static CAPS_LOCK: AtomicBool = AtomicBool::new(false);
static EXTENDED_CODE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InitError {
    ControllerTimeout,
    DeviceRejected,
    UnexpectedResponse(u8),
}

#[inline]
fn inb(port: u16) -> u8 {
    let value: u8;

    unsafe {
        core::arch::asm!(
            "in al, dx",
            in("dx") port,
            out("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }

    value
}

#[inline]
fn outb(port: u16, value: u8) {
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

fn wait_input_empty() -> bool {
    for _ in 0..WAIT_LIMIT {
        if inb(STATUS_PORT) & 0x02 == 0 {
            return true;
        }
        core::hint::spin_loop();
    }

    false
}

fn wait_output_full() -> bool {
    for _ in 0..WAIT_LIMIT {
        if inb(STATUS_PORT) & 0x01 != 0 {
            return true;
        }
        core::hint::spin_loop();
    }

    false
}

fn send_controller_command(command: u8) -> Result<(), InitError> {
    if !wait_input_empty() {
        return Err(InitError::ControllerTimeout);
    }

    outb(STATUS_PORT, command);
    Ok(())
}

fn write_controller_data(value: u8) -> Result<(), InitError> {
    if !wait_input_empty() {
        return Err(InitError::ControllerTimeout);
    }

    outb(DATA_PORT, value);
    Ok(())
}

fn read_controller_data() -> Result<u8, InitError> {
    if !wait_output_full() {
        return Err(InitError::ControllerTimeout);
    }

    Ok(inb(DATA_PORT))
}

/// Initializes the first PS/2 port and enables translated set-1 keyboard data.
///
/// The controller is configured before the PIC unmasks IRQ1, so command
/// responses cannot be mistaken for key events by the interrupt handler.
pub fn initialize() -> Result<(), InitError> {
    INITIALIZED.store(false, Ordering::Release);

    // Disable the first port while its configuration is changed.
    send_controller_command(0xAD)?;

    // Drain any stale bytes from the controller output buffer.
    for _ in 0..32 {
        if inb(STATUS_PORT) & 0x01 == 0 {
            break;
        }
        let _ = inb(DATA_PORT);
    }

    // Read the controller configuration byte.
    send_controller_command(0x20)?;
    let mut config = read_controller_data()?;

    // Enable IRQ1, keep IRQ12 disabled, enable the keyboard clock, disable
    // the second-port clock, and translate keyboard data to set-1 scancodes.
    config |= 1 << 0;
    config &= !(1 << 1);
    config &= !(1 << 4);
    config |= 1 << 5;
    config |= 1 << 6;

    send_controller_command(0x60)?;
    write_controller_data(config)?;

    // Enable the first PS/2 port and keyboard scanning.
    send_controller_command(0xAE)?;
    write_controller_data(0xF4)?;

    let response = read_controller_data()?;
    if response != 0xFA {
        return Err(if response == 0xFE {
            InitError::DeviceRejected
        } else {
            InitError::UnexpectedResponse(response)
        });
    }

    INITIALIZED.store(true, Ordering::Release);
    Ok(())
}

fn push_character(character: u8) -> bool {
    let head = HEAD.load(Ordering::Relaxed);
    let next = head.wrapping_add(1) & QUEUE_MASK;
    let tail = TAIL.load(Ordering::Acquire);

    // Keep one slot empty to distinguish full from empty.
    if next == tail {
        return false;
    }

    QUEUE[head].store(character, Ordering::Relaxed);
    HEAD.store(next, Ordering::Release);
    true
}

/// Returns whether a translated character is waiting in the SPSC queue.
///
/// Callers that use this to prepare a scheduler wait must keep local
/// interrupts disabled until the wait state has been published.
pub fn has_pending_char() -> bool {
    TAIL.load(Ordering::Relaxed) != HEAD.load(Ordering::Acquire)
}

/// Returns whether the PS/2 keyboard was initialized successfully.
pub fn is_initialized() -> bool {
    INITIALIZED.load(Ordering::Acquire)
}

/// Returns the next translated ASCII character, if available.
pub fn pop_char() -> Option<u8> {
    let tail = TAIL.load(Ordering::Relaxed);
    let head = HEAD.load(Ordering::Acquire);

    if tail == head {
        return None;
    }

    let character = QUEUE[tail].load(Ordering::Relaxed);
    TAIL.store(tail.wrapping_add(1) & QUEUE_MASK, Ordering::Release);

    Some(character)
}

fn letter_for_scancode(code: u8) -> Option<u8> {
    match code {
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
    }
}

fn translate_scancode(code: u8, shift: bool, caps: bool) -> Option<u8> {
    if let Some(letter) = letter_for_scancode(code) {
        return Some(if shift ^ caps {
            letter.to_ascii_uppercase()
        } else {
            letter
        });
    }

    let character = match code {
        0x02 => if shift { b'!' } else { b'1' },
        0x03 => if shift { b'@' } else { b'2' },
        0x04 => if shift { b'#' } else { b'3' },
        0x05 => if shift { b'$' } else { b'4' },
        0x06 => if shift { b'%' } else { b'5' },
        0x07 => if shift { b'^' } else { b'6' },
        0x08 => if shift { b'&' } else { b'7' },
        0x09 => if shift { b'*' } else { b'8' },
        0x0A => if shift { b'(' } else { b'9' },
        0x0B => if shift { b')' } else { b'0' },
        0x0C => if shift { b'_' } else { b'-' },
        0x0D => if shift { b'+' } else { b'=' },
        0x0E => 0x08, // Backspace.
        0x0F => b'\t',
        0x1A => if shift { b'{' } else { b'[' },
        0x1B => if shift { b'}' } else { b']' },
        0x1C => b'\n',
        0x27 => if shift { b':' } else { b';' },
        0x28 => if shift { b'"' } else { b'\'' },
        0x29 => if shift { b'~' } else { b'`' },
        0x2B => if shift { b'|' } else { b'\\' },
        0x33 => if shift { b'<' } else { b',' },
        0x34 => if shift { b'>' } else { b'.' },
        0x35 => if shift { b'?' } else { b'/' },
        0x39 => b' ',
        _ => return None,
    };

    Some(character)
}

/// IRQ1 handler body. It reads one controller byte and publishes translated
/// input to the single-producer/single-consumer queue. Returns true only when
/// a character was successfully published.
pub fn handle_interrupt() -> bool {
    if !INITIALIZED.load(Ordering::Acquire) {
        let _ = inb(DATA_PORT);
        return false;
    }

    let scancode = inb(DATA_PORT);

    if scancode == 0xE0 {
        EXTENDED_CODE.store(true, Ordering::Relaxed);
        return false;
    }

    if EXTENDED_CODE.swap(false, Ordering::Relaxed) {
        return false;
    }

    let released = scancode & 0x80 != 0;
    let code = scancode & 0x7F;

    match code {
        0x2A => {
            LEFT_SHIFT.store(!released, Ordering::Relaxed);
            return false;
        }
        0x36 => {
            RIGHT_SHIFT.store(!released, Ordering::Relaxed);
            return false;
        }
        0x3A => {
            if !released {
                let previous = CAPS_LOCK.load(Ordering::Relaxed);
                CAPS_LOCK.store(!previous, Ordering::Relaxed);
            }
            return false;
        }
        _ => {}
    }

    if released {
        return false;
    }

    let shift = LEFT_SHIFT.load(Ordering::Relaxed)
        || RIGHT_SHIFT.load(Ordering::Relaxed);
    let caps = CAPS_LOCK.load(Ordering::Relaxed);

    if let Some(character) = translate_scancode(code, shift, caps) {
        return push_character(character);
    }

    false
}
