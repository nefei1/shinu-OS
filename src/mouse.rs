use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::i8042;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseInitError {
    AuxiliaryUnavailable,
    Controller,
    DeviceRejected,
    UnexpectedResponse(u8),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MousePacket {
    pub delta_x: i16,
    pub delta_y: i16,
    pub buttons: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PacketResult {
    Pending,
    Invalid,
    Complete(MousePacket),
    NoChange,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MouseParser {
    bytes: [u8; 3],
    index: u8,
    previous_buttons: u8,
}

impl MouseParser {
    pub fn reset(&mut self) {
        self.index = 0;
    }

    pub fn feed(&mut self, byte: u8) -> PacketResult {
        if self.index == 0 {
            if byte & 0x08 == 0 {
                return PacketResult::Invalid;
            }
            self.bytes[0] = byte;
            self.index = 1;
            return PacketResult::Pending;
        }
        self.bytes[self.index as usize] = byte;
        self.index += 1;
        if self.index < 3 {
            return PacketResult::Pending;
        }
        self.index = 0;

        let first = self.bytes[0];
        let x_overflow = first & 0x40 != 0;
        let y_overflow = first & 0x80 != 0;
        let x = if x_overflow {
            0
        } else {
            signed_delta(self.bytes[1], first & 0x10 != 0)
        };
        let raw_y = if y_overflow {
            0
        } else {
            signed_delta(self.bytes[2], first & 0x20 != 0)
        };
        let buttons = first & 0x07;
        let changed = buttons != self.previous_buttons;
        self.previous_buttons = buttons;
        let delta_y = raw_y.saturating_neg();
        if x == 0 && delta_y == 0 && !changed {
            return PacketResult::NoChange;
        }
        PacketResult::Complete(MousePacket {
            delta_x: x,
            delta_y,
            buttons,
        })
    }
}

fn signed_delta(value: u8, negative: bool) -> i16 {
    if negative {
        i16::from(value) - 256
    } else {
        i16::from(value)
    }
}

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static IRQ_COUNT: AtomicU64 = AtomicU64::new(0);
static BYTE_COUNT: AtomicU64 = AtomicU64::new(0);
static PACKET_COUNT: AtomicU64 = AtomicU64::new(0);
static mut PARSER: MouseParser = MouseParser {
    bytes: [0; 3],
    index: 0,
    previous_buttons: 0,
};

fn command(value: u8) -> Result<(), MouseInitError> {
    i8042::send_device_command(true, value).map_err(|error| match error {
        i8042::ControllerError::DeviceRejected => MouseInitError::DeviceRejected,
        i8042::ControllerError::UnexpectedResponse(value) => {
            MouseInitError::UnexpectedResponse(value)
        }
        _ => MouseInitError::Controller,
    })
}

pub fn initialize() -> Result<(), MouseInitError> {
    INITIALIZED.store(false, Ordering::Release);
    crate::input::set_pointer_available(false);
    IRQ_COUNT.store(0, Ordering::Relaxed);
    BYTE_COUNT.store(0, Ordering::Relaxed);
    PACKET_COUNT.store(0, Ordering::Relaxed);
    if !i8042::auxiliary_available() {
        return Err(MouseInitError::AuxiliaryUnavailable);
    }
    i8042::enable_auxiliary_port().map_err(|_| MouseInitError::Controller)?;
    command(0xF6)?; // Set defaults without starting asynchronous data delivery.
    unsafe {
        PARSER = MouseParser::default();
    }
    INITIALIZED.store(true, Ordering::Release);
    Ok(())
}

pub fn is_initialized() -> bool {
    INITIALIZED.load(Ordering::Acquire)
}

/// Returns bounded IRQ/byte/packet counters for diagnosing input self-test failures.
pub fn diagnostic_counts() -> (u64, u64, u64) {
    (
        IRQ_COUNT.load(Ordering::Acquire),
        BYTE_COUNT.load(Ordering::Acquire),
        PACKET_COUNT.load(Ordering::Acquire),
    )
}

/// Starts asynchronous packet delivery only after an IRQ12 route is active.
pub fn enable_streaming() -> Result<(), MouseInitError> {
    if !is_initialized() {
        return Err(MouseInitError::Controller);
    }
    command(0xF4)?;
    crate::input::set_pointer_available(true);
    Ok(())
}

/// IRQ12 handler body: consume one byte and publish only complete packets.
pub fn handle_interrupt() -> bool {
    if !is_initialized() {
        return false;
    }
    IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
    match i8042::read_irq_byte() {
        i8042::IrqReadResult::Byte(byte) => {
            BYTE_COUNT.fetch_add(1, Ordering::Relaxed);
            let result = unsafe { (&mut *core::ptr::addr_of_mut!(PARSER)).feed(byte) };
            if let PacketResult::Complete(packet) = result {
                PACKET_COUNT.fetch_add(1, Ordering::Relaxed);
                let _ = crate::input::publish_pointer(
                    packet.delta_x, packet.delta_y, packet.buttons,
                );
                return true;
            }
        }
        i8042::IrqReadResult::Corrupt => {
            unsafe {
                (&mut *core::ptr::addr_of_mut!(PARSER)).reset();
            }
            crate::input::reset_pointer_state();
            return true;
        }
        i8042::IrqReadResult::Empty => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_signed_motion_and_buttons() {
        let mut parser = MouseParser::default();
        assert_eq!(parser.feed(0x19), PacketResult::Pending);
        assert_eq!(parser.feed(0xFE), PacketResult::Pending);
        assert_eq!(
            parser.feed(0x03),
            PacketResult::Complete(MousePacket {
                delta_x: -2,
                delta_y: -3,
                buttons: 1,
            })
        );
    }

    #[test]
    fn rejects_unsynchronized_byte_and_handles_overflow() {
        let mut parser = MouseParser::default();
        assert_eq!(parser.feed(0x00), PacketResult::Invalid);
        parser.feed(0xC8);
        parser.feed(0x7F);
        assert_eq!(parser.feed(0x7F), PacketResult::NoChange);
    }

    #[test]
    fn one_axis_overflow_does_not_discard_the_other_axis() {
        let mut parser = MouseParser::default();
        assert_eq!(parser.feed(0x48), PacketResult::Pending);
        assert_eq!(parser.feed(0x7F), PacketResult::Pending);
        assert_eq!(
            parser.feed(0x05),
            PacketResult::Complete(MousePacket {
                delta_x: 0,
                delta_y: -5,
                buttons: 0,
            })
        );
    }

    #[test]
    fn reset_discards_a_partial_packet_before_resynchronizing() {
        let mut parser = MouseParser::default();
        assert_eq!(parser.feed(0x08), PacketResult::Pending);
        assert_eq!(parser.feed(0x01), PacketResult::Pending);
        parser.reset();
        assert_eq!(parser.feed(0x00), PacketResult::Invalid);
        assert_eq!(parser.feed(0x08), PacketResult::Pending);
        assert_eq!(parser.feed(0x02), PacketResult::Pending);
        assert_eq!(
            parser.feed(0x03),
            PacketResult::Complete(MousePacket {
                delta_x: 2,
                delta_y: -3,
                buttons: 0,
            })
        );
    }

    #[test]
    fn button_transition_is_published_without_motion() {
        let mut parser = MouseParser::default();
        assert_eq!(parser.feed(0x08), PacketResult::Pending);
        assert_eq!(parser.feed(0), PacketResult::Pending);
        assert_eq!(parser.feed(0), PacketResult::NoChange);
        assert_eq!(parser.feed(0x09), PacketResult::Pending);
        assert_eq!(parser.feed(0), PacketResult::Pending);
        assert_eq!(
            parser.feed(0),
            PacketResult::Complete(MousePacket {
                delta_x: 0,
                delta_y: 0,
                buttons: 1,
            })
        );
    }
}
