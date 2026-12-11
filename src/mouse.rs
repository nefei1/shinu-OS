use core::sync::atomic::{AtomicBool, Ordering};

use crate::i8042;

const WAIT_ACK_RETRIES: usize = 2;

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
        let overflow = first & 0xC0 != 0;
        let x = if overflow {
            0
        } else {
            signed_delta(self.bytes[1], first & 0x10 != 0)
        };
        let raw_y = if overflow {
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
static mut PARSER: MouseParser = MouseParser {
    bytes: [0; 3],
    index: 0,
    previous_buttons: 0,
};

fn command(value: u8) -> Result<(), MouseInitError> {
    for _ in 0..WAIT_ACK_RETRIES {
        i8042::send_device_byte(true, value).map_err(|_| MouseInitError::Controller)?;
        match i8042::read_device_byte(true).map_err(|_| MouseInitError::Controller)? {
            0xFA => return Ok(()),
            0xFE => continue,
            other => return Err(MouseInitError::UnexpectedResponse(other)),
        }
    }
    Err(MouseInitError::DeviceRejected)
}

pub fn initialize() -> Result<(), MouseInitError> {
    INITIALIZED.store(false, Ordering::Release);
    if !i8042::auxiliary_available() {
        return Err(MouseInitError::AuxiliaryUnavailable);
    }
    i8042::enable_auxiliary_port().map_err(|_| MouseInitError::Controller)?;
    command(0xF6)?; // Set defaults.
    command(0xF4)?; // Enable streaming.
    unsafe {
        PARSER = MouseParser::default();
    }
    INITIALIZED.store(true, Ordering::Release);
    Ok(())
}

pub fn is_initialized() -> bool {
    INITIALIZED.load(Ordering::Acquire)
}

/// IRQ12 handler body: consume one byte and publish only complete packets.
pub fn handle_interrupt() {
    let byte: u8;
    unsafe {
        core::arch::asm!("in al, dx", in("dx") 0x60u16, out("al") byte, options(nomem, nostack, preserves_flags));
    }
    if !is_initialized() {
        return;
    }
    let result = unsafe { (&mut *core::ptr::addr_of_mut!(PARSER)).feed(byte) };
    if let PacketResult::Complete(packet) = result {
        crate::input::publish_pointer(packet.delta_x, packet.delta_y, packet.buttons);
    }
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
