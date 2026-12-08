use limine::memmap::{Entry, MEMMAP_USABLE};

use crate::paging::MappingWindow;

const RSDP_SIGNATURE: &[u8; 8] = b"RSD PTR ";
const RSDP_V1_LENGTH: usize = 20;
const RSDP_V2_MIN_LENGTH: usize = 36;
const SDT_HEADER_LENGTH: usize = 36;
const MAX_RSDP_LENGTH: usize = 4096;
const MAX_SDT_LENGTH: usize = 1024 * 1024;
const MAX_IO_APICS: usize = 8;
const MAX_ISA_IRQS: usize = 16;
const MAX_LOCAL_APIC_PROCESSORS: usize = 256;
const MAX_NMI_SOURCES: usize = 32;
const MAX_LOCAL_APIC_NMIS: usize = 64;
pub const MAX_PCI_SEGMENTS: usize = 8;
const MCFG_HEADER_LENGTH: usize = 44;
const MCFG_ALLOCATION_LENGTH: usize = 16;
const MCFG_BUS_SIZE: u64 = 1 << 20;
const MAX_PHYSICAL_ADDRESS_BITS: u8 = 52;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcpiError {
    MissingRsdp,
    InvalidRsdpSignature,
    InvalidRsdpRange,
    InvalidRsdpLength,
    RsdpChecksumFailed,
    InvalidRootTable,
    InvalidRootChecksum,
    InvalidRootEntrySize,
    InvalidSdtRange,
    InvalidSdtLength,
    InvalidSdtChecksum,
    MalformedMadt,
    MalformedMcfg,
    MadtNotFound,
    AddressOverflow,
    PagingUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciSegmentInfo {
    /// ECAM base corresponding to bus number zero, as specified by ACPI MCFG.
    pub base_address: u64,
    pub segment_group: u16,
    pub start_bus: u8,
    pub end_bus: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IoApicInfo {
    pub id: u8,
    pub physical_address: u32,
    pub global_irq_base: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InterruptOverride {
    pub source_irq: u8,
    pub global_irq: u32,
    pub flags: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessorApicInfo {
    pub processor_uid: u8,
    pub apic_id: u8,
    pub flags: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NmiSource {
    pub global_irq: u32,
    pub flags: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalApicNmi {
    pub processor_uid: u32,
    pub flags: u16,
    pub lint: u8,
    pub x2apic: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AcpiInfo {
    pub rsdp_revision: u8,
    pub used_xsdt: bool,
    pub root_signature: [u8; 4],
    pub root_table_count: u32,
    pub checksummed_tables: u32,
    pub madt_revision: u8,
    pub local_apic_address: u64,
    pub madt_flags: u32,
    pub processor_count: u16,
    pub enabled_processor_count: u16,
    pub io_apic_count: u8,
    pub io_apics: [Option<IoApicInfo>; MAX_IO_APICS],
    pub interrupt_overrides: [Option<InterruptOverride>; MAX_ISA_IRQS],
    pub processor_apic_count: u16,
    pub processor_apics: [Option<ProcessorApicInfo>; MAX_LOCAL_APIC_PROCESSORS],
    pub nmi_source_count: u8,
    pub nmi_sources: [Option<NmiSource>; MAX_NMI_SOURCES],
    pub local_apic_nmi_count: u8,
    pub local_apic_nmis: [Option<LocalApicNmi>; MAX_LOCAL_APIC_NMIS],
    pub pci_mcfg_present: bool,
    pub pci_mcfg_valid: bool,
    pub pci_segment_count: u8,
    pub pci_segments: [Option<PciSegmentInfo>; MAX_PCI_SEGMENTS],
}

#[derive(Clone, Copy)]
struct SdtInfo {
    physical_address: u64,
    signature: [u8; 4],
    revision: u8,
    length: usize,
}

fn range_is_in_map(entries: &[&Entry], physical: u64, length: usize) -> bool {
    let Some(end) = physical.checked_add(length as u64) else {
        return false;
    };

    entries.iter().any(|entry| {
        let Some(region_end) = entry.base.checked_add(entry.length) else {
            return false;
        };

        physical >= entry.base && end <= region_end
    })
}

/// Validates firmware-described MMIO without assuming that it is ordinary RAM.
///
/// Firmware memory maps may describe APIC windows as reserved, and some
/// bootloader maps omit device-MMIO holes entirely. The address must still fit
/// the CPU's physical-address width and must not alias memory reported usable.
fn mmio_range_is_valid(
    entries: &[&Entry],
    physical: u64,
    length: usize,
    physical_address_bits: u8,
) -> bool {
    if physical == 0
        || physical & 4095 != 0
        || length == 0
        || physical_address_bits == 0
        || physical_address_bits > MAX_PHYSICAL_ADDRESS_BITS
    {
        return false;
    }

    let Some(address_limit) = 1u64.checked_shl(physical_address_bits as u32) else {
        return false;
    };
    let Some(end) = physical.checked_add(length as u64) else {
        return false;
    };

    if end > address_limit {
        return false;
    }

    entries.iter().all(|entry| {
        if entry.type_ != MEMMAP_USABLE {
            return true;
        }

        let Some(region_end) = entry.base.checked_add(entry.length) else {
            return false;
        };

        end <= entry.base || physical >= region_end
    })
}

#[inline]
unsafe fn read_u8(pointer: *const u8, offset: usize) -> u8 {
    unsafe { pointer.add(offset).read_volatile() }
}

#[inline]
unsafe fn read_u16(pointer: *const u8, offset: usize) -> u16 {
    unsafe {
        pointer
            .add(offset)
            .cast::<u16>()
            .read_unaligned()
    }
    .to_le()
}

#[inline]
unsafe fn read_u32(pointer: *const u8, offset: usize) -> u32 {
    unsafe {
        pointer
            .add(offset)
            .cast::<u32>()
            .read_unaligned()
    }
    .to_le()
}

#[inline]
unsafe fn read_u64(pointer: *const u8, offset: usize) -> u64 {
    unsafe {
        pointer
            .add(offset)
            .cast::<u64>()
            .read_unaligned()
    }
    .to_le()
}

fn checksum_is_zero(pointer: *const u8, length: usize) -> bool {
    let mut checksum = 0u8;

    for offset in 0..length {
        checksum = checksum.wrapping_add(unsafe { read_u8(pointer, offset) });
    }

    checksum == 0
}

fn read_signature(pointer: *const u8) -> [u8; 4] {
    [
        unsafe { read_u8(pointer, 0) },
        unsafe { read_u8(pointer, 1) },
        unsafe { read_u8(pointer, 2) },
        unsafe { read_u8(pointer, 3) },
    ]
}

fn map_error(_: crate::paging::PagingError) -> AcpiError {
    AcpiError::PagingUnavailable
}

fn read_rsdp(
    physical_address: u64,
    window: &MappingWindow,
    entries: &[&Entry],
) -> Result<(u8, u32, Option<u64>), AcpiError> {
    if physical_address == 0 {
        return Err(AcpiError::MissingRsdp);
    }

    if !range_is_in_map(entries, physical_address, RSDP_V1_LENGTH) {
        return Err(AcpiError::InvalidRsdpRange);
    }

    let (revision, rsdt_address) = {
        let rsdp = window
            .map(physical_address, RSDP_V1_LENGTH)
            .map_err(map_error)?;
        let pointer = rsdp.as_ptr();

        for index in 0..RSDP_SIGNATURE.len() {
            if unsafe { read_u8(pointer, index) } != RSDP_SIGNATURE[index] {
                return Err(AcpiError::InvalidRsdpSignature);
            }
        }

        if !checksum_is_zero(pointer, RSDP_V1_LENGTH) {
            return Err(AcpiError::RsdpChecksumFailed);
        }

        (
            unsafe { read_u8(pointer, 15) },
            unsafe { read_u32(pointer, 16) },
        )
    };

    if revision < 2 {
        return Ok((revision, rsdt_address, None));
    }

    if !range_is_in_map(entries, physical_address, RSDP_V2_MIN_LENGTH) {
        return Err(AcpiError::InvalidRsdpRange);
    }

    let (length, xsdt_address) = {
        let extended = window
            .map(physical_address, RSDP_V2_MIN_LENGTH)
            .map_err(map_error)?;
        let pointer = extended.as_ptr();

        let length = unsafe { read_u32(pointer, 20) } as usize;
        if !(RSDP_V2_MIN_LENGTH..=MAX_RSDP_LENGTH).contains(&length) {
            return Err(AcpiError::InvalidRsdpLength);
        }

        (length, unsafe { read_u64(pointer, 24) })
    };

    if !range_is_in_map(entries, physical_address, length) {
        return Err(AcpiError::InvalidRsdpRange);
    }

    let full = window
        .map(physical_address, length)
        .map_err(map_error)?;

    if !checksum_is_zero(full.as_ptr(), length) {
        return Err(AcpiError::RsdpChecksumFailed);
    }

    Ok((
        revision,
        rsdt_address,
        (xsdt_address != 0).then_some(xsdt_address),
    ))
}

fn read_sdt(
    physical_address: u64,
    window: &MappingWindow,
    entries: &[&Entry],
) -> Result<SdtInfo, AcpiError> {
    if !range_is_in_map(entries, physical_address, SDT_HEADER_LENGTH) {
        return Err(AcpiError::InvalidSdtRange);
    }

    let length = {
        let header = window
            .map(physical_address, SDT_HEADER_LENGTH)
            .map_err(map_error)?;
        unsafe { read_u32(header.as_ptr(), 4) as usize }
    };

    if !(SDT_HEADER_LENGTH..=MAX_SDT_LENGTH).contains(&length) {
        return Err(AcpiError::InvalidSdtLength);
    }

    if !range_is_in_map(entries, physical_address, length) {
        return Err(AcpiError::InvalidSdtRange);
    }

    let table = window
        .map(physical_address, length)
        .map_err(map_error)?;
    let pointer = table.as_ptr();

    if !checksum_is_zero(pointer, length) {
        return Err(AcpiError::InvalidSdtChecksum);
    }

    Ok(SdtInfo {
        physical_address,
        signature: read_signature(pointer),
        revision: unsafe { read_u8(pointer, 8) },
        length,
    })
}

/// Parses the ACPI MCFG allocation structures. ECAM ranges are checked against
/// the CPU physical-address width and must not overlap memory reported as usable.
/// The MCFG base is defined for bus zero, even when start_bus is non-zero.
fn parse_mcfg(
    table: SdtInfo,
    window: &MappingWindow,
    entries: &[&Entry],
    physical_address_bits: u8,
) -> Result<([Option<PciSegmentInfo>; MAX_PCI_SEGMENTS], u8), AcpiError> {
    if table.signature != *b"MCFG" || table.length < MCFG_HEADER_LENGTH {
        return Err(AcpiError::MalformedMcfg);
    }

    let allocation_bytes = table.length - MCFG_HEADER_LENGTH;
    if allocation_bytes == 0 || allocation_bytes % MCFG_ALLOCATION_LENGTH != 0 {
        return Err(AcpiError::MalformedMcfg);
    }

    let allocation_count = allocation_bytes / MCFG_ALLOCATION_LENGTH;
    if allocation_count > MAX_PCI_SEGMENTS {
        return Err(AcpiError::MalformedMcfg);
    }

    let mapping = window
        .map(table.physical_address, table.length)
        .map_err(map_error)?;
    let pointer = mapping.as_ptr();
    let mut segments: [Option<PciSegmentInfo>; MAX_PCI_SEGMENTS] =
        [None; MAX_PCI_SEGMENTS];
    let mut ranges = [(0u64, 0u64); MAX_PCI_SEGMENTS];

    for index in 0..allocation_count {
        let offset = MCFG_HEADER_LENGTH + index * MCFG_ALLOCATION_LENGTH;
        let base_address = unsafe { read_u64(pointer, offset) };
        let segment_group = unsafe { read_u16(pointer, offset + 8) };
        let start_bus = unsafe { read_u8(pointer, offset + 10) };
        let end_bus = unsafe { read_u8(pointer, offset + 11) };
        let reserved = unsafe { read_u32(pointer, offset + 12) };

        if reserved != 0
            || start_bus > end_bus
            || base_address == 0
            || base_address & (MCFG_BUS_SIZE - 1) != 0
        {
            return Err(AcpiError::MalformedMcfg);
        }

        let region_start = base_address
            .checked_add(u64::from(start_bus) * MCFG_BUS_SIZE)
            .ok_or(AcpiError::AddressOverflow)?;
        let bus_count = u64::from(end_bus) - u64::from(start_bus) + 1;
        let region_length = bus_count
            .checked_mul(MCFG_BUS_SIZE)
            .and_then(|length| usize::try_from(length).ok())
            .ok_or(AcpiError::AddressOverflow)?;
        let region_end = region_start
            .checked_add(region_length as u64)
            .ok_or(AcpiError::AddressOverflow)?;

        if !mmio_range_is_valid(
            entries,
            region_start,
            region_length,
            physical_address_bits,
        ) {
            return Err(AcpiError::MalformedMcfg);
        }

        for previous in 0..index {
            let previous_segment = segments[previous].ok_or(AcpiError::MalformedMcfg)?;
            let (previous_start, previous_end) = ranges[previous];
            let bus_ranges_overlap = previous_segment.segment_group == segment_group
                && start_bus <= previous_segment.end_bus
                && previous_segment.start_bus <= end_bus;
            let physical_ranges_overlap = region_start < previous_end
                && previous_start < region_end;

            if bus_ranges_overlap || physical_ranges_overlap {
                return Err(AcpiError::MalformedMcfg);
            }
        }

        segments[index] = Some(PciSegmentInfo {
            base_address,
            segment_group,
            start_bus,
            end_bus,
        });
        ranges[index] = (region_start, region_end);
    }

    Ok((segments, allocation_count as u8))
}

fn mps_inti_flags_are_valid(flags: u16) -> bool {
    flags & 0xFFF0 == 0 && flags & 0x03 != 0x02 && flags & 0x0C != 0x08
}

fn parse_madt(
    table: SdtInfo,
    window: &MappingWindow,
    entries: &[&Entry],
    physical_address_bits: u8,
) -> Result<AcpiInfo, AcpiError> {
    let pointer = window
        .map(table.physical_address, table.length)
        .map_err(map_error)?;
    let pointer = pointer.as_ptr();

    if table.signature != *b"APIC" || table.length < 44 {
        return Err(AcpiError::MalformedMadt);
    }

    let mut local_apic_address = unsafe { read_u32(pointer, 36) } as u64;
    let madt_flags = unsafe { read_u32(pointer, 40) };

    let mut processor_count = 0u16;
    let mut enabled_processor_count = 0u16;
    let mut io_apic_count = 0u8;
    let mut io_apics = [None; MAX_IO_APICS];
    let mut interrupt_overrides = [None; MAX_ISA_IRQS];
    let mut processor_apic_count = 0usize;
    let mut processor_apics = [None; MAX_LOCAL_APIC_PROCESSORS];
    let mut nmi_source_count = 0u8;
    let mut nmi_sources = [None; MAX_NMI_SOURCES];
    let mut local_apic_nmi_count = 0u8;
    let mut local_apic_nmis = [None; MAX_LOCAL_APIC_NMIS];
    let mut local_apic_override_seen = false;

    let mut offset = 44usize;
    while offset < table.length {
        if table.length - offset < 2 {
            return Err(AcpiError::MalformedMadt);
        }

        let entry_type = unsafe { read_u8(pointer, offset) };
        let entry_length = unsafe { read_u8(pointer, offset + 1) } as usize;

        if entry_length < 2 || entry_length > table.length - offset {
            return Err(AcpiError::MalformedMadt);
        }

        match entry_type {
            // Processor Local APIC structure.
            0 => {
                if entry_length < 8 {
                    return Err(AcpiError::MalformedMadt);
                }

                let processor = ProcessorApicInfo {
                    processor_uid: unsafe { read_u8(pointer, offset + 2) },
                    apic_id: unsafe { read_u8(pointer, offset + 3) },
                    flags: unsafe { read_u32(pointer, offset + 4) },
                };

                if processor.flags & !0x3 != 0
                    || processor_apics[..processor_apic_count]
                        .iter()
                        .flatten()
                        .any(|existing: &ProcessorApicInfo| {
                            existing.processor_uid == processor.processor_uid
                                || existing.apic_id == processor.apic_id
                        })
                    || processor_apic_count == MAX_LOCAL_APIC_PROCESSORS
                {
                    return Err(AcpiError::MalformedMadt);
                }

                processor_apics[processor_apic_count] = Some(processor);
                processor_apic_count += 1;

                processor_count = processor_count.saturating_add(1);
                if processor.flags & 0x3 != 0 {
                    enabled_processor_count = enabled_processor_count.saturating_add(1);
                }
            }

            // I/O APIC structure.
            1 => {
                if entry_length < 12 || io_apic_count as usize == MAX_IO_APICS {
                    return Err(AcpiError::MalformedMadt);
                }

                if unsafe { read_u8(pointer, offset + 3) } != 0 {
                    return Err(AcpiError::MalformedMadt);
                }

                let io_apic = IoApicInfo {
                    id: unsafe { read_u8(pointer, offset + 2) },
                    physical_address: unsafe { read_u32(pointer, offset + 4) },
                    global_irq_base: unsafe { read_u32(pointer, offset + 8) },
                };

                if io_apics[..io_apic_count as usize]
                    .iter()
                    .flatten()
                    .any(|existing: &IoApicInfo| {
                        existing.id == io_apic.id
                            || existing.physical_address == io_apic.physical_address
                    })
                {
                    return Err(AcpiError::MalformedMadt);
                }

                if !mmio_range_is_valid(
                    entries,
                    io_apic.physical_address as u64,
                    4096,
                    physical_address_bits,
                ) {
                    return Err(AcpiError::MalformedMadt);
                }

                io_apics[io_apic_count as usize] = Some(io_apic);
                io_apic_count += 1;
            }

            // Interrupt Source Override structure.
            2 => {
                if entry_length < 10 {
                    return Err(AcpiError::MalformedMadt);
                }

                let bus = unsafe { read_u8(pointer, offset + 2) };
                let source_irq = unsafe { read_u8(pointer, offset + 3) };

                // The initial I/O APIC driver routes legacy ISA interrupts.
                // Preserve all ISA overrides; other buses are handled separately.
                if bus == 0 {
                    if source_irq as usize >= MAX_ISA_IRQS {
                        return Err(AcpiError::MalformedMadt);
                    }

                    let flags = unsafe { read_u16(pointer, offset + 8) };
                    if !mps_inti_flags_are_valid(flags)
                        || interrupt_overrides[source_irq as usize].is_some()
                    {
                        return Err(AcpiError::MalformedMadt);
                    }

                    interrupt_overrides[source_irq as usize] = Some(InterruptOverride {
                        source_irq,
                        global_irq: unsafe { read_u32(pointer, offset + 4) },
                        flags,
                    });
                }
            }

            // Non-maskable Interrupt Source structure.
            3 => {
                if entry_length < 8 || nmi_source_count as usize == MAX_NMI_SOURCES {
                    return Err(AcpiError::MalformedMadt);
                }

                let flags = unsafe { read_u16(pointer, offset + 2) };
                let source = NmiSource {
                    global_irq: unsafe { read_u32(pointer, offset + 4) },
                    flags,
                };

                if !mps_inti_flags_are_valid(flags)
                    || nmi_sources[..nmi_source_count as usize]
                        .iter()
                        .flatten()
                        .any(|existing: &NmiSource| {
                            existing.global_irq == source.global_irq
                        })
                {
                    return Err(AcpiError::MalformedMadt);
                }

                nmi_sources[nmi_source_count as usize] = Some(source);
                nmi_source_count += 1;
            }

            // Local APIC NMI structure.
            4 => {
                if entry_length < 6
                    || local_apic_nmi_count as usize == MAX_LOCAL_APIC_NMIS
                {
                    return Err(AcpiError::MalformedMadt);
                }

                let nmi = LocalApicNmi {
                    processor_uid: unsafe { read_u8(pointer, offset + 2) } as u32,
                    flags: unsafe { read_u16(pointer, offset + 3) },
                    lint: unsafe { read_u8(pointer, offset + 5) },
                    x2apic: false,
                };

                if nmi.lint > 1
                    || !mps_inti_flags_are_valid(nmi.flags)
                    || local_apic_nmis[..local_apic_nmi_count as usize]
                        .iter()
                        .flatten()
                        .any(|existing: &LocalApicNmi| {
                            existing.processor_uid == nmi.processor_uid
                                && existing.lint == nmi.lint
                        })
                {
                    return Err(AcpiError::MalformedMadt);
                }

                local_apic_nmis[local_apic_nmi_count as usize] = Some(nmi);
                local_apic_nmi_count += 1;
            }

            // Local APIC Address Override structure.
            5 => {
                if entry_length < 12
                    || local_apic_override_seen
                    || unsafe { read_u16(pointer, offset + 2) } != 0
                {
                    return Err(AcpiError::MalformedMadt);
                }
                local_apic_address = unsafe { read_u64(pointer, offset + 4) };
                local_apic_override_seen = true;
            }

            // Processor Local x2APIC structure.
            9 => {
                if entry_length < 16
                    || unsafe { read_u16(pointer, offset + 2) } != 0
                {
                    return Err(AcpiError::MalformedMadt);
                }

                let flags = unsafe { read_u32(pointer, offset + 8) };
                if flags & !0x3 != 0 {
                    return Err(AcpiError::MalformedMadt);
                }

                processor_count = processor_count.saturating_add(1);
                if flags & 0x3 != 0 {
                    enabled_processor_count = enabled_processor_count.saturating_add(1);
                }
            }

            // Local x2APIC NMI structure.
            10 => {
                if entry_length < 12
                    || local_apic_nmi_count as usize == MAX_LOCAL_APIC_NMIS
                    || unsafe { read_u8(pointer, offset + 9) } != 0
                    || unsafe { read_u8(pointer, offset + 10) } != 0
                    || unsafe { read_u8(pointer, offset + 11) } != 0
                {
                    return Err(AcpiError::MalformedMadt);
                }

                let nmi = LocalApicNmi {
                    processor_uid: unsafe { read_u32(pointer, offset + 4) },
                    flags: unsafe { read_u16(pointer, offset + 2) },
                    lint: unsafe { read_u8(pointer, offset + 8) },
                    x2apic: true,
                };

                if nmi.lint > 1
                    || !mps_inti_flags_are_valid(nmi.flags)
                    || local_apic_nmis[..local_apic_nmi_count as usize]
                        .iter()
                        .flatten()
                        .any(|existing: &LocalApicNmi| {
                            existing.processor_uid == nmi.processor_uid
                                && existing.lint == nmi.lint
                        })
                {
                    return Err(AcpiError::MalformedMadt);
                }

                local_apic_nmis[local_apic_nmi_count as usize] = Some(nmi);
                local_apic_nmi_count += 1;
            }

            _ => {}
        }

        offset += entry_length;
    }

    if !mmio_range_is_valid(
        entries,
        local_apic_address,
        4096,
        physical_address_bits,
    ) {
        return Err(AcpiError::MalformedMadt);
    }

    Ok(AcpiInfo {
        rsdp_revision: 0,
        used_xsdt: false,
        root_signature: *b"----",
        root_table_count: 0,
        checksummed_tables: 0,
        madt_revision: table.revision,
        local_apic_address,
        madt_flags,
        processor_count,
        enabled_processor_count,
        io_apic_count,
        io_apics,
        interrupt_overrides,
        processor_apic_count: processor_apic_count as u16,
        processor_apics,
        nmi_source_count,
        nmi_sources,
        local_apic_nmi_count,
        local_apic_nmis,
        pci_mcfg_present: false,
        pci_mcfg_valid: false,
        pci_segment_count: 0,
        pci_segments: [None; MAX_PCI_SEGMENTS],
    })
}

/// Discovers ACPI from the physical RSDP address returned by Limine.
///
/// Base revision 3 returns a physical RSDP address. ACPI pages are mapped
/// temporarily into reserved virtual windows rather than assumed to exist in
/// the HHDM. Physical ranges are checked against the bootloader memory map
/// before every mapping, and all consumed tables have their length and
/// checksum checked.
pub fn discover(
    rsdp_physical: u64,
    entries: &[&Entry],
    physical_address_bits: u8,
) -> Result<AcpiInfo, AcpiError> {
    let rsdp_window = MappingWindow::new().map_err(map_error)?;
    let root_window = MappingWindow::new().map_err(map_error)?;
    let child_window = MappingWindow::new().map_err(map_error)?;

    let (rsdp_revision, rsdt_address, xsdt_address) =
        read_rsdp(rsdp_physical, &rsdp_window, entries)?;

    let (root_physical, used_xsdt, root_signature, entry_width) =
        if let Some(xsdt) = xsdt_address {
            match read_sdt(xsdt, &child_window, entries) {
                Ok(root) if root.signature == *b"XSDT" => {
                    (xsdt, true, root.signature, 8usize)
                }
                _ if rsdt_address != 0 => {
                    let root = read_sdt(rsdt_address as u64, &child_window, entries)
                        .map_err(|_| AcpiError::InvalidRootTable)?;
                    if root.signature != *b"RSDT" {
                        return Err(AcpiError::InvalidRootTable);
                    }
                    (rsdt_address as u64, false, root.signature, 4usize)
                }
                _ => return Err(AcpiError::InvalidRootTable),
            }
        } else {
            if rsdt_address == 0 {
                return Err(AcpiError::InvalidRootTable);
            }

            let root = read_sdt(rsdt_address as u64, &child_window, entries)
                .map_err(|_| AcpiError::InvalidRootTable)?;

            if root.signature != *b"RSDT" {
                return Err(AcpiError::InvalidRootTable);
            }

            (rsdt_address as u64, false, root.signature, 4usize)
        };

    let root = read_sdt(root_physical, &root_window, entries)
        .map_err(|_| AcpiError::InvalidRootTable)?;

    let entries_length = root.length - SDT_HEADER_LENGTH;
    if entries_length % entry_width != 0 {
        return Err(AcpiError::InvalidRootEntrySize);
    }

    let root_table_count = entries_length / entry_width;
    let root_mapping = root_window
        .map(root_physical, root.length)
        .map_err(map_error)?;
    let root_pointer = root_mapping.as_ptr();

    let mut checksummed_tables = 1u32;
    let mut madt = None;
    let mut mcfg = None;
    let mut duplicate_mcfg = false;

    for index in 0..root_table_count {
        let entry_offset = SDT_HEADER_LENGTH + index * entry_width;
        let table_physical = if entry_width == 8 {
            unsafe { read_u64(root_pointer, entry_offset) }
        } else {
            unsafe { read_u32(root_pointer, entry_offset) as u64 }
        };

        if table_physical == 0 {
            continue;
        }

        let Ok(table) = read_sdt(table_physical, &child_window, entries) else {
            continue;
        };

        checksummed_tables = checksummed_tables.saturating_add(1);

        match &table.signature {
            b"APIC" if madt.is_none() => madt = Some(table),
            b"MCFG" if mcfg.is_none() => mcfg = Some(table),
            b"MCFG" => duplicate_mcfg = true,
            _ => {}
        }
    }

    drop(root_mapping);

    let table = madt.ok_or(AcpiError::MadtNotFound)?;
    let mut info = parse_madt(table, &child_window, entries, physical_address_bits)?;

    info.rsdp_revision = rsdp_revision;
    info.used_xsdt = used_xsdt;
    info.root_signature = root_signature;
    info.root_table_count = root_table_count as u32;
    info.checksummed_tables = checksummed_tables;
    if let Some(mcfg_table) = mcfg {
        info.pci_mcfg_present = true;
        if !duplicate_mcfg {
            if let Ok((segments, count)) =
                parse_mcfg(mcfg_table, &child_window, entries, physical_address_bits)
            {
                info.pci_mcfg_valid = true;
                info.pci_segment_count = count;
                info.pci_segments = segments;
            }
        }
    }

    Ok(info)
}
