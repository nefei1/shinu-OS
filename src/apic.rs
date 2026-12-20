use core::{
    arch::asm,
    mem,
    sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, compiler_fence},
};

use crate::{
    acpi::{AcpiInfo, IoApicInfo},
    interrupts,
    paging::{MappedRange, MappingWindow},
};

const IA32_APIC_BASE_MSR: u32 = 0x1B;
const APIC_BASE_ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const APIC_GLOBAL_ENABLE: u64 = 1 << 11;
const APIC_X2APIC_ENABLE: u64 = 1 << 10;
const LOCAL_APIC_ID: usize = 0x020;
const LOCAL_APIC_VERSION: usize = 0x030;
const IO_APIC_REGISTER_SELECT: usize = 0x000;
const IO_APIC_REGISTER_WINDOW: usize = 0x010;
const IO_APIC_ID_REGISTER: u8 = 0x00;
const IO_APIC_VERSION_REGISTER: u8 = 0x01;
const IO_APIC_REDIR_BASE: u8 = 0x10;
const IO_APIC_MASKED: u32 = 1 << 16;
const IO_APIC_ACTIVE_LOW: u32 = 1 << 13;
const IO_APIC_LEVEL_TRIGGERED: u32 = 1 << 15;
const LOCAL_APIC_TASK_PRIORITY: usize = 0x080;
const LOCAL_APIC_EOI: usize = 0x0B0;
const LOCAL_APIC_SPURIOUS_VECTOR: usize = 0x0F0;
const LOCAL_APIC_LVT_TIMER: usize = 0x320;
const LOCAL_APIC_TIMER_INITIAL_COUNT: usize = 0x380;
const LOCAL_APIC_TIMER_CURRENT_COUNT: usize = 0x390;
const LOCAL_APIC_ICR_LOW: usize = 0x300;
const LOCAL_APIC_ICR_HIGH: usize = 0x310;
const LOCAL_APIC_ICR_DELIVERY_PENDING: u32 = 1 << 12;
const LOCAL_APIC_ICR_LEVEL_ASSERT: u32 = 1 << 14;
const IPI_DELIVERY_TIMEOUT: usize = 100_000_000;
const LOCAL_APIC_TIMER_DIVIDE_CONFIG: usize = 0x3E0;
const LOCAL_APIC_LVT_LINT0: usize = 0x350;
const LOCAL_APIC_LVT_LINT1: usize = 0x360;
const LOCAL_APIC_LVT_THERMAL: usize = 0x330;
const LOCAL_APIC_LVT_PERFORMANCE: usize = 0x340;
const LOCAL_APIC_LVT_ERROR: usize = 0x370;
const LOCAL_APIC_LVT_CMCI: usize = 0x2F0;
const LOCAL_APIC_LVT_MASKED: u32 = 1 << 16;
const LOCAL_APIC_LVT_DELIVERY_MODE_MASK: u32 = 7 << 8;
const LOCAL_APIC_LVT_DELIVERY_EXTINT: u32 = 7 << 8;
const LOCAL_APIC_LVT_TIMER_PERIODIC: u32 = 1 << 17;
const LOCAL_APIC_LVT_DELIVERY_NMI: u32 = 4 << 8;
const LOCAL_APIC_LVT_NMI_CONFIG_MASK: u32 =
    LOCAL_APIC_LVT_MASKED | (1 << 15) | (1 << 13) | (7 << 8);
const SPURIOUS_VECTOR: u32 = 0xFF;
const LOCAL_APIC_TIMER_VECTOR: u8 = 34;
const KEYBOARD_VECTOR: u8 = 33;
const PIT_CHANNEL_2: u16 = 0x42;
const PIT_COMMAND: u16 = 0x43;
const PIT_SPEAKER_CONTROL: u16 = 0x61;
const PIT_INPUT_HZ: u32 = 1_193_182;
const PIT_CALIBRATION_HZ: u32 = 100;
const PIT_CALIBRATION_TIMEOUT: usize = 50_000_000;
const LOCAL_APIC_TIMER_DIVIDE_BY_16: u32 = 0x3;
const MAX_IO_APICS: usize = 8;
const MAX_IO_APIC_REDIRECTIONS: u16 = 120;

