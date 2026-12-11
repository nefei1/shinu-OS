use core::arch::asm;

const DATA_PORT: u16 = 0x60;
const STATUS_PORT: u16 = 0x64;
const WAIT_LIMIT: usize = 1_000_000;
const DRAIN_LIMIT: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControllerError {
    Timeout,
    AuxiliaryPortUnavailable,
    UnexpectedResponse(u8),
}

static mut AUXILIARY_AVAILABLE: bool = false;

#[inline]
fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags));
    }
    value
}

#[inline]
fn outb(port: u16, value: u8) {
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
}

fn wait_input_empty() -> Result<(), ControllerError> {
    for _ in 0..WAIT_LIMIT {
        if inb(STATUS_PORT) & 0x02 == 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(ControllerError::Timeout)
}

fn wait_output_full() -> Result<u8, ControllerError> {
    for _ in 0..WAIT_LIMIT {
        let status = inb(STATUS_PORT);
        if status & 0x01 != 0 {
            return Ok(status);
        }
        core::hint::spin_loop();
    }
    Err(ControllerError::Timeout)
}

fn controller_command(command: u8) -> Result<(), ControllerError> {
    wait_input_empty()?;
    outb(STATUS_PORT, command);
    Ok(())
}

fn controller_data(value: u8) -> Result<(), ControllerError> {
    wait_input_empty()?;
    outb(DATA_PORT, value);
    Ok(())
}

fn read_data() -> Result<(u8, u8), ControllerError> {
    let status = wait_output_full()?;
    Ok((inb(DATA_PORT), status))
}

/// Initializes the shared i8042 transport. Device IRQs remain disabled until
/// the caller has installed the matching PIC or I/O APIC routes.
pub fn initialize() -> Result<bool, ControllerError> {
    controller_command(0xAD)?; // Disable first port.
    controller_command(0xA7)?; // Disable auxiliary port.
    for _ in 0..DRAIN_LIMIT {
        if inb(STATUS_PORT) & 1 == 0 {
            break;
        }
        let _ = inb(DATA_PORT);
    }

    controller_command(0x20)?;
    let (mut config, _) = read_data()?;
    config &= !0x03; // IRQ1 and IRQ12 disabled during setup.
    config &= !(1 << 4); // Enable first-port clock.
    config |= 1 << 5; // Keep auxiliary clock disabled until probed.
    config |= 1 << 6; // Translated set-1 keyboard stream.
    controller_command(0x60)?;
    controller_data(config)?;

    controller_command(0xAE)?; // Enable keyboard port.

    // Probe the auxiliary channel using the standard controller test command.
    let auxiliary_available =
        if controller_command(0xA8).is_ok() && controller_command(0xA9).is_ok() {
            match read_data() {
                Ok((0, _)) => true,
                _ => false,
            }
        } else {
            false
        };

    // Leave the auxiliary clock disabled until the mouse driver starts its
    // own bounded device-command transaction, whether or not the probe passed.
    controller_command(0xA7)?;
    config |= 1 << 5;
    config &= !0x03;
    controller_command(0x60)?;
    controller_data(config)?;

    unsafe {
        AUXILIARY_AVAILABLE = auxiliary_available;
    }
    Ok(auxiliary_available)
}

pub fn auxiliary_available() -> bool {
    unsafe { AUXILIARY_AVAILABLE }
}

/// Sends one byte to the selected device. For the auxiliary channel the
/// controller's 0xD4 prefix selects the second PS/2 port.
pub fn send_device_byte(auxiliary: bool, value: u8) -> Result<(), ControllerError> {
    if auxiliary {
        controller_command(0xD4)?;
    }
    controller_data(value)
}

/// Reads a response and verifies that it originated from the requested port.
pub fn read_device_byte(auxiliary: bool) -> Result<u8, ControllerError> {
    let (value, status) = read_data()?;
    let from_auxiliary = status & (1 << 5) != 0;
    if from_auxiliary != auxiliary {
        return Err(ControllerError::UnexpectedResponse(value));
    }
    Ok(value)
}

/// Enables controller-side IRQ generation only after interrupt routes exist.
pub fn enable_irqs(keyboard: bool, mouse: bool) -> Result<(), ControllerError> {
    controller_command(0x20)?;
    let (mut config, _) = read_data()?;
    if keyboard {
        config |= 1;
    } else {
        config &= !1;
    }
    if mouse && auxiliary_available() {
        config |= 1 << 1;
    } else {
        config &= !(1 << 1);
    }
    controller_command(0x60)?;
    controller_data(config)?;
    Ok(())
}

pub fn disable_irqs() -> Result<(), ControllerError> {
    controller_command(0x20)?;
    let (mut config, _) = read_data()?;
    config &= !0x03;
    controller_command(0x60)?;
    controller_data(config)
}

pub fn enable_auxiliary_port() -> Result<(), ControllerError> {
    if !auxiliary_available() {
        return Err(ControllerError::AuxiliaryPortUnavailable);
    }
    controller_command(0xA8)?;
    Ok(())
}
