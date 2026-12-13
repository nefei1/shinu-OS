use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

static BSP_TIMER_DIAGNOSTIC_EMITTED: AtomicBool = AtomicBool::new(false);
static BSP_TIMER_IRQ_COUNT: AtomicUsize = AtomicUsize::new(0);
static TIMER_LOCK_DIAGNOSTIC_EMITTED: AtomicBool = AtomicBool::new(false);
static TIMER_LOCK_BUSY_COUNT: AtomicUsize = AtomicUsize::new(0);
static TIMER_STATE_TRACE_COUNT: AtomicUsize = AtomicUsize::new(0);

use crate::{clock, fpu::FxState, interrupts, keyboard, mouse};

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
const PIT_CHANNEL_2: u16 = 0x42;
const PIT_COMMAND: u16 = 0x43;
const PIT_SPEAKER_CONTROL: u16 = 0x61;
const PIT_INPUT_HZ: u32 = 1_193_182;
const PIT_MEASUREMENT_TIMEOUT: usize = 50_000_000;
const PIT_TSC_CALIBRATION_DIVISOR: u16 = 11_931;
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

fn tsc_frequency_from_pit_sample(elapsed_cycles: u64, pit_divisor: u16) -> Option<u64> {
    if pit_divisor == 0 {
        return None;
    }

    let scaled_cycles = elapsed_cycles.checked_mul(u64::from(PIT_INPUT_HZ))?;
    let frequency_hz = scaled_cycles / u64::from(pit_divisor);
    (1_000_000..=10_000_000_000)
        .contains(&frequency_hz)
        .then_some(frequency_hz)
}

/// Exercises PIT-based TSC calibration math without accessing PIT hardware.
pub fn clock_calibration_math_self_test() -> bool {
    let nominal_frequency = tsc_frequency_from_pit_sample(20_000_000, PIT_TSC_CALIBRATION_DIVISOR);

    nominal_frequency.is_some_and(|frequency| (1_990_000_000..=2_010_000_000).contains(&frequency))
        && tsc_frequency_from_pit_sample(1, 0).is_none()
        && tsc_frequency_from_pit_sample(u64::MAX, 1).is_none()
        && tsc_frequency_from_pit_sample(1, PIT_TSC_CALIBRATION_DIVISOR).is_none()
}

/// Measures a counter across a one-shot PIT channel-2 interval.
/// The speaker-control byte is restored before returning on every path.
fn measure_pit_channel_2(
    divisor: u16,
    mut sample_counter: impl FnMut() -> u64,
) -> Option<(u64, u64)> {
    if divisor == 0 {
        return None;
    }

    let original_speaker_control = inb(PIT_SPEAKER_CONTROL);
    outb(PIT_SPEAKER_CONTROL, original_speaker_control & !0x01);
    outb(PIT_COMMAND, 0xB0); // Channel 2, lobyte/hibyte, mode 0, binary.
    outb(PIT_CHANNEL_2, divisor as u8);
    outb(PIT_CHANNEL_2, (divisor >> 8) as u8);
    outb(
        PIT_SPEAKER_CONTROL,
        (original_speaker_control & !0x02) | 0x01,
    );

    let start = sample_counter();
    let mut saw_low = false;
    for _ in 0..PIT_MEASUREMENT_TIMEOUT {
        if inb(PIT_SPEAKER_CONTROL) & (1 << 5) == 0 {
            saw_low = true;
            break;
        }
    }

    let mut saw_high = false;
    if saw_low {
        for _ in 0..PIT_MEASUREMENT_TIMEOUT {
            if inb(PIT_SPEAKER_CONTROL) & (1 << 5) != 0 {
                saw_high = true;
                break;
            }
        }
    }

    let end = sample_counter();
    outb(PIT_SPEAKER_CONTROL, original_speaker_control);

    if saw_low && saw_high {
        Some((start, end))
    } else {
        None
    }
}

