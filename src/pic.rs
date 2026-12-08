use core::arch::asm;

use crate::{clock, fpu::FxState, interrupts, keyboard};

#[repr(C)]
pub struct IrqReturn {
    pub stack_pointer: *const u64,
    pub fx_state: *const FxState,
}

const PIC1_COMMAND: u16 = 0x20;
const PIC1_DATA: u16 = 0x21;
const PIC2_COMMAND: u16 = 0xA0;
const PIC2_DATA: u16 = 0xA1;

const PIT_CHANNEL_0: u16 = 0x40;
const PIT_COMMAND: u16 = 0x43;
const PIT_INPUT_HZ: u32 = 1_193_182;
const PIT_TARGET_HZ: u32 = 100;

const PIC_EOI: u8 = 0x20;
const IRQ_BASE: u64 = 32;
const LOCAL_APIC_TIMER_VECTOR: u64 = 34;

#[inline]
fn inb(port: u16) -> u8 {
    let value: u8;

    unsafe {
        asm!(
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
        asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[inline]
fn io_wait() {
    outb(0x80, 0);
}

/// Remaps the legacy 8259 PIC and programs PIT channel 0.
///
/// Only IRQ0 is unmasked. The remaining PIC lines stay masked until their
/// device handlers and acknowledgement paths are installed.
pub fn initialize_timer() {
    interrupts::disable();

    // Mask all lines before changing the vector offsets.
    outb(PIC1_DATA, 0xFF);
    outb(PIC2_DATA, 0xFF);

    // ICW1: begin initialization, cascade mode, ICW4 will follow.
    outb(PIC1_COMMAND, 0x11);
    io_wait();
    outb(PIC2_COMMAND, 0x11);
    io_wait();

    // ICW2: place the IRQ vectors after the CPU exception range.
    outb(PIC1_DATA, IRQ_BASE as u8);
    io_wait();
    outb(PIC2_DATA, (IRQ_BASE + 8) as u8);
    io_wait();

    // ICW3: master has a slave on IRQ2; slave is connected to master's IRQ2.
    outb(PIC1_DATA, 1 << 2);
    io_wait();
    outb(PIC2_DATA, 2);
    io_wait();

    // ICW4: 8086/88 mode.
    outb(PIC1_DATA, 0x01);
    io_wait();
    outb(PIC2_DATA, 0x01);
    io_wait();

    // Unmask only PIT IRQ0. Keep keyboard, cascade, and all slave IRQs masked.
    outb(PIC1_DATA, 0xFE);
    outb(PIC2_DATA, 0xFF);

    let divisor = (PIT_INPUT_HZ / PIT_TARGET_HZ) as u16;
    outb(PIT_COMMAND, 0x36); // Channel 0, lobyte/hibyte, mode 3, binary.
    outb(PIT_CHANNEL_0, (divisor & 0xFF) as u8);
    outb(PIT_CHANNEL_0, (divisor >> 8) as u8);
}

/// Masks both legacy 8259 PICs after I/O APIC routing is enabled.
pub fn mask_all() {
    outb(PIC1_DATA, 0xFF);
    outb(PIC2_DATA, 0xFF);
}

/// Unmasks IRQ1 after the PS/2 controller has been initialized.
pub fn enable_keyboard_irq() {
    let current_mask = inb(PIC1_DATA);
    outb(PIC1_DATA, current_mask & !(1 << 1));
}

fn acknowledge(vector: u64) {
    if (IRQ_BASE + 8..IRQ_BASE + 16).contains(&vector) {
        outb(PIC2_COMMAND, PIC_EOI);
    }

    if (IRQ_BASE..IRQ_BASE + 16).contains(&vector) {
        outb(PIC1_COMMAND, PIC_EOI);
    }
}

fn handle_irq(vector: u64) {
    match vector {
        IRQ_BASE | LOCAL_APIC_TIMER_VECTOR => {
            clock::on_timer_interrupt();
        }
        vector if vector == IRQ_BASE + 1 => {
            keyboard::handle_interrupt();
        }
        _ => {}
    }

    if crate::apic::is_active() {
        crate::apic::end_of_interrupt();
    } else {
        acknowledge(vector);
    }
}

/// Shared entry called by the assembly stubs for IRQ vectors 32–47.
///
/// The 16-byte C return value is returned in RAX/RDX: the selected interrupt
/// frame and the matching FXSAVE image. The assembly epilogue restores both.
#[unsafe(no_mangle)]
pub extern "C" fn shinu_irq_dispatch(frame: *const u64) -> IrqReturn {
    let vector = unsafe { frame.add(15).read_volatile() };
    let saved_fx_state = interrupts::irq_fx_scratch_ptr();

    // The APIC spurious vector is acknowledged by hardware and must not issue EOI.
    if vector == 255 {
        return IrqReturn {
            stack_pointer: frame,
            fx_state: saved_fx_state,
        };
    }

    handle_irq(vector);

    if matches!(vector, IRQ_BASE | LOCAL_APIC_TIMER_VECTOR) {
        let switch = crate::scheduler::on_timer_interrupt(
            frame,
            unsafe { &*saved_fx_state },
        );
        IrqReturn {
            stack_pointer: switch.stack_pointer,
            fx_state: switch.fx_state,
        }
    } else {
        IrqReturn {
            stack_pointer: frame,
            fx_state: saved_fx_state,
        }
    }
}
