use core::{
    arch::asm,
    sync::atomic::{AtomicBool, Ordering},
};

const DATA_PORT: u16 = 0x60;
const STATUS_PORT: u16 = 0x64;
const WAIT_LIMIT: usize = 1_000_000;
const DRAIN_LIMIT: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControllerError {
    Timeout,
    AuxiliaryPortUnavailable,
    UnexpectedResponse(u8),
    DeviceRejected,
}

static AUXILIARY_AVAILABLE: AtomicBool = AtomicBool::new(false);
static TRANSACTION_LOCK: AtomicBool = AtomicBool::new(false);

/// Serializes complete controller/device transactions and preserves the
/// caller's IF state. The kernel is single-CPU; IRQ handlers never acquire it.
struct TransactionGuard {
    restore_interrupts: bool,
}

impl TransactionGuard {
    fn acquire() -> Self {
        let flags: u64;
        unsafe {
            asm!("pushfq", "pop {}", "cli", out(reg) flags);
        }
        while TRANSACTION_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Self {
            restore_interrupts: flags & (1 << 9) != 0,
        }
    }
}

impl Drop for TransactionGuard {
    fn drop(&mut self) {
        TRANSACTION_LOCK.store(false, Ordering::Release);
        if self.restore_interrupts {
            unsafe {
                asm!("sti", options(nomem, nostack));
            }
        }
    }
}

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
    let value = inb(DATA_PORT);
    if status & 0xC0 != 0 {
        return Err(ControllerError::UnexpectedResponse(value));
    }
    Ok((value, status))
}

/// Initializes the shared i8042 transport. Device IRQs remain disabled until
/// the caller has installed the matching PIC or I/O APIC routes.
pub fn initialize() -> Result<bool, ControllerError> {
    let _transaction = TransactionGuard::acquire();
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

    AUXILIARY_AVAILABLE.store(auxiliary_available, Ordering::Release);
    Ok(auxiliary_available)
}

pub fn auxiliary_available() -> bool {
    AUXILIARY_AVAILABLE.load(Ordering::Acquire)
}

pub enum IrqReadResult {
    Byte(u8),
    Empty,
    Corrupt,
}

/// Reads one byte without waiting. The IRQ vector identifies the source port;
/// status is used only for output-buffer and parity/timeout checks.
pub fn read_irq_byte() -> IrqReadResult {
    let status = inb(STATUS_PORT);
    if status & 0x01 == 0 {
        return IrqReadResult::Empty;
    }
    if status & 0xC0 != 0 {
        let _ = inb(DATA_PORT);
        return IrqReadResult::Corrupt;
    }
    // The IRQ vector identifies the source port. Do not rely on status bit 5:
    // some compatible controllers do not implement it consistently.
    IrqReadResult::Byte(inb(DATA_PORT))
}

/// Sends one device command and consumes its ACK/RESEND response under one
/// serialized transaction. Device IRQs are still masked during initialization.
pub fn send_device_command(auxiliary: bool, value: u8) -> Result<(), ControllerError> {
    let _transaction = TransactionGuard::acquire();
    for _ in 0..2 {
        if auxiliary {
            controller_command(0xD4)?;
        }
        controller_data(value)?;
        let (response, status) = read_data()?;
        let from_auxiliary = status & (1 << 5) != 0;
        if from_auxiliary != auxiliary {
            return Err(ControllerError::UnexpectedResponse(response));
        }
        match response {
            0xFA => return Ok(()),
            0xFE => continue,
            other => return Err(ControllerError::UnexpectedResponse(other)),
        }
    }
    Err(ControllerError::DeviceRejected)
}

/// Reads the controller configuration byte without changing device state.
pub fn configuration_byte() -> Result<u8, ControllerError> {
    let _transaction = TransactionGuard::acquire();
    controller_command(0x20)?;
    read_data().map(|(value, _)| value)
}

/// Enables controller-side IRQ generation only after interrupt routes exist.
pub fn enable_irqs(keyboard: bool, mouse: bool) -> Result<(), ControllerError> {
    let _transaction = TransactionGuard::acquire();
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

pub fn enable_auxiliary_port() -> Result<(), ControllerError> {
    let _transaction = TransactionGuard::acquire();
    if !auxiliary_available() {
        return Err(ControllerError::AuxiliaryPortUnavailable);
    }
    controller_command(0xA8)?;
    Ok(())
}
