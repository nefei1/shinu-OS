use core::{cell::UnsafeCell, mem::size_of};

use crate::{
    acpi::{AcpiInfo, PciSegmentInfo},
    paging::{MappedRange, MappingWindow},
};

const MAX_PCI_DEVICES: usize = 256;
const EXTENDED_CAPABILITY_SLOTS: usize = 960;
const EXTENDED_CAPABILITY_VISITED_WORDS: usize = (EXTENDED_CAPABILITY_SLOTS + 63) / 64;
const ECAM_BUS_WINDOW_SIZE: usize = 1024 * 1024;
const FUNCTIONS_PER_DEVICE: u8 = 8;
const DEVICES_PER_BUS: u8 = 32;
const BUS_COUNT: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciError {
    AlreadyInitialized,
    MappingUnavailable,
    AddressOverflow,
    DeviceCapacityReached,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PciBarKind {
    Io,
    Memory32,
    MemoryBelow1M,
    Memory64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciBar {
    pub index: u8,
    pub kind: PciBarKind,
    pub base_address: u64,
    pub prefetchable: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciCapabilitySummary {
    pub count: u8,
    pub power_management_count: u8,
    pub msi_count: u8,
    pub msix_count: u8,
    pub pcie_count: u8,
    pub chain_valid: bool,
}

impl PciCapabilitySummary {
    pub const fn empty() -> Self {
        Self {
            count: 0,
            power_management_count: 0,
            msi_count: 0,
            msix_count: 0,
            pcie_count: 0,
            chain_valid: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciExtendedCapabilitySummary {
    pub count: u16,
    pub aer_count: u16,
    pub dsn_count: u16,
    pub acs_count: u16,
    pub ari_count: u16,
    pub ats_count: u16,
    pub sriov_count: u16,
    pub resizable_bar_count: u16,
    pub ltr_count: u16,
    pub chain_valid: bool,
}

impl PciExtendedCapabilitySummary {
    pub const fn empty() -> Self {
        Self {
            count: 0,
            aer_count: 0,
            dsn_count: 0,
            acs_count: 0,
            ari_count: 0,
            ats_count: 0,
            sriov_count: 0,
            resizable_bar_count: 0,
            ltr_count: 0,
            chain_valid: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciDevice {
    pub segment_group: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    /// Physical base of this function's 1 MiB ECAM bus window.
    pub config_bus_address: u64,
    pub vendor_id: u16,
    pub device_id: u16,
    pub revision_id: u8,
    pub programming_interface: u8,
    pub subclass: u8,
    pub class_code: u8,
    pub header_type: u8,
    pub bars: [Option<PciBar>; 6],
    pub capabilities: PciCapabilitySummary,
    pub extended_capabilities: PciExtendedCapabilitySummary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciSummary {
    pub segment_count: u8,
    pub bus_count: u16,
    pub bridge_count: u16,
    pub device_count: usize,
    pub nonzero_bar_count: u16,
    pub io_bar_count: u16,
    pub memory_bar_count: u16,
    pub memory_64_bar_count: u16,
    pub capability_count: u16,
    pub power_management_capability_count: u16,
    pub msi_capability_count: u16,
    pub msix_capability_count: u16,
    pub pcie_capability_count: u16,
    pub malformed_capability_chain_count: u16,
    pub extended_capability_count: u16,
    pub aer_extended_capability_count: u16,
    pub dsn_extended_capability_count: u16,
    pub acs_extended_capability_count: u16,
    pub ari_extended_capability_count: u16,
    pub ats_extended_capability_count: u16,
    pub sriov_extended_capability_count: u16,
    pub resizable_bar_extended_capability_count: u16,
    pub ltr_extended_capability_count: u16,
    pub malformed_extended_capability_chain_count: u16,
}

impl PciSummary {
    pub const fn empty() -> Self {
        Self {
            segment_count: 0,
            bus_count: 0,
            bridge_count: 0,
            device_count: 0,
            nonzero_bar_count: 0,
            io_bar_count: 0,
            memory_bar_count: 0,
            memory_64_bar_count: 0,
            capability_count: 0,
            power_management_capability_count: 0,
            msi_capability_count: 0,
            msix_capability_count: 0,
            pcie_capability_count: 0,
            malformed_capability_chain_count: 0,
            extended_capability_count: 0,
            aer_extended_capability_count: 0,
            dsn_extended_capability_count: 0,
            acs_extended_capability_count: 0,
            ari_extended_capability_count: 0,
            ats_extended_capability_count: 0,
            sriov_extended_capability_count: 0,
            resizable_bar_extended_capability_count: 0,
            ltr_extended_capability_count: 0,
            malformed_extended_capability_chain_count: 0,
        }
    }
}

struct PciState {
    initialized: bool,
    summary: PciSummary,
    devices: [Option<PciDevice>; MAX_PCI_DEVICES],
}

impl PciState {
    const fn new() -> Self {
        Self {
            initialized: false,
            summary: PciSummary::empty(),
            devices: [None; MAX_PCI_DEVICES],
        }
    }
}

/// Temporary, uncached access to one PCI function's ECAM configuration space.
pub struct PciConfigAccess {
    mapping: MappedRange,
    function_offset: usize,
}

impl PciConfigAccess {
    fn register_pointer(&self, offset: u16, size: usize) -> Option<*mut u8> {
        let offset = self.function_offset.checked_add(usize::from(offset))?;
        let end = offset.checked_add(size)?;
        if end > ECAM_BUS_WINDOW_SIZE {
            return None;
        }

        // The MappingWindow guard owns this mapping until this accessor drops.
        Some(unsafe { self.mapping.as_ptr().add(offset) as *mut u8 })
    }

    pub fn read_u8(&self, offset: u16) -> Option<u8> {
        let pointer = self.register_pointer(offset, size_of::<u8>())?;
        Some(unsafe { pointer.read_volatile() })
    }

    pub fn read_u16(&self, offset: u16) -> Option<u16> {
        if offset & 1 != 0 {
            return None;
        }

        let pointer = self.register_pointer(offset, size_of::<u16>())?;
        Some(unsafe { pointer.cast::<u16>().read_volatile() }.to_le())
    }

    pub fn read_u32(&self, offset: u16) -> Option<u32> {
        if offset & 3 != 0 {
            return None;
        }

        let pointer = self.register_pointer(offset, size_of::<u32>())?;
        Some(unsafe { pointer.cast::<u32>().read_volatile() }.to_le())
    }

    pub fn write_u16(&self, offset: u16, value: u16) -> bool {
        if offset & 1 != 0 {
            return false;
        }

        let Some(pointer) = self.register_pointer(offset, size_of::<u16>()) else {
            return false;
        };
        unsafe {
            pointer.cast::<u16>().write_volatile(value.to_le());
        }
        true
    }
}

pub fn open_config(
    device: &PciDevice,
    window: &MappingWindow,
) -> Result<PciConfigAccess, PciError> {
    let mapping = window
        .map_uncached(device.config_bus_address, ECAM_BUS_WINDOW_SIZE)
        .map_err(|_| PciError::MappingUnavailable)?;

    Ok(PciConfigAccess {
        mapping,
        function_offset: function_offset(device.device, device.function),
    })
}

struct PciCell(UnsafeCell<PciState>);

// SAFETY: PCI enumeration runs during single-CPU bootstrap with interrupts
// disabled. The resulting device table is immutable after initialization.
unsafe impl Sync for PciCell {}

static PCI_STATE: PciCell = PciCell(UnsafeCell::new(PciState::new()));

#[inline]
unsafe fn read_config_u32(function: *const u8, offset: usize) -> u32 {
    unsafe { function.add(offset).cast::<u32>().read_volatile() }.to_le()
}

#[inline]
fn bar_slot_count(header_type: u8) -> usize {
    match header_type & 0x7F {
        0x00 => 6, // Standard endpoint.
        0x01 => 2, // PCI-to-PCI bridge.
        0x02 => 1, // CardBus bridge.
        _ => 0,
    }
}

fn decode_bars(header_type: u8, registers: [u32; 6]) -> [Option<PciBar>; 6] {
    let mut bars = [None; 6];
    let slot_count = bar_slot_count(header_type);
    let mut index = 0;

    while index < slot_count {
        let raw = registers[index];
        if raw == 0 {
            index += 1;
            continue;
        }

        if raw & 1 != 0 {
            bars[index] = Some(PciBar {
                index: index as u8,
                kind: PciBarKind::Io,
                base_address: u64::from(raw & !0x3),
                prefetchable: false,
            });
            index += 1;
            continue;
        }

        let prefetchable = raw & 0x8 != 0;
        match (raw >> 1) & 0x3 {
            0 => {
                bars[index] = Some(PciBar {
                    index: index as u8,
                    kind: PciBarKind::Memory32,
                    base_address: u64::from(raw & 0xFFFF_FFF0),
                    prefetchable,
                });
                index += 1;
            }
            1 => {
                bars[index] = Some(PciBar {
                    index: index as u8,
                    kind: PciBarKind::MemoryBelow1M,
                    base_address: u64::from(raw & 0x000F_FFF0),
                    prefetchable,
                });
                index += 1;
            }
            2 if index + 1 < slot_count => {
                let base_address = (u64::from(registers[index + 1]) << 32)
                    | u64::from(raw & 0xFFFF_FFF0);
                bars[index] = Some(PciBar {
                    index: index as u8,
                    kind: PciBarKind::Memory64,
                    base_address,
                    prefetchable,
                });
                // The next dword is the upper half of this BAR, not another BAR.
                index += 2;
            }
            // Reserved memory types and malformed 64-bit BARs in the final slot
            // are ignored without touching configuration space beyond the header.
            _ => index += 1,
        }
    }

    bars
}

fn read_bars(function: *const u8, header_type: u8) -> [Option<PciBar>; 6] {
    let slot_count = bar_slot_count(header_type);
    let mut registers = [0u32; 6];
    for (index, register) in registers.iter_mut().enumerate().take(slot_count) {
        *register = unsafe { read_config_u32(function, 0x10 + index * size_of::<u32>()) };
    }

    decode_bars(header_type, registers)
}

/// Exercises I/O, 32-bit, below-1-MiB, 64-bit, reserved, and bridge BAR layouts.
pub fn bar_decode_self_test() -> bool {
    let endpoint = decode_bars(
        0x80, // Multifunction standard endpoint; header type is masked to 0.
        [
            0x0000_C001, // I/O BAR at 0xC000.
            0xFEA0_0008, // Prefetchable 32-bit memory BAR.
            0x0000_0004, // 64-bit memory BAR, low dword.
            0x0000_0012, // 64-bit memory BAR, high dword.
            0x000A_B002, // Below-1-MiB memory BAR.
            0x0000_0006, // Reserved memory BAR type.
        ],
    );
    let endpoint_valid = endpoint[0].is_some_and(|bar| {
        bar.index == 0 && bar.kind == PciBarKind::Io && bar.base_address == 0xC000
    }) && endpoint[1].is_some_and(|bar| {
        bar.index == 1
            && bar.kind == PciBarKind::Memory32
            && bar.base_address == 0xFEA0_0000
            && bar.prefetchable
    }) && endpoint[2].is_some_and(|bar| {
        bar.index == 2
            && bar.kind == PciBarKind::Memory64
            && bar.base_address == 0x12_0000_0000
    }) && endpoint[3].is_none()
        && endpoint[4].is_some_and(|bar| {
            bar.kind == PciBarKind::MemoryBelow1M && bar.base_address == 0xAB000
        })
        && endpoint[5].is_none();

    let bridge = decode_bars(
        0x01,
        [0x0000_D001, 0xFEB0_0000, 0xFFFF_FFFF, 0xFFFF_FFFF, 0xFFFF_FFFF, 0xFFFF_FFFF],
    );
    let bridge_valid = bridge[0].is_some_and(|bar| bar.kind == PciBarKind::Io)
        && bridge[1].is_some_and(|bar| bar.kind == PciBarKind::Memory32)
        && bridge[2..].iter().all(|bar| bar.is_none());

    let malformed_64_bit = decode_bars(
        0x00,
        [0, 0, 0, 0, 0, 0x0000_0004], // 64-bit BAR cannot occupy the final slot alone.
    );
    let malformed_valid = malformed_64_bit.iter().all(|bar| bar.is_none());

    endpoint_valid && bridge_valid && malformed_valid
}

fn capability_index(pointer: u8) -> Option<u32> {
    if !(0x40..=0xFC).contains(&pointer) || pointer & 0x3 != 0 {
        return None;
    }

    Some(u32::from((pointer - 0x40) / 4))
}

fn decode_capability_chain(
    first_pointer: u8,
    mut read_header: impl FnMut(u8) -> u32,
) -> PciCapabilitySummary {
    let mut summary = PciCapabilitySummary::empty();
    let mut visited = 0u64;
    let mut pointer = first_pointer;

    while pointer != 0 {
        let Some(index) = capability_index(pointer) else {
            summary.chain_valid = false;
            break;
        };
        let bit = 1u64 << index;
        if visited & bit != 0 {
            summary.chain_valid = false;
            break;
        }
        visited |= bit;

        let header = read_header(pointer);
        let id = header as u8;
        let next = (header >> 8) as u8;
        if id == 0 || id == u8::MAX {
            summary.chain_valid = false;
            break;
        }

        summary.count += 1;
        match id {
            0x01 => summary.power_management_count += 1,
            0x05 => summary.msi_count += 1,
            0x10 => summary.pcie_count += 1,
            0x11 => summary.msix_count += 1,
            _ => {}
        }
        pointer = next;
    }

    summary
}

fn capability_pointer_offset(header_type: u8) -> Option<usize> {
    match header_type & 0x7F {
        0x00 | 0x01 => Some(0x34), // Endpoint or PCI-to-PCI bridge.
        0x02 => Some(0x14),        // CardBus bridge.
        _ => None,
    }
}

fn read_capability_summary(function: *const u8, header_type: u8) -> PciCapabilitySummary {
    let status = unsafe { read_config_u32(function, 0x04) };
    if status & (1 << 20) == 0 {
        return PciCapabilitySummary::empty();
    }

    let Some(pointer_offset) = capability_pointer_offset(header_type) else {
        return PciCapabilitySummary {
            chain_valid: false,
            ..PciCapabilitySummary::empty()
        };
    };
    let first_pointer = unsafe { read_config_u32(function, pointer_offset) } as u8;
    if first_pointer == 0 {
        return PciCapabilitySummary {
            chain_valid: false,
            ..PciCapabilitySummary::empty()
        };
    }

    decode_capability_chain(first_pointer, |pointer| unsafe {
        read_config_u32(function, usize::from(pointer))
    })
}

/// Validates conventional capability pointer bounds, decoding, and cycle detection.
pub fn capability_decode_self_test() -> bool {
    let mut headers = [0u32; 64];
    headers[0x40 / 4] = 0x01 | (0x48 << 8);
    headers[0x48 / 4] = 0x05 | (0x50 << 8);
    headers[0x50 / 4] = 0x10;

    let valid = decode_capability_chain(0x40, |pointer| headers[usize::from(pointer) / 4]);
    let valid_chain = valid.chain_valid
        && valid.count == 3
        && valid.power_management_count == 1
        && valid.msi_count == 1
        && valid.pcie_count == 1
        && valid.msix_count == 0;

    headers[0x40 / 4] = 0x05 | (0x40 << 8);
    let cyclic = decode_capability_chain(0x40, |pointer| headers[usize::from(pointer) / 4]);
    let cycle_detected = !cyclic.chain_valid && cyclic.count == 1 && cyclic.msi_count == 1;

    let misaligned = decode_capability_chain(0x41, |_| 0);
    let out_of_range = decode_capability_chain(0x3C, |_| 0);
    let last_slot = decode_capability_chain(0xFC, |_| 0x11);
    let no_list = PciCapabilitySummary::empty();

    valid_chain
        && cycle_detected
        && !misaligned.chain_valid
        && misaligned.count == 0
        && !out_of_range.chain_valid
        && out_of_range.count == 0
        && last_slot.chain_valid
        && last_slot.count == 1
        && last_slot.msix_count == 1
        && no_list.chain_valid
        && no_list.count == 0
}

fn extended_capability_index(offset: u16) -> Option<usize> {
    if !(0x100..=0x0FFC).contains(&offset) || offset & 0x3 != 0 {
        return None;
    }

    Some(usize::from(offset - 0x100) / 4)
}

fn is_absent_extended_capability_header(header: u32) -> bool {
    header == 0 || header == u32::MAX
}

fn decode_extended_capability_chain(
    first_offset: u16,
    first_header: u32,
    mut read_header: impl FnMut(u16) -> u32,
) -> PciExtendedCapabilitySummary {
    let mut summary = PciExtendedCapabilitySummary::empty();
    let mut visited = [0u64; EXTENDED_CAPABILITY_VISITED_WORDS];
    let mut offset = first_offset;
    let mut header = first_header;

    while offset != 0 {
        let Some(index) = extended_capability_index(offset) else {
            summary.chain_valid = false;
            break;
        };
        let word = index / 64;
        let bit = 1u64 << (index % 64);
        if visited[word] & bit != 0 {
            summary.chain_valid = false;
            break;
        }
        visited[word] |= bit;

        let id = (header & 0xFFFF) as u16;
        if id == 0 || id == u16::MAX {
            summary.chain_valid = false;
            break;
        }

        summary.count = summary.count.saturating_add(1);
        match id {
            0x0001 => summary.aer_count = summary.aer_count.saturating_add(1),
            0x0003 => summary.dsn_count = summary.dsn_count.saturating_add(1),
            0x000D => summary.acs_count = summary.acs_count.saturating_add(1),
            0x000E => summary.ari_count = summary.ari_count.saturating_add(1),
            0x000F => summary.ats_count = summary.ats_count.saturating_add(1),
            0x0010 => summary.sriov_count = summary.sriov_count.saturating_add(1),
            0x0015 => summary.resizable_bar_count = summary.resizable_bar_count.saturating_add(1),
            0x0018 => summary.ltr_count = summary.ltr_count.saturating_add(1),
            _ => {}
        }

        // Bits 21:20 are reserved; the next-offset field is masked with 0xFFC.
        let next = ((header >> 20) & 0x0FFC) as u16;
        if next == 0 {
            break;
        }
        if extended_capability_index(next).is_none() {
            summary.chain_valid = false;
            break;
        }

        offset = next;
        header = read_header(offset);
    }

    summary
}

fn read_extended_capability_summary(
    function: *const u8,
    conventional: PciCapabilitySummary,
) -> PciExtendedCapabilitySummary {
    // Extended capability space belongs to PCI Express functions. Avoid probing
    // offsets above the first 256 bytes on legacy PCI functions.
    if conventional.pcie_count == 0 {
        return PciExtendedCapabilitySummary::empty();
    }

    let first_header = unsafe { read_config_u32(function, 0x100) };
    if is_absent_extended_capability_header(first_header) {
        return PciExtendedCapabilitySummary::empty();
    }

    decode_extended_capability_chain(0x100, first_header, |offset| unsafe {
        read_config_u32(function, usize::from(offset))
    })
}

/// Validates extended-capability bounds, IDs, terminating links, and cycles.
pub fn extended_capability_decode_self_test() -> bool {
    // Low two Next-pointer bits are reserved and ignored by the 0xFFC mask.
    let first_header = 0x0001 | (1 << 16) | (0x0123 << 20);
    let valid = decode_extended_capability_chain(0x0100, first_header, |offset| match offset {
        0x0120 => 0x0003 | (1 << 16) | (0x0180 << 20),
        0x0180 => 0x000D | (1 << 16),
        _ => u32::MAX,
    });
    let valid_chain = valid.chain_valid
        && valid.count == 3
        && valid.aer_count == 1
        && valid.dsn_count == 1
        && valid.acs_count == 1;

    let cyclic_header = 0x0001 | (1 << 16) | (0x0100 << 20);
    let cyclic = decode_extended_capability_chain(0x0100, cyclic_header, |_| cyclic_header);
    let cycle_detected = !cyclic.chain_valid && cyclic.count == 1 && cyclic.aer_count == 1;

    let invalid_next_header = 0x0001 | (1 << 16) | (0x0080 << 20);
    let invalid_next = decode_extended_capability_chain(0x0100, invalid_next_header, |_| 0);
    let invalid_offset_detected = !invalid_next.chain_valid && invalid_next.count == 1;

    let highest_offset = decode_extended_capability_chain(0x0FFC, 0x0018 | (1 << 16), |_| 0);
    let highest_offset_valid = highest_offset.chain_valid
        && highest_offset.count == 1
        && highest_offset.ltr_count == 1;

    let absent_zero = is_absent_extended_capability_header(0);
    let absent_ones = is_absent_extended_capability_header(u32::MAX);
    let invalid_unaligned = extended_capability_index(0x0101).is_none();
    let invalid_low = extended_capability_index(0x00FC).is_none();

    valid_chain
        && cycle_detected
        && invalid_offset_detected
        && highest_offset_valid
        && absent_zero
        && absent_ones
        && invalid_unaligned
        && invalid_low
}

#[inline]
fn function_offset(device: u8, function: u8) -> usize {
    (usize::from(device) << 15) | (usize::from(function) << 12)
}

fn bus_physical_address(segment: PciSegmentInfo, bus: u8) -> Result<u64, PciError> {
    if bus < segment.start_bus || bus > segment.end_bus {
        return Err(PciError::AddressOverflow);
    }

    segment
        .base_address
        .checked_add(u64::from(bus) << 20)
        .ok_or(PciError::AddressOverflow)
}

fn enqueue_bus(
    bus: u8,
    segment: PciSegmentInfo,
    queued: &mut [bool; BUS_COUNT],
    queue: &mut [u8; BUS_COUNT],
    queue_length: &mut usize,
) {
    if bus < segment.start_bus || bus > segment.end_bus || queued[usize::from(bus)] {
        return;
    }

    if *queue_length < queue.len() {
        queue[*queue_length] = bus;
        *queue_length += 1;
        queued[usize::from(bus)] = true;
    }
}

fn enumerate_segment(
    segment: PciSegmentInfo,
    window: &MappingWindow,
    state: &mut PciState,
) -> Result<(), PciError> {
    let mut queue = [0u8; BUS_COUNT];
    let mut queued = [false; BUS_COUNT];
    let mut queue_length = 0usize;
    let mut queue_position = 0usize;
    enqueue_bus(
        segment.start_bus,
        segment,
        &mut queued,
        &mut queue,
        &mut queue_length,
    );

    while queue_position < queue_length {
        let bus = queue[queue_position];
        queue_position += 1;

        let physical_address = bus_physical_address(segment, bus)?;
        let mapping = window
            .map_uncached(physical_address, ECAM_BUS_WINDOW_SIZE)
            .map_err(|_| PciError::MappingUnavailable)?;
        let bus_config = mapping.as_ptr();
        state.summary.bus_count = state.summary.bus_count.saturating_add(1);

        for device_number in 0..DEVICES_PER_BUS {
            let function_zero = unsafe {
                bus_config.add(function_offset(device_number, 0))
            };
            let identity = unsafe { read_config_u32(function_zero, 0x00) };
            if identity as u16 == u16::MAX {
                continue;
            }

            let header_register = unsafe { read_config_u32(function_zero, 0x0C) };
            let header_type = ((header_register >> 16) & 0xFF) as u8;
            let function_count = if header_type & 0x80 != 0 {
                FUNCTIONS_PER_DEVICE
            } else {
                1
            };

            for function_number in 0..function_count {
                let function = unsafe {
                    bus_config.add(function_offset(device_number, function_number))
                };
                let identity = unsafe { read_config_u32(function, 0x00) };
                let vendor_id = identity as u16;
                if vendor_id == u16::MAX {
                    continue;
                }

                if state.summary.device_count >= MAX_PCI_DEVICES {
                    return Err(PciError::DeviceCapacityReached);
                }

                let class_register = unsafe { read_config_u32(function, 0x08) };
                let header_register = unsafe { read_config_u32(function, 0x0C) };
                let header_type = ((header_register >> 16) & 0xFF) as u8;
                let class_code = (class_register >> 24) as u8;
                let subclass = (class_register >> 16) as u8;
                let bars = read_bars(function, header_type);
                let capabilities = read_capability_summary(function, header_type);
                let extended_capabilities =
                    read_extended_capability_summary(function, capabilities);
                state.summary.extended_capability_count = state
                    .summary
                    .extended_capability_count
                    .saturating_add(extended_capabilities.count);
                state.summary.aer_extended_capability_count = state
                    .summary
                    .aer_extended_capability_count
                    .saturating_add(extended_capabilities.aer_count);
                state.summary.dsn_extended_capability_count = state
                    .summary
                    .dsn_extended_capability_count
                    .saturating_add(extended_capabilities.dsn_count);
                state.summary.acs_extended_capability_count = state
                    .summary
                    .acs_extended_capability_count
                    .saturating_add(extended_capabilities.acs_count);
                state.summary.ari_extended_capability_count = state
                    .summary
                    .ari_extended_capability_count
                    .saturating_add(extended_capabilities.ari_count);
                state.summary.ats_extended_capability_count = state
                    .summary
                    .ats_extended_capability_count
                    .saturating_add(extended_capabilities.ats_count);
                state.summary.sriov_extended_capability_count = state
                    .summary
                    .sriov_extended_capability_count
                    .saturating_add(extended_capabilities.sriov_count);
                state.summary.resizable_bar_extended_capability_count = state
                    .summary
                    .resizable_bar_extended_capability_count
                    .saturating_add(extended_capabilities.resizable_bar_count);
                state.summary.ltr_extended_capability_count = state
                    .summary
                    .ltr_extended_capability_count
                    .saturating_add(extended_capabilities.ltr_count);
                if !extended_capabilities.chain_valid {
                    state.summary.malformed_extended_capability_chain_count = state
                        .summary
                        .malformed_extended_capability_chain_count
                        .saturating_add(1);
                }

                state.summary.capability_count = state
                    .summary
                    .capability_count
                    .saturating_add(u16::from(capabilities.count));
                state.summary.power_management_capability_count = state
                    .summary
                    .power_management_capability_count
                    .saturating_add(u16::from(capabilities.power_management_count));
                state.summary.msi_capability_count = state
                    .summary
                    .msi_capability_count
                    .saturating_add(u16::from(capabilities.msi_count));
                state.summary.msix_capability_count = state
                    .summary
                    .msix_capability_count
                    .saturating_add(u16::from(capabilities.msix_count));
                state.summary.pcie_capability_count = state
                    .summary
                    .pcie_capability_count
                    .saturating_add(u16::from(capabilities.pcie_count));
                if !capabilities.chain_valid {
                    state.summary.malformed_capability_chain_count = state
                        .summary
                        .malformed_capability_chain_count
                        .saturating_add(1);
                }

                for bar in bars.iter().flatten() {
                    state.summary.nonzero_bar_count =
                        state.summary.nonzero_bar_count.saturating_add(1);
                    match bar.kind {
                        PciBarKind::Io => {
                            state.summary.io_bar_count =
                                state.summary.io_bar_count.saturating_add(1);
                        }
                        PciBarKind::Memory32
                        | PciBarKind::MemoryBelow1M
                        | PciBarKind::Memory64 => {
                            state.summary.memory_bar_count =
                                state.summary.memory_bar_count.saturating_add(1);
                            if bar.kind == PciBarKind::Memory64 {
                                state.summary.memory_64_bar_count =
                                    state.summary.memory_64_bar_count.saturating_add(1);
                            }
                        }
                    }
                }

                let device_info = PciDevice {
                    segment_group: segment.segment_group,
                    bus,
                    device: device_number,
                    function: function_number,
                    config_bus_address: physical_address,
                    vendor_id,
                    device_id: (identity >> 16) as u16,
                    revision_id: class_register as u8,
                    programming_interface: (class_register >> 8) as u8,
                    subclass,
                    class_code,
                    header_type: header_type & 0x7F,
                    bars,
                    capabilities,
                    extended_capabilities,
                };
                let index = state.summary.device_count;
                state.devices[index] = Some(device_info);
                state.summary.device_count += 1;

                if class_code == 0x06 && subclass == 0x04 && header_type & 0x7F == 0x01 {
                    let bus_numbers = unsafe { read_config_u32(function, 0x18) };
                    let primary_bus = bus_numbers as u8;
                    let secondary_bus = (bus_numbers >> 8) as u8;
                    let subordinate_bus = (bus_numbers >> 16) as u8;

                    if primary_bus == bus
                        && secondary_bus > bus
                        && subordinate_bus >= secondary_bus
                        && subordinate_bus <= segment.end_bus
                    {
                        state.summary.bridge_count =
                            state.summary.bridge_count.saturating_add(1);
                        enqueue_bus(
                            secondary_bus,
                            segment,
                            &mut queued,
                            &mut queue,
                            &mut queue_length,
                        );
                    }
                }
            }
        }

        // The ECAM window is released before mapping the next bus.
        drop(mapping);
    }

    Ok(())
}

/// Enumerates PCI functions through firmware-described ECAM windows.
/// The scan starts at each segment's root bus and follows configured PCI-to-PCI
/// bridge secondary-bus numbers, avoiding reads from unclaimed bus ranges.
pub fn initialize(acpi_info: &AcpiInfo) -> Result<PciSummary, PciError> {
    let state = unsafe { &mut *PCI_STATE.0.get() };
    if state.initialized {
        return Err(PciError::AlreadyInitialized);
    }

    if !acpi_info.pci_mcfg_valid || acpi_info.pci_segment_count == 0 {
        state.initialized = true;
        return Ok(state.summary);
    }

    let result = (|| {
        let window = MappingWindow::new().map_err(|_| PciError::MappingUnavailable)?;
        for segment in acpi_info.pci_segments.iter().flatten() {
            state.summary.segment_count = state.summary.segment_count.saturating_add(1);
            enumerate_segment(*segment, &window, state)?;
        }
        Ok::<(), PciError>(())
    })();

    if let Err(error) = result {
        *state = PciState::new();
        return Err(error);
    }

    state.initialized = true;
    Ok(state.summary)
}

/// Returns a stable snapshot of the enumerated PCI inventory totals.
pub fn summary() -> PciSummary {
    let state = unsafe { &*PCI_STATE.0.get() };
    if state.initialized {
        state.summary
    } else {
        PciSummary::empty()
    }
}

/// Returns one copied device descriptor from the immutable boot-time inventory.
pub fn device(index: usize) -> Option<PciDevice> {
    let state = unsafe { &*PCI_STATE.0.get() };
    if !state.initialized || index >= state.summary.device_count {
        return None;
    }
    state.devices[index]
}