/// Calibrates invariant TSC against PIT channel 2 when CPUID leaf 0x15 does
/// not provide a complete frequency ratio. Returns None if the PIT times out
/// or the measured frequency falls outside the supported sanity range.
pub fn calibrate_tsc_frequency() -> Option<u64> {
    let (start, end) = measure_pit_channel_2(PIT_TSC_CALIBRATION_DIVISOR, clock::read_tsc)?;
    let elapsed_cycles = end.wrapping_sub(start);
    tsc_frequency_from_pit_sample(elapsed_cycles, PIT_TSC_CALIBRATION_DIVISOR)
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

/// Unmasks the auxiliary PS/2 line and the master cascade only after a mouse
/// handler and its event queue are ready.
pub fn enable_mouse_irq() {
    let slave_mask = inb(PIC2_DATA);
    outb(PIC2_DATA, slave_mask & !(1 << 4));
    let master_mask = inb(PIC1_DATA);
    outb(PIC1_DATA, master_mask & !(1 << 2));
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
        IRQ_BASE => {
            // Only the BSP's PIT/PIC clock source advances global time.
            clock::on_timer_interrupt();
        }
        LOCAL_APIC_TIMER_VECTOR => {
            let cpu = crate::smp::current_cpu_index().unwrap_or(usize::MAX);
            if cpu == 0 {
                clock::on_timer_interrupt();
                let tick = BSP_TIMER_IRQ_COUNT.fetch_add(1, Ordering::AcqRel) + 1;
                if tick <= 8 {
                    crate::serial_write_irq_safe(b"SHINU_BSP_TIMER_TICK=");
                    crate::serial_write_u64_irq_safe(tick as u64);
                    crate::serial_write_irq_safe(b"\\r\\n");
                }
                if !BSP_TIMER_DIAGNOSTIC_EMITTED.swap(true, Ordering::AcqRel) {
                    crate::serial_write_irq_safe(b"SHINU_BSP_TIMER_IRQ=1\\r\\n");
                }
            } else if !BSP_TIMER_DIAGNOSTIC_EMITTED.swap(true, Ordering::AcqRel) {
                crate::serial_write_irq_safe(b"SHINU_NON_BSP_TIMER_IRQ=1\\r\\n");
                crate::serial_write_u64_irq_safe(cpu as u64);
                crate::serial_write_irq_safe(b"\\r\\n");
            }
        }
        vector if vector == IRQ_BASE + 1 => {
            if keyboard::handle_interrupt() {
                crate::scheduler::notify_input_ready();
            }
        }
        vector if vector == IRQ_BASE + 12 => {
            mouse::handle_interrupt();
        }
        vector if vector == u64::from(interrupts::MOUSE_VECTOR) => {
            mouse::handle_interrupt();
        }
        vector if vector == u64::from(interrupts::VIRTIO_BLOCK_VECTOR) => {
            crate::virtio_blk::handle_completion_interrupt();
        }
        vector if vector == u64::from(interrupts::IPI_VECTOR) => {
            crate::smp::handle_ipi();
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

    // Software syscalls are process context, not hardware IRQ dispatch.
    if vector == u64::from(interrupts::SYSCALL_VECTOR) {
        crate::syscall::dispatch(frame);
        return IrqReturn {
            stack_pointer: frame,
            fx_state: saved_fx_state,
        };
    }

    let _interrupt_context = interrupts::InterruptContextGuard::new();

    // The APIC spurious vector is acknowledged by hardware and must not issue EOI.
    if vector == 255 {
        return IrqReturn {
            stack_pointer: frame,
            fx_state: saved_fx_state,
        };
    }

    handle_irq(vector);
    if vector == LOCAL_APIC_TIMER_VECTOR && !TIMER_LOCK_DIAGNOSTIC_EMITTED.load(Ordering::Acquire) {
        crate::serial_write_irq_safe(b"SHINU_TIMER_DISPATCH_VECTOR=34\\r\\n");
    }

    let scheduler_interrupt = vector == IRQ_BASE
        || vector == LOCAL_APIC_TIMER_VECTOR
        || (vector == u64::from(interrupts::IPI_VECTOR) && crate::smp::take_reschedule_pending());
    if scheduler_interrupt {
        if let Some(kernel_lock) = crate::kernel_lock::try_acquire_irq() {
            let trace = TIMER_STATE_TRACE_COUNT.fetch_add(1, Ordering::AcqRel);
            if trace < 16 {
                crate::serial_write_irq_safe(b"SHINU_TIMER_STATE preempt=");
                crate::serial_write_u64_irq_safe(crate::scheduler::preemption_disable_depth() as u64);
                crate::serial_write_irq_safe(b"\\r\\n");
            }
            if !TIMER_LOCK_DIAGNOSTIC_EMITTED.swap(true, Ordering::AcqRel) {
                crate::serial_write_irq_safe(b"SHINU_TIMER_KERNEL_LOCK=ACQUIRED\\r\\n");
                crate::serial_write_irq_safe(b"SHINU_TIMER_SCHEDULER_ONLINE=");
                crate::serial_write_u64_irq_safe(crate::smp::scheduler_online(
                    crate::smp::current_cpu_index().unwrap_or(0),
                ) as u64);
                crate::serial_write_irq_safe(b"\\r\\n");
            }
            let switch = crate::scheduler::on_timer_interrupt(frame, unsafe { &*saved_fx_state });
            // Release before the assembly epilogue switches to another task.
            drop(kernel_lock);
            IrqReturn {
                stack_pointer: switch.stack_pointer,
                fx_state: switch.fx_state,
            }
        } else {
            let busy_count = TIMER_LOCK_BUSY_COUNT.fetch_add(1, Ordering::AcqRel);
            if busy_count < 16 {
                crate::serial_write_irq_safe(b"SHINU_TIMER_LOCK_BUSY owner=");
                crate::serial_write_u64_irq_safe(crate::kernel_lock::diagnostic_owner() as u64);
                crate::serial_write_irq_safe(b" preempt=");
                crate::serial_write_u64_irq_safe(crate::scheduler::preemption_disable_depth() as u64);
                crate::serial_write_irq_safe(b"\\r\\n");
            }
            if !TIMER_LOCK_DIAGNOSTIC_EMITTED.swap(true, Ordering::AcqRel) {
                crate::serial_write_irq_safe(b"SHINU_TIMER_KERNEL_LOCK=BUSY\\r\\n");
            }
            crate::smp::mark_current_reschedule_pending();
            IrqReturn {
                stack_pointer: frame,
                fx_state: saved_fx_state,
            }
        }
    } else {
        IrqReturn {
            stack_pointer: frame,
            fx_state: saved_fx_state,
        }
    }
}