static APIC_ACTIVE: AtomicBool = AtomicBool::new(false);
static LEGACY_PIC_VIRTUAL_WIRE: AtomicBool = AtomicBool::new(false);
static BSP_LOCAL_TIMER_INITIAL_COUNT: AtomicU32 = AtomicU32::new(0);
static LOCAL_APIC_MMIO: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy)]
pub struct LocalApicPowerState {
    timer_lvt: u32,
    timer_divide: u32,
    timer_initial_count: u32,
    lint0: u32,
    lint1: u32,
    thermal: u32,
    performance: u32,
    error: u32,
    cmci: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApicError {
    PagingUnavailable,
    LocalApicDisabled,
    X2ApicModeUnsupported,
    LocalApicAddressMismatch,
    InvalidLocalApicVersion,
    InvalidIoApicId,
    IoApicIdMismatch,
    InvalidIoApicVersion,
    TooManyIoApics,
    InvalidRedirectionCount,
    OverlappingGsiRanges,
    MissingInterruptRoute,
    AmbiguousInterruptRoute,
    ConflictingInterruptRoutes,
    InvalidInterruptFlags,
    UnsupportedIoApicNmiSource,
    UnsupportedX2ApicNmi,
    ProcessorIdentityMissing,
    LocalApicTimerCalibrationFailed,
    LocalApicIdMismatch,
    InvalidIpiVector,
    IpiDeliveryTimeout,
    AlreadyInitialized,
    LegacyPicTransitionFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IoApicProbeInfo {
    pub firmware_id: u8,
    pub hardware_id: u8,
    pub version: u8,
    pub redirection_entries: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProbeSummary {
    pub local_apic_id: u8,
    pub local_apic_version: u8,
    pub local_apic_max_lvt: u8,
    pub io_apic_count: u8,
    pub io_apics: [Option<IoApicProbeInfo>; MAX_IO_APICS],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RouteSummary {
    pub local_timer_initial_count: u32,
    pub keyboard_gsi: Option<u32>,
    pub mouse_gsi: Option<u32>,
    pub local_nmi_lint_mask: u8,
}

#[derive(Clone, Copy)]
struct MappedIoApic {
    base: *mut u8,
    gsi_base: u32,
    redirection_entries: u16,
}

#[derive(Clone, Copy)]
struct InterruptRoute {
    io_apic_index: usize,
    pin: u16,
    gsi: u32,
    redirection_low: u32,
}

fn read_msr(index: u32) -> u64 {
    let low: u32;
    let high: u32;

    unsafe {
        asm!(
            "rdmsr",
            in("ecx") index,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }

    ((high as u64) << 32) | low as u64
}

fn write_msr(index: u32, value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;

    unsafe {
        asm!(
            "wrmsr",
            in("ecx") index,
            in("eax") low,
            in("edx") high,
            options(nostack, preserves_flags),
        );
    }
}

fn read_local_register(base: *const u8, offset: usize) -> u32 {
    unsafe { base.add(offset).cast::<u32>().read_volatile() }
}

fn read_io_register(base: *mut u8, register: u8) -> u32 {
    unsafe {
        base.add(IO_APIC_REGISTER_SELECT)
            .cast::<u32>()
            .write_volatile(register as u32);
    }
    compiler_fence(Ordering::SeqCst);

    let value = unsafe {
        base.add(IO_APIC_REGISTER_WINDOW)
            .cast::<u32>()
            .read_volatile()
    };
    compiler_fence(Ordering::SeqCst);
    value
}

fn write_io_register(base: *mut u8, register: u8, value: u32) {
    unsafe {
        base.add(IO_APIC_REGISTER_SELECT)
            .cast::<u32>()
            .write_volatile(register as u32);
    }
    compiler_fence(Ordering::SeqCst);

    unsafe {
        base.add(IO_APIC_REGISTER_WINDOW)
            .cast::<u32>()
            .write_volatile(value);
    }
    compiler_fence(Ordering::SeqCst);

    // A readback flushes the posted MMIO write before the next register select.
    let _ = read_io_register(base, register);
}

fn write_local_register(base: *mut u8, offset: usize, value: u32) {
    unsafe {
        base.add(offset).cast::<u32>().write_volatile(value);
    }
}

#[inline]
fn read_port(port: u16) -> u8 {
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
fn write_port(port: u16, value: u8) {
    unsafe {
        asm!(
            "out dx, al",
            in("dx") port,
            in("al") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Measures the Local APIC countdown across one 10 ms PIT channel-2 interval.
/// The timer remains masked throughout calibration and is stopped on exit.
fn calibrate_local_apic_timer(base: *mut u8) -> Result<u32, ApicError> {
    let original_speaker_control = read_port(PIT_SPEAKER_CONTROL);
    let pit_divisor = (PIT_INPUT_HZ / PIT_CALIBRATION_HZ) as u16;

    write_local_register(
        base,
        LOCAL_APIC_TIMER_DIVIDE_CONFIG,
        LOCAL_APIC_TIMER_DIVIDE_BY_16,
    );
    write_local_register(
        base,
        LOCAL_APIC_LVT_TIMER,
        LOCAL_APIC_LVT_MASKED | LOCAL_APIC_TIMER_VECTOR as u32,
    );
    write_local_register(base, LOCAL_APIC_TIMER_INITIAL_COUNT, u32::MAX);

    // Hold channel 2's gate low while its one-shot count is programmed.
    write_port(PIT_SPEAKER_CONTROL, original_speaker_control & !0x01);
    write_port(PIT_COMMAND, 0xB0); // Channel 2, lobyte/hibyte, mode 0, binary.
    write_port(PIT_CHANNEL_2, pit_divisor as u8);
    write_port(PIT_CHANNEL_2, (pit_divisor >> 8) as u8);
    write_port(
        PIT_SPEAKER_CONTROL,
        (original_speaker_control & !0x02) | 0x01,
    );

    let mut saw_low = false;
    for _ in 0..PIT_CALIBRATION_TIMEOUT {
        if read_port(PIT_SPEAKER_CONTROL) & (1 << 5) == 0 {
            saw_low = true;
            break;
        }
    }

    let mut saw_high = false;
    if saw_low {
        for _ in 0..PIT_CALIBRATION_TIMEOUT {
            if read_port(PIT_SPEAKER_CONTROL) & (1 << 5) != 0 {
                saw_high = true;
                break;
            }
        }
    }

    let remaining = read_local_register(base, LOCAL_APIC_TIMER_CURRENT_COUNT);
    write_port(PIT_SPEAKER_CONTROL, original_speaker_control);
    write_local_register(base, LOCAL_APIC_TIMER_INITIAL_COUNT, 0);

    if !saw_low || !saw_high {
        return Err(ApicError::LocalApicTimerCalibrationFailed);
    }

    let elapsed = u32::MAX.saturating_sub(remaining);
    if !(1_000..=u32::MAX / 2).contains(&elapsed) {
        return Err(ApicError::LocalApicTimerCalibrationFailed);
    }

    Ok(elapsed)
}

fn probe_io_apic(info: &IoApicInfo) -> Result<IoApicProbeInfo, ApicError> {
    if info.id > 0x0F {
        return Err(ApicError::InvalidIoApicId);
    }

    let window = MappingWindow::new().map_err(|_| ApicError::PagingUnavailable)?;
    let mapping = window
        .map_uncached(info.physical_address as u64, 4096)
        .map_err(|_| ApicError::PagingUnavailable)?;
    let base = mapping.as_ptr() as *mut u8;

    let id_register = read_io_register(base, IO_APIC_ID_REGISTER);
    let hardware_id = ((id_register >> 24) & 0x0F) as u8;
    if hardware_id != info.id {
        return Err(ApicError::IoApicIdMismatch);
    }

    let version_register = read_io_register(base, IO_APIC_VERSION_REGISTER);
    let version = (version_register & 0xFF) as u8;
    if version == 0 {
        return Err(ApicError::InvalidIoApicVersion);
    }

    let max_redirection_entry = ((version_register >> 16) & 0xFF) as u16;
    let redirection_entries = max_redirection_entry + 1;
    if redirection_entries == 0 || redirection_entries > MAX_IO_APIC_REDIRECTIONS {
        return Err(ApicError::InvalidRedirectionCount);
    }

    Ok(IoApicProbeInfo {
        firmware_id: info.id,
        hardware_id,
        version,
        redirection_entries,
    })
}

/// Reads the firmware-described APIC register windows without enabling or
/// reconfiguring either interrupt controller. Interrupt delivery therefore
/// remains on the existing PIC/PIT path until the full routing layer is ready.
pub fn probe(info: &AcpiInfo) -> Result<ProbeSummary, ApicError> {
    let apic_base = read_msr(IA32_APIC_BASE_MSR);

    if apic_base & APIC_GLOBAL_ENABLE == 0 {
        return Err(ApicError::LocalApicDisabled);
    }
    if apic_base & APIC_X2APIC_ENABLE != 0 {
        return Err(ApicError::X2ApicModeUnsupported);
    }

    let hardware_base = apic_base & APIC_BASE_ADDRESS_MASK;
    if hardware_base != info.local_apic_address {
        return Err(ApicError::LocalApicAddressMismatch);
    }

    let local_window = MappingWindow::new().map_err(|_| ApicError::PagingUnavailable)?;
    let local_mapping = local_window
        .map_uncached(info.local_apic_address, 4096)
        .map_err(|_| ApicError::PagingUnavailable)?;
    let local_base = local_mapping.as_ptr();

    let local_id = read_local_register(local_base, LOCAL_APIC_ID);
    let local_version_register = read_local_register(local_base, LOCAL_APIC_VERSION);
    let local_version = (local_version_register & 0xFF) as u8;
    let local_max_lvt = ((local_version_register >> 16) & 0xFF) as u8;

    if local_version == 0 || local_max_lvt < 2 {
        return Err(ApicError::InvalidLocalApicVersion);
    }

    let mut summary = ProbeSummary {
        local_apic_id: (local_id >> 24) as u8,
        local_apic_version: local_version,
        local_apic_max_lvt: local_max_lvt,
        io_apic_count: 0,
        io_apics: [None; MAX_IO_APICS],
    };

    for io_apic in info.io_apics.iter().flatten() {
        if summary.io_apic_count as usize == MAX_IO_APICS {
            return Err(ApicError::TooManyIoApics);
        }

        let probe = probe_io_apic(io_apic)?;
        summary.io_apics[summary.io_apic_count as usize] = Some(probe);
        summary.io_apic_count += 1;
    }

    if summary.io_apic_count != info.io_apic_count {
        return Err(ApicError::TooManyIoApics);
    }

    Ok(summary)
}

/// Resolves an ISA IRQ through its ACPI Interrupt Source Override and the
/// probed I/O APIC GSI ranges. Conforming ISA wiring is active-high/edge.
fn resolve_isa_route(
    info: &AcpiInfo,
    io_apics: &[MappedIoApic; MAX_IO_APICS],
    io_apic_count: usize,
    irq: u8,
    vector: u8,
) -> Result<InterruptRoute, ApicError> {
    let override_info = info.interrupt_overrides[irq as usize];
    let (gsi, flags) = override_info
        .map(|entry| (entry.global_irq, entry.flags))
        .unwrap_or((irq as u32, 0));

    let polarity = flags & 0x3;
    let trigger = (flags >> 2) & 0x3;
    let active_low = match polarity {
        0 | 1 => false,
        3 => true,
        _ => return Err(ApicError::InvalidInterruptFlags),
    };
    let level_triggered = match trigger {
        0 | 1 => false,
        3 => true,
        _ => return Err(ApicError::InvalidInterruptFlags),
    };

    let mut matched = None;
    for (index, io_apic) in io_apics.iter().take(io_apic_count).enumerate() {
        let end = io_apic
            .gsi_base
            .checked_add(io_apic.redirection_entries as u32)
            .ok_or(ApicError::InvalidRedirectionCount)?;

        if gsi >= io_apic.gsi_base && gsi < end {
            if matched.is_some() {
                return Err(ApicError::AmbiguousInterruptRoute);
            }

            let mut redirection_low = vector as u32;
            if active_low {
                redirection_low |= IO_APIC_ACTIVE_LOW;
            }
            if level_triggered {
                redirection_low |= IO_APIC_LEVEL_TRIGGERED;
            }

            matched = Some(InterruptRoute {
                io_apic_index: index,
                pin: (gsi - io_apic.gsi_base) as u16,
                gsi,
                redirection_low,
            });
        }
    }

    matched.ok_or(ApicError::MissingInterruptRoute)
}

/// Resolves MADT Local APIC NMI records for the current processor.
///
/// A conforming Local APIC LINT input uses active-high, edge-triggered
/// signalling. Type 4 records target an ACPI processor UID or all processors
/// (UID 0xFF). Type 10 requires x2APIC and is not supported by this driver.
fn resolve_local_apic_nmis(
    info: &AcpiInfo,
    local_apic_id: u8,
) -> Result<[Option<u32>; 2], ApicError> {
    let nmis = &info.local_apic_nmis[..info.local_apic_nmi_count as usize];

    if nmis.iter().flatten().any(|entry| entry.x2apic) {
        return Err(ApicError::UnsupportedX2ApicNmi);
    }

    let current_uid = info
        .processor_apics
        .iter()
        .take(info.processor_apic_count as usize)
        .flatten()
        .find(|processor| processor.apic_id == local_apic_id && processor.flags & 0x3 != 0)
        .map(|processor| processor.processor_uid);

    if current_uid.is_none()
        && nmis
            .iter()
            .flatten()
            .any(|entry| entry.processor_uid != 0xFF)
    {
        return Err(ApicError::ProcessorIdentityMissing);
    }

    let mut lint_config = [None; 2];

    for nmi in nmis.iter().flatten() {
        let applies_to_processor =
            nmi.processor_uid == 0xFF || current_uid == Some(nmi.processor_uid as u8);
        if !applies_to_processor {
            continue;
        }

        let polarity = nmi.flags & 0x3;
        let trigger = (nmi.flags >> 2) & 0x3;

        let mut value = LOCAL_APIC_LVT_DELIVERY_NMI;
        match polarity {
            0 | 1 => {}
            3 => value |= 1 << 13,
            _ => return Err(ApicError::InvalidInterruptFlags),
        }
        match trigger {
            0 | 1 => {}
            3 => value |= 1 << 15,
            _ => return Err(ApicError::InvalidInterruptFlags),
        }

        let slot = &mut lint_config[nmi.lint as usize];
        if slot.replace(value).is_some() {
            return Err(ApicError::ConflictingInterruptRoutes);
        }
    }

    Ok(lint_config)
}

/// Returns whether LINT0 is available for the 8259 ExtINT virtual-wire route.
pub fn supports_legacy_pic_virtual_wire(info: &AcpiInfo, local_apic_id: u8) -> bool {
    info.nmi_source_count == 0
        && matches!(
            resolve_local_apic_nmis(info, local_apic_id),
            Ok(config) if config[0].is_none()
        )
}

/// Initializes xAPIC interrupt delivery while retaining the legacy PIC as a
/// fallback. I/O APIC NMI Source entries are detected before any I/O APIC
/// register is changed; until those routes are implemented, the firmware's
/// NMI routing is preserved and the legacy PIC/PIT path remains active.
pub fn initialize(
    info: &AcpiInfo,
    probe: &ProbeSummary,
    keyboard_ready: bool,
    mouse_ready: bool,
) -> Result<RouteSummary, ApicError> {
    if APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::AlreadyInitialized);
    }

    // The current driver does not own I/O APIC NMI Source routes. Reject
    // activation before writing any I/O APIC register so firmware-configured
    // non-maskable inputs are not accidentally masked by the blanket setup.
    if info.nmi_source_count != 0 {
        return Err(ApicError::UnsupportedIoApicNmiSource);
    }

    interrupts::disable();

    let io_apic_count = info.io_apic_count as usize;
    if io_apic_count == 0
        || io_apic_count > MAX_IO_APICS
        || probe.io_apic_count as usize != io_apic_count
    {
        return Err(ApicError::TooManyIoApics);
    }

    let mut mapped_io_apics = [MappedIoApic {
        base: core::ptr::null_mut(),
        gsi_base: 0,
        redirection_entries: 0,
    }; MAX_IO_APICS];

    // Validate the full GSI topology before touching any redirection entry.
    for index in 0..io_apic_count {
        let firmware = info.io_apics[index].ok_or(ApicError::TooManyIoApics)?;
        let hardware = probe.io_apics[index].ok_or(ApicError::TooManyIoApics)?;

        if firmware.id != hardware.firmware_id
            || hardware.hardware_id != firmware.id
            || hardware.redirection_entries == 0
            || hardware.redirection_entries > MAX_IO_APIC_REDIRECTIONS
        {
            return Err(ApicError::IoApicIdMismatch);
        }

        let end = firmware
            .global_irq_base
            .checked_add(hardware.redirection_entries as u32)
            .ok_or(ApicError::InvalidRedirectionCount)?;

        for previous in 0..index {
            let previous_info = info.io_apics[previous].ok_or(ApicError::TooManyIoApics)?;
            let previous_end = previous_info
                .global_irq_base
                .checked_add(mapped_io_apics[previous].redirection_entries as u32)
                .ok_or(ApicError::InvalidRedirectionCount)?;

            if firmware.global_irq_base < previous_end && previous_info.global_irq_base < end {
                return Err(ApicError::OverlappingGsiRanges);
            }
        }

        mapped_io_apics[index].gsi_base = firmware.global_irq_base;
        mapped_io_apics[index].redirection_entries = hardware.redirection_entries;
    }

    let keyboard_route = if keyboard_ready {
        Some(resolve_isa_route(
            info,
            &mapped_io_apics,
            io_apic_count,
            1,
            KEYBOARD_VECTOR,
        )?)
    } else {
        None
    };

    // Mouse support is optional: an absent IRQ12 override or uncovered GSI
    // must not disable otherwise valid keyboard/timer APIC routing.
    let mouse_route = if mouse_ready {
        match resolve_isa_route(
            info,
            &mapped_io_apics,
            io_apic_count,
            12,
            interrupts::MOUSE_VECTOR,
        ) {
            Ok(route) if keyboard_route.is_some_and(|keyboard| keyboard.gsi == route.gsi) => None,
            Ok(route) => Some(route),
            Err(_) => None,
        }
    } else {
        None
    };

    // Create uncached device mappings and keep their guards alive for setup.
    let mut io_mappings: [Option<MappedRange>; MAX_IO_APICS] = core::array::from_fn(|_| None);

    for index in 0..io_apic_count {
        let firmware = info.io_apics[index].ok_or(ApicError::TooManyIoApics)?;
        let window = MappingWindow::new().map_err(|_| ApicError::PagingUnavailable)?;
        let mapping = window
            .map_uncached(firmware.physical_address as u64, 4096)
            .map_err(|_| ApicError::PagingUnavailable)?;
        mapped_io_apics[index].base = mapping.as_ptr() as *mut u8;
        io_mappings[index] = Some(mapping);
    }

    let local_window = MappingWindow::new().map_err(|_| ApicError::PagingUnavailable)?;
    let local_mapping = local_window
        .map_uncached(info.local_apic_address, 4096)
        .map_err(|_| ApicError::PagingUnavailable)?;
    let local_base = local_mapping.as_ptr() as *mut u8;

    let apic_base = read_msr(IA32_APIC_BASE_MSR);
    if apic_base & APIC_GLOBAL_ENABLE == 0
        || apic_base & APIC_X2APIC_ENABLE != 0
        || apic_base & APIC_BASE_ADDRESS_MASK != info.local_apic_address
    {
        return Err(ApicError::LocalApicAddressMismatch);
    }

    let local_version = read_local_register(local_base, LOCAL_APIC_VERSION);
    let local_max_lvt = ((local_version >> 16) & 0xFF) as u8;
    let local_id = (read_local_register(local_base, LOCAL_APIC_ID) >> 24) as u8;
    if local_id != probe.local_apic_id
        || (local_version & 0xFF) as u8 != probe.local_apic_version
        || local_max_lvt != probe.local_apic_max_lvt
    {
        return Err(ApicError::InvalidLocalApicVersion);
    }

    let local_nmi_config = resolve_local_apic_nmis(info, local_id)?;
    let local_timer_initial_count = calibrate_local_apic_timer(local_base)?;
    BSP_LOCAL_TIMER_INITIAL_COUNT.store(local_timer_initial_count, Ordering::Release);

    // Mask every I/O APIC input before installing any active route.
    for io_apic in mapped_io_apics.iter().take(io_apic_count) {
        for pin in 0..io_apic.redirection_entries {
            let low_register = IO_APIC_REDIR_BASE + (pin as u8 * 2);
            let high_register = low_register + 1;
            write_io_register(io_apic.base, high_register, 0);
            write_io_register(io_apic.base, low_register, IO_APIC_MASKED);
        }
    }

    // Both PS/2 input IRQs target this BSP APIC ID. Their per-device queues
    // are SPSC; delivering either IRQ to an AP would violate that contract.
    let destination = crate::input::bsp_irq_destination(local_id);
    if let Some(route) = keyboard_route {
        let io_apic = mapped_io_apics[route.io_apic_index];
        let low_register = IO_APIC_REDIR_BASE + (route.pin as u8 * 2);
        let high_register = low_register + 1;
        write_io_register(io_apic.base, high_register, destination);
        write_io_register(
            io_apic.base,
            low_register,
            route.redirection_low | IO_APIC_MASKED,
        );

        let observed_high = read_io_register(io_apic.base, high_register);
        let observed_low = read_io_register(io_apic.base, low_register);
        if observed_high != destination
            || observed_low & 0x1FFFF != (route.redirection_low | IO_APIC_MASKED) & 0x1FFFF
        {
            return Err(ApicError::InvalidIoApicVersion);
        }
    }
    if let Some(route) = mouse_route {
        let io_apic = mapped_io_apics[route.io_apic_index];
        let low_register = IO_APIC_REDIR_BASE + (route.pin as u8 * 2);
        let high_register = low_register + 1;
        write_io_register(io_apic.base, high_register, destination);
        write_io_register(
            io_apic.base,
            low_register,
            route.redirection_low | IO_APIC_MASKED,
        );
        if read_io_register(io_apic.base, high_register) != destination
            || read_io_register(io_apic.base, low_register) & 0x1FFFF
                != (route.redirection_low | IO_APIC_MASKED) & 0x1FFFF
        {
            return Err(ApicError::InvalidIoApicVersion);
        }
    }

    // Keep the PIT channel-0 input masked in the I/O APIC. Local timer setup is
    // verified while masked; it will be started only after the EOI path exists.
    write_local_register(
        local_base,
        LOCAL_APIC_LVT_TIMER,
        LOCAL_APIC_LVT_MASKED | LOCAL_APIC_LVT_TIMER_PERIODIC | LOCAL_APIC_TIMER_VECTOR as u32,
    );
    let expected_timer_lvt =
        LOCAL_APIC_LVT_MASKED | LOCAL_APIC_LVT_TIMER_PERIODIC | LOCAL_APIC_TIMER_VECTOR as u32;
    if read_local_register(local_base, LOCAL_APIC_LVT_TIMER)
        & (0xFF | LOCAL_APIC_LVT_TIMER_PERIODIC | LOCAL_APIC_LVT_MASKED)
        != expected_timer_lvt
    {
        return Err(ApicError::LocalApicTimerCalibrationFailed);
    }
    write_local_register(local_base, LOCAL_APIC_TIMER_INITIAL_COUNT, 0);

    // Configure the two LINT inputs from the MADT. Inputs without a Local APIC
    // NMI record are masked rather than inheriting an unknown firmware setting.
    write_local_register(local_base, LOCAL_APIC_LVT_LINT0, LOCAL_APIC_LVT_MASKED);
    write_local_register(local_base, LOCAL_APIC_LVT_LINT1, LOCAL_APIC_LVT_MASKED);

    let mut local_nmi_lint_mask = 0u8;
    for (lint, configuration) in local_nmi_config.iter().enumerate() {
        if let Some(value) = configuration {
            let register = if lint == 0 {
                LOCAL_APIC_LVT_LINT0
            } else {
                LOCAL_APIC_LVT_LINT1
            };
            write_local_register(local_base, register, *value);

            let observed = read_local_register(local_base, register);
            if observed & LOCAL_APIC_LVT_NMI_CONFIG_MASK != value & LOCAL_APIC_LVT_NMI_CONFIG_MASK {
                return Err(ApicError::InvalidLocalApicVersion);
            }

            local_nmi_lint_mask |= 1 << lint;
        }
    }

    // Keep local timer, thermal, performance, and error vectors masked.
    write_local_register(local_base, LOCAL_APIC_TASK_PRIORITY, 0);
    write_local_register(local_base, LOCAL_APIC_LVT_TIMER, LOCAL_APIC_LVT_MASKED);
    if local_max_lvt >= 1 {
        write_local_register(local_base, LOCAL_APIC_LVT_THERMAL, LOCAL_APIC_LVT_MASKED);
    }
    if local_max_lvt >= 2 {
        write_local_register(
            local_base,
            LOCAL_APIC_LVT_PERFORMANCE,
            LOCAL_APIC_LVT_MASKED,
        );
    }
    if local_max_lvt >= 5 {
        write_local_register(local_base, LOCAL_APIC_LVT_ERROR, LOCAL_APIC_LVT_MASKED);
    }

    let spurious = read_local_register(local_base, LOCAL_APIC_SPURIOUS_VECTOR);
    write_local_register(
        local_base,
        LOCAL_APIC_SPURIOUS_VECTOR,
        (spurious & !0x1FF) | (1 << 8) | SPURIOUS_VECTOR,
    );

    // Once APIC routes are ready, mask the legacy 8259s to prevent duplicate
    // delivery. ACPI MADT PCAT_COMPAT (bit 0) identifies a PC-compatible PIC.
    crate::pic::mask_all();

    LOCAL_APIC_MMIO.store(local_base as usize, Ordering::Release);
    APIC_ACTIVE.store(true, Ordering::Release);

    // Interrupts remain disabled until the rest of the bootstrap is complete.
    if let Some(route) = keyboard_route {
        let io_apic = mapped_io_apics[route.io_apic_index];
        let low_register = IO_APIC_REDIR_BASE + (route.pin as u8 * 2);
        write_io_register(io_apic.base, low_register, route.redirection_low);
    }
    if let Some(route) = mouse_route {
        let io_apic = mapped_io_apics[route.io_apic_index];
        let low_register = IO_APIC_REDIR_BASE + (route.pin as u8 * 2);
        write_io_register(io_apic.base, low_register, route.redirection_low);
    }

    LOCAL_APIC_MMIO.store(local_base as usize, Ordering::Release);
    APIC_ACTIVE.store(true, Ordering::Release);

    // Unmask and start the calibrated 100 Hz Local APIC timer only after its
    // vector, EOI path, and the APIC spurious-vector mechanism are installed.
    write_local_register(
        local_base,
        LOCAL_APIC_LVT_TIMER,
        LOCAL_APIC_LVT_TIMER_PERIODIC | LOCAL_APIC_TIMER_VECTOR as u32,
    );
    write_local_register(
        local_base,
        LOCAL_APIC_TIMER_INITIAL_COUNT,
        local_timer_initial_count,
    );

    // The Local APIC mapping must remain installed for EOI writes.
    mem::forget(local_mapping);

    Ok(RouteSummary {
        local_timer_initial_count,
        keyboard_gsi: keyboard_route.map(|route| route.gsi),
        mouse_gsi: mouse_route.map(|route| route.gsi),
        local_nmi_lint_mask,
    })
}

/// Routes legacy 8259 interrupts through the Local APIC LINT0 ExtINT input.
/// The local timer and I/O APIC device routes remain masked; the PIC/PIT stays
/// responsible for timer, keyboard, and PS/2 mouse interrupts.
pub fn enable_legacy_pic_virtual_wire() -> Result<(), ApicError> {
    if !APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::LocalApicDisabled);
    }
    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if base.is_null() {
        return Err(ApicError::PagingUnavailable);
    }

    let lint0 = read_local_register(base, LOCAL_APIC_LVT_LINT0);
    if lint0 & LOCAL_APIC_LVT_DELIVERY_MODE_MASK == LOCAL_APIC_LVT_DELIVERY_NMI {
        return Err(ApicError::ConflictingInterruptRoutes);
    }

    write_local_register(
        base,
        LOCAL_APIC_LVT_TIMER,
        LOCAL_APIC_LVT_MASKED | LOCAL_APIC_TIMER_VECTOR as u32,
    );
    let extint = (lint0 & !(LOCAL_APIC_LVT_MASKED | LOCAL_APIC_LVT_DELIVERY_MODE_MASK))
        | LOCAL_APIC_LVT_DELIVERY_EXTINT;
    write_local_register(base, LOCAL_APIC_LVT_LINT0, extint);

    let observed = read_local_register(base, LOCAL_APIC_LVT_LINT0);
    if observed & (LOCAL_APIC_LVT_MASKED | LOCAL_APIC_LVT_DELIVERY_MODE_MASK)
        != LOCAL_APIC_LVT_DELIVERY_EXTINT
    {
        return Err(ApicError::InvalidLocalApicVersion);
    }
    if read_local_register(base, LOCAL_APIC_LVT_TIMER) & LOCAL_APIC_LVT_MASKED == 0 {
        return Err(ApicError::LocalApicTimerCalibrationFailed);
    }

    LEGACY_PIC_VIRTUAL_WIRE.store(true, Ordering::Release);
    // Keep the MMIO base for the required LAPIC EOI, but make the rest of the
    // kernel select the PIC/PIT fallback path and avoid AP startup.
    APIC_ACTIVE.store(false, Ordering::Release);
    Ok(())
}

/// True when legacy PIC vectors arrive through LINT0 ExtINT and require EOI
/// acknowledgement to both the 8259 PIC and the Local APIC.
pub fn legacy_pic_virtual_wire_active() -> bool {
    LEGACY_PIC_VIRTUAL_WIRE.load(Ordering::Acquire)
}

/// Initializes the current AP's Local APIC without enabling its timer or
/// changing I/O APIC routes. The BSP remains the sole owner of device routing.
pub fn initialize_ap(info: &AcpiInfo, expected_id: u8) -> Result<(), ApicError> {
    if !APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::LocalApicDisabled);
    }

    let apic_base = read_msr(IA32_APIC_BASE_MSR);
    if apic_base & APIC_GLOBAL_ENABLE == 0 {
        return Err(ApicError::LocalApicDisabled);
    }
    if apic_base & APIC_X2APIC_ENABLE != 0 {
        return Err(ApicError::X2ApicModeUnsupported);
    }
    if apic_base & APIC_BASE_ADDRESS_MASK != info.local_apic_address {
        return Err(ApicError::LocalApicAddressMismatch);
    }

    let local_base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if local_base.is_null() {
        return Err(ApicError::PagingUnavailable);
    }

    let local_id = (read_local_register(local_base, LOCAL_APIC_ID) >> 24) as u8;
    let version = read_local_register(local_base, LOCAL_APIC_VERSION);
    let local_max_lvt = ((version >> 16) & 0xFF) as u8;
    if local_id != expected_id {
        return Err(ApicError::LocalApicIdMismatch);
    }
    if (version & 0xFF) == 0 {
        return Err(ApicError::InvalidLocalApicVersion);
    }

    let local_nmi_config = resolve_local_apic_nmis(info, local_id)?;

    write_local_register(local_base, LOCAL_APIC_TASK_PRIORITY, 0);
    write_local_register(local_base, LOCAL_APIC_LVT_TIMER, LOCAL_APIC_LVT_MASKED);
    write_local_register(local_base, LOCAL_APIC_LVT_LINT0, LOCAL_APIC_LVT_MASKED);
    write_local_register(local_base, LOCAL_APIC_LVT_LINT1, LOCAL_APIC_LVT_MASKED);

    for (lint, configuration) in local_nmi_config.iter().enumerate() {
        if let Some(value) = configuration {
            let register = if lint == 0 {
                LOCAL_APIC_LVT_LINT0
            } else {
                LOCAL_APIC_LVT_LINT1
            };
            write_local_register(local_base, register, *value);
            let observed = read_local_register(local_base, register);
            if observed & LOCAL_APIC_LVT_NMI_CONFIG_MASK != value & LOCAL_APIC_LVT_NMI_CONFIG_MASK {
                return Err(ApicError::InvalidLocalApicVersion);
            }
        }
    }

    if local_max_lvt >= 1 {
        write_local_register(local_base, LOCAL_APIC_LVT_THERMAL, LOCAL_APIC_LVT_MASKED);
    }
    if local_max_lvt >= 2 {
        write_local_register(
            local_base,
            LOCAL_APIC_LVT_PERFORMANCE,
            LOCAL_APIC_LVT_MASKED,
        );
    }
    if local_max_lvt >= 5 {
        write_local_register(local_base, LOCAL_APIC_LVT_ERROR, LOCAL_APIC_LVT_MASKED);
    }

    let spurious = read_local_register(local_base, LOCAL_APIC_SPURIOUS_VECTOR);
    write_local_register(
        local_base,
        LOCAL_APIC_SPURIOUS_VECTOR,
        (spurious & !0x1FF) | (1 << 8) | SPURIOUS_VECTOR,
    );

    Ok(())
}

/// Attempts to send one fixed IPI without waiting for delivery completion.
/// Intended for timer/wakeup paths that must remain bounded and non-blocking.
pub fn try_send_fixed_ipi(destination: u8, vector: u8) -> bool {
    if vector < 32 || vector == SPURIOUS_VECTOR as u8 || !APIC_ACTIVE.load(Ordering::Acquire) {
        return false;
    }
    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if base.is_null()
        || read_local_register(base, LOCAL_APIC_ICR_LOW) & LOCAL_APIC_ICR_DELIVERY_PENDING != 0
    {
        return false;
    }
    write_local_register(base, LOCAL_APIC_ICR_HIGH, (destination as u32) << 24);
    compiler_fence(Ordering::Release);
    write_local_register(
        base,
        LOCAL_APIC_ICR_LOW,
        LOCAL_APIC_ICR_LEVEL_ASSERT | vector as u32,
    );
    true
}

fn mask_non_nmi_lvt(value: u32) -> u32 {
    if value & LOCAL_APIC_LVT_DELIVERY_MODE_MASK == LOCAL_APIC_LVT_DELIVERY_NMI {
        value
    } else {
        value | LOCAL_APIC_LVT_MASKED
    }
}

/// Saves and quiesces nonessential local interrupt sources on the current AP.
/// NMI delivery and the fixed IPI path remain available for release.
pub fn quiesce_local_apic() -> Result<LocalApicPowerState, ApicError> {
    if !APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::LocalApicDisabled);
    }
    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if base.is_null() {
        return Err(ApicError::PagingUnavailable);
    }
    let version = read_local_register(base, LOCAL_APIC_VERSION);
    let max_lvt = ((version >> 16) & 0xFF) as u8;
    let state = LocalApicPowerState {
        timer_lvt: read_local_register(base, LOCAL_APIC_LVT_TIMER),
        timer_divide: read_local_register(base, LOCAL_APIC_TIMER_DIVIDE_CONFIG),
        timer_initial_count: read_local_register(base, LOCAL_APIC_TIMER_INITIAL_COUNT),
        lint0: read_local_register(base, LOCAL_APIC_LVT_LINT0),
        lint1: read_local_register(base, LOCAL_APIC_LVT_LINT1),
        thermal: if max_lvt >= 1 {
            read_local_register(base, LOCAL_APIC_LVT_THERMAL)
        } else {
            0
        },
        performance: if max_lvt >= 2 {
            read_local_register(base, LOCAL_APIC_LVT_PERFORMANCE)
        } else {
            0
        },
        error: if max_lvt >= 5 {
            read_local_register(base, LOCAL_APIC_LVT_ERROR)
        } else {
            0
        },
        cmci: if max_lvt >= 6 {
            Some(read_local_register(base, LOCAL_APIC_LVT_CMCI))
        } else {
            None
        },
    };
    write_local_register(
        base,
        LOCAL_APIC_LVT_TIMER,
        state.timer_lvt | LOCAL_APIC_LVT_MASKED,
    );
    write_local_register(base, LOCAL_APIC_TIMER_INITIAL_COUNT, 0);
    write_local_register(base, LOCAL_APIC_LVT_LINT0, mask_non_nmi_lvt(state.lint0));
    write_local_register(base, LOCAL_APIC_LVT_LINT1, mask_non_nmi_lvt(state.lint1));
    if max_lvt >= 1 {
        write_local_register(
            base,
            LOCAL_APIC_LVT_THERMAL,
            mask_non_nmi_lvt(state.thermal),
        );
    }
    if max_lvt >= 2 {
        write_local_register(
            base,
            LOCAL_APIC_LVT_PERFORMANCE,
            mask_non_nmi_lvt(state.performance),
        );
    }
    if max_lvt >= 5 {
        write_local_register(base, LOCAL_APIC_LVT_ERROR, mask_non_nmi_lvt(state.error));
    }
    if let Some(cmci) = state.cmci {
        write_local_register(base, LOCAL_APIC_LVT_CMCI, mask_non_nmi_lvt(cmci));
    }
    Ok(state)
}

/// Restores the AP's saved local interrupt configuration after cancellation.
pub fn restore_local_apic(state: LocalApicPowerState) -> Result<(), ApicError> {
    if !APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::LocalApicDisabled);
    }
    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if base.is_null() {
        return Err(ApicError::PagingUnavailable);
    }
    let version = read_local_register(base, LOCAL_APIC_VERSION);
    let max_lvt = ((version >> 16) & 0xFF) as u8;
    write_local_register(base, LOCAL_APIC_TIMER_DIVIDE_CONFIG, state.timer_divide);
    write_local_register(base, LOCAL_APIC_LVT_LINT0, state.lint0);
    write_local_register(base, LOCAL_APIC_LVT_LINT1, state.lint1);
    if max_lvt >= 1 {
        write_local_register(base, LOCAL_APIC_LVT_THERMAL, state.thermal);
    }
    if max_lvt >= 2 {
        write_local_register(base, LOCAL_APIC_LVT_PERFORMANCE, state.performance);
    }
    if max_lvt >= 5 {
        write_local_register(base, LOCAL_APIC_LVT_ERROR, state.error);
    }
    if let Some(cmci) = state.cmci {
        write_local_register(base, LOCAL_APIC_LVT_CMCI, cmci);
    }
    write_local_register(
        base,
        LOCAL_APIC_TIMER_INITIAL_COUNT,
        state.timer_initial_count,
    );
    write_local_register(base, LOCAL_APIC_LVT_TIMER, state.timer_lvt);
    Ok(())
}
/// Calibrates this AP's masked Local APIC timer against BSP-owned 100 Hz ticks.
/// It never touches PIT channel 2, which is reserved for BSP clock calibration.
pub fn calibrate_ap_scheduler_timer() -> Result<u32, ApicError> {
    if !APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::LocalApicDisabled);
    }
    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if base.is_null() {
        return Err(ApicError::PagingUnavailable);
    }
    write_local_register(
        base,
        LOCAL_APIC_TIMER_DIVIDE_CONFIG,
        LOCAL_APIC_TIMER_DIVIDE_BY_16,
    );
    write_local_register(
        base,
        LOCAL_APIC_LVT_TIMER,
        LOCAL_APIC_LVT_MASKED | LOCAL_APIC_TIMER_VECTOR as u32,
    );
    write_local_register(base, LOCAL_APIC_TIMER_INITIAL_COUNT, u32::MAX);
    let start = crate::clock::ticks();
    let mut elapsed_ticks = 0u64;
    for _ in 0..2_000_000_000usize {
        elapsed_ticks = crate::clock::ticks().saturating_sub(start);
        if elapsed_ticks >= 10 {
            break;
        }
        core::hint::spin_loop();
    }
    let remaining = read_local_register(base, LOCAL_APIC_TIMER_CURRENT_COUNT);
    write_local_register(base, LOCAL_APIC_TIMER_INITIAL_COUNT, 0);
    if elapsed_ticks < 10 {
        return Err(ApicError::LocalApicTimerCalibrationFailed);
    }
    let elapsed = u32::MAX.saturating_sub(remaining);
    let per_tick = elapsed / 10;
    if !(1_000..=u32::MAX / 2).contains(&per_tick) {
        return Err(ApicError::LocalApicTimerCalibrationFailed);
    }
    Ok(per_tick)
}

