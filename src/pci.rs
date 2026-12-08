use core::{cell::UnsafeCell, mem::size_of};

use crate::{
    acpi::{AcpiInfo, PciSegmentInfo},
    paging::MappingWindow,
    serial_write, serial_write_u64,
};

const MAX_PCI_DEVICES: usize = 256;
const MAX_PCI_CAPABILITIES: usize = 48;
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
pub struct PciCapability {
    pub id: u8,
    pub offset: u8,
    pub next: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PciDevice {
    pub segment_group: u16,
    pub bus: u8,
    pub device: u8,
    pub function: u8,
    pub vendor_id: u16,
    pub device_id: u16,
    pub revision_id: u8,
    pub programming_interface: u8,
    pub subclass: u8,
    pub class_code: u8,
    pub header_type: u8,
    pub bars: [Option<PciBar>; 6],
    pub capabilities: [Option<PciCapability>; MAX_PCI_CAPABILITIES],
    pub capability_count: u8,
    pub capability_chain_valid: bool,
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
    pub msi_capability_count: u16,
    pub msix_capability_count: u16,
    pub pcie_capability_count: u16,
    pub malformed_capability_chain_count: u16,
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
            msi_capability_count: 0,
            msix_capability_count: 0,
            pcie_capability_count: 0,
            malformed_capability_chain_count: 0,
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

fn capability_index(pointer: u8) -> Option<usize> {
    if !(0x40..=0xFC).contains(&pointer) || pointer & 0x3 != 0 {
        return None;
    }

    Some((usize::from(pointer) - 0x40) / 4)
}

fn claim_capability_pointer(
    visited: &mut [bool; MAX_PCI_CAPABILITIES],
    pointer: u8,
) -> Option<usize> {
    let index = capability_index(pointer)?;
    if visited[index] {
        return None;
    }

    visited[index] = true;
    Some(index)
}

/// Validates conventional capability pointer bounds and cycle detection.
pub fn capability_pointer_self_test() -> bool {
    let mut visited = [false; MAX_PCI_CAPABILITIES];
    claim_capability_pointer(&mut visited, 0x40) == Some(0)
        && claim_capability_pointer(&mut visited, 0xFC) == Some(47)
        && claim_capability_pointer(&mut visited, 0x40).is_none()
        && capability_index(0x41).is_none()
        && capability_index(0x3C).is_none()
        && capability_index(0xFF).is_none()
}

fn capability_pointer_offset(header_type: u8) -> Option<usize> {
    match header_type & 0x7F {
        0x00 | 0x01 => Some(0x34), // Endpoint or PCI-to-PCI bridge.
        0x02 => Some(0x14),        // CardBus bridge.
        _ => None,
    }
}

fn read_capabilities(
    function: *const u8,
    header_type: u8,
) -> ([Option<PciCapability>; MAX_PCI_CAPABILITIES], u8, bool) {
    let mut capabilities = [None; MAX_PCI_CAPABILITIES];
    let status = unsafe { read_config_u32(function, 0x04) };
    if status & (1 << 20) == 0 {
        return (capabilities, 0, true);
    }

    let Some(pointer_offset) = capability_pointer_offset(header_type) else {
        return (capabilities, 0, false);
    };
    let mut pointer = unsafe { read_config_u32(function, pointer_offset) } as u8;
    if pointer == 0 {
        return (capabilities, 0, false);
    }

    let mut visited = [false; MAX_PCI_CAPABILITIES];
    let mut count = 0usize;
    let mut valid = true;

    while pointer != 0 {
        if claim_capability_pointer(&mut visited, pointer).is_none() {
            valid = false;
            break;
        }

        let header = unsafe { read_config_u32(function, usize::from(pointer)) };
        let id = header as u8;
        let next = (header >> 8) as u8;
        if id == 0 || id == u8::MAX {
            valid = false;
            break;
        }

        capabilities[count] = Some(PciCapability {
            id,
            offset: pointer,
            next,
        });
        count += 1;
        pointer = next;
    }

    (capabilities, count as u8, valid)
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
                serial_write(b"PCI CAP BEGIN ");
                serial_write_u64(bus as u64);
                serial_write(b":");
                serial_write_u64(device_number as u64);
                serial_write(b".");
                serial_write_u64(function_number as u64);
                serial_write(b"\r\n");
                let (capabilities, capability_count, capability_chain_valid) =
                    read_capabilities(function, header_type);
                serial_write(b"PCI CAP END count=");
                serial_write_u64(capability_count as u64);
                serial_write(b" valid=");
                serial_write(if capability_chain_valid { b"yes" } else { b"no " });
                serial_write(b"\r\n");

                state.summary.capability_count = state
                    .summary
                    .capability_count
                    .saturating_add(u16::from(capability_count));
                if !capability_chain_valid {
                    state.summary.malformed_capability_chain_count = state
                        .summary
                        .malformed_capability_chain_count
                        .saturating_add(1);
                }
                for capability in capabilities.iter().flatten() {
                    match capability.id {
                        0x05 => {
                            state.summary.msi_capability_count =
                                state.summary.msi_capability_count.saturating_add(1);
                        }
                        0x10 => {
                            state.summary.pcie_capability_count =
                                state.summary.pcie_capability_count.saturating_add(1);
                        }
                        0x11 => {
                            state.summary.msix_capability_count =
                                state.summary.msix_capability_count.saturating_add(1);
                        }
                        _ => {}
                    }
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
                    vendor_id,
                    device_id: (identity >> 16) as u16,
                    revision_id: class_register as u8,
                    programming_interface: (class_register >> 8) as u8,
                    subclass,
                    class_code,
                    header_type: header_type & 0x7F,
                    bars,
                    capabilities,
                    capability_count,
                    capability_chain_valid,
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
