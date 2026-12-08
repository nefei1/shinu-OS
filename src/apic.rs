use core::{
    arch::asm,
    sync::atomic::{compiler_fence, Ordering},
};

use crate::{
    acpi::{AcpiInfo, IoApicInfo},
    paging::MappingWindow,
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
const MAX_IO_APICS: usize = 8;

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