/// Returns the BSP's measured 100 Hz Local APIC timer period.
pub fn bsp_scheduler_timer_initial_count() -> Option<u32> {
    match BSP_LOCAL_TIMER_INITIAL_COUNT.load(Ordering::Acquire) {
        0 => None,
        count => Some(count),
    }
}

/// Starts the current AP's already-calibrated periodic scheduler timer.
pub fn start_ap_scheduler_timer(initial_count: u32) -> Result<(), ApicError> {
    if initial_count == 0 {
        return Err(ApicError::LocalApicTimerCalibrationFailed);
    }
    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if base.is_null() {
        return Err(ApicError::PagingUnavailable);
    }
    write_local_register(
        base,
        LOCAL_APIC_TIMER_DIVIDE_CONFIG,
        LOCAL_APIC_TIMER_DIVIDE_BY_16,
    );
    write_local_register(
        base,
        LOCAL_APIC_LVT_TIMER,
        LOCAL_APIC_LVT_TIMER_PERIODIC | LOCAL_APIC_TIMER_VECTOR as u32,
    );
    write_local_register(base, LOCAL_APIC_TIMER_INITIAL_COUNT, initial_count);
    Ok(())
}

/// Sends one physical-destination, edge-triggered fixed IPI from the BSP.
pub fn send_fixed_ipi(destination: u8, vector: u8) -> Result<(), ApicError> {
    if vector < 32 || vector == SPURIOUS_VECTOR as u8 {
        return Err(ApicError::InvalidIpiVector);
    }
    if !APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::LocalApicDisabled);
    }

    let local_base = LOCAL_APIC_MMIO.load(Ordering::Acquire) as *mut u8;
    if local_base.is_null() {
        return Err(ApicError::PagingUnavailable);
    }

    let mut idle = false;
    for _ in 0..IPI_DELIVERY_TIMEOUT {
        if read_local_register(local_base, LOCAL_APIC_ICR_LOW) & LOCAL_APIC_ICR_DELIVERY_PENDING
            == 0
        {
            idle = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !idle {
        return Err(ApicError::IpiDeliveryTimeout);
    }

    write_local_register(local_base, LOCAL_APIC_ICR_HIGH, (destination as u32) << 24);
    compiler_fence(Ordering::SeqCst);
    write_local_register(
        local_base,
        LOCAL_APIC_ICR_LOW,
        LOCAL_APIC_ICR_LEVEL_ASSERT | vector as u32,
    );

    for _ in 0..IPI_DELIVERY_TIMEOUT {
        if read_local_register(local_base, LOCAL_APIC_ICR_LOW) & LOCAL_APIC_ICR_DELIVERY_PENDING
            == 0
        {
            return Ok(());
        }
        core::hint::spin_loop();
    }

    Err(ApicError::IpiDeliveryTimeout)
}

/// Disables the local APIC for the explicit single-CPU legacy PIC/PIT
/// diagnostic mode. General APIC probe failures must not use this path because
/// firmware NMI routing may still depend on the local APIC.
pub fn disable_for_legacy_pic() -> Result<(), ApicError> {
    if APIC_ACTIVE.load(Ordering::Acquire) {
        return Err(ApicError::AlreadyInitialized);
    }

    interrupts::disable();
    let mut apic_base = read_msr(IA32_APIC_BASE_MSR);

    // Intel permits a transition from x2APIC to xAPIC mode by clearing bit 10
    // while the global-enable bit remains set. Disable the controller only
    // after that transition has completed.
    if apic_base & APIC_X2APIC_ENABLE != 0 {
        write_msr(IA32_APIC_BASE_MSR, apic_base & !APIC_X2APIC_ENABLE);
        compiler_fence(Ordering::SeqCst);
        apic_base = read_msr(IA32_APIC_BASE_MSR);
        if apic_base & APIC_X2APIC_ENABLE != 0 {
            return Err(ApicError::LegacyPicTransitionFailed);
        }
    }

    if apic_base & APIC_GLOBAL_ENABLE != 0 {
        write_msr(IA32_APIC_BASE_MSR, apic_base & !APIC_GLOBAL_ENABLE);
        compiler_fence(Ordering::SeqCst);
    }

    let verified = read_msr(IA32_APIC_BASE_MSR);
    if verified & (APIC_GLOBAL_ENABLE | APIC_X2APIC_ENABLE) != 0 {
        return Err(ApicError::LegacyPicTransitionFailed);
    }

    LOCAL_APIC_MMIO.store(0, Ordering::Release);
    LEGACY_PIC_VIRTUAL_WIRE.store(false, Ordering::Release);
    APIC_ACTIVE.store(false, Ordering::Release);
    Ok(())
}

/// True once timer/device IRQs are delivered through the Local APIC.
pub fn is_active() -> bool {
    APIC_ACTIVE.load(Ordering::Acquire)
}

/// Returns the xAPIC destination ID used by MSI/MSI-X message addresses.
pub fn local_apic_id() -> Option<u8> {
    if !is_active() {
        return None;
    }

    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire);
    if base == 0 {
        return None;
    }

    Some((read_local_register(base as *mut u8, LOCAL_APIC_ID) >> 24) as u8)
}

/// Sends the xAPIC end-of-interrupt command for the currently serviced vector.
pub fn end_of_interrupt() {
    let base = LOCAL_APIC_MMIO.load(Ordering::Acquire);
    if base != 0 {
        write_local_register(base as *mut u8, LOCAL_APIC_EOI, 0);
    }
}
