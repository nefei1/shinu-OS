use core::{
    arch::asm,
    cell::UnsafeCell,
    hint::spin_loop,
    mem::size_of,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU64, Ordering, fence},
};

use crate::{
    block::{BlockDevice, BlockDeviceInfo, BlockError, SECTOR_SIZE},
    clock, memory,
    paging::{MappedRange, MappingWindow},
    pci::{self, PciBarKind, PciConfigAccess, PciDevice},
    virtio_lifecycle::{RequestFailure, VirtioLifecycle},
};

const VIRTIO_VENDOR_ID: u16 = 0x1AF4;
const VIRTIO_BLK_LEGACY_DEVICE_ID: u16 = 0x1001;
const VIRTIO_BLK_MODERN_DEVICE_ID: u16 = 0x1042;

const PCI_STATUS_CAPABILITIES_LIST: u16 = 1 << 4;
const PCI_CAPABILITY_MSIX: u8 = 0x11;
const PCI_MSIX_CONTROL_ENABLE: u16 = 1 << 15;
const PCI_MSIX_CONTROL_FUNCTION_MASK: u16 = 1 << 14;
const PCI_MSIX_TABLE_ENTRY_SIZE: u32 = 16;
const PCI_MSIX_TABLE_VECTOR_MASK: u32 = 1;
const PCI_CAPABILITY_POINTER: u16 = 0x34;
const PCI_VENDOR_SPECIFIC_CAPABILITY: u8 = 0x09;
const PCI_CAPABILITY_MIN_OFFSET: u8 = 0x40;
const PCI_CAPABILITY_MAX_OFFSET: u8 = 0xFC;
const PCI_CAPABILITY_SLOTS: usize =
    ((PCI_CAPABILITY_MAX_OFFSET - PCI_CAPABILITY_MIN_OFFSET) / 4 + 1) as usize;

const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;
const PCI_VENDOR_CAP_MIN_LENGTH: u8 = 16;
const PCI_NOTIFY_CAP_MIN_LENGTH: u8 = 20;
const VIRTIO_COMMON_CFG_MIN_LENGTH: u32 = 56;
const VIRTIO_DEVICE_CFG_MIN_LENGTH: u32 = 8;
const VIRTIO_NOTIFY_CFG_MIN_LENGTH: u32 = 2;
const DMA_ADDRESS_LIMIT: u64 = 1u64 << 32;

const REG_HOST_FEATURES: u16 = 0x00;
const REG_GUEST_FEATURES: u16 = 0x04;
const REG_QUEUE_PFN: u16 = 0x08;
const REG_QUEUE_SIZE: u16 = 0x0C;
const REG_QUEUE_SELECT: u16 = 0x0E;
const REG_QUEUE_NOTIFY: u16 = 0x10;
const REG_DEVICE_STATUS: u16 = 0x12;
const REG_DEVICE_CONFIG_CAPACITY_LOW: u16 = 0x14;
const REG_DEVICE_CONFIG_CAPACITY_HIGH: u16 = 0x18;

const COMMON_DEVICE_FEATURE_SELECT: usize = 0x00;
const COMMON_DEVICE_FEATURE: usize = 0x04;
const COMMON_DRIVER_FEATURE_SELECT: usize = 0x08;
const COMMON_DRIVER_FEATURE: usize = 0x0C;
const COMMON_DEVICE_STATUS: usize = 0x14;
const COMMON_CONFIG_GENERATION: usize = 0x15;
const COMMON_QUEUE_SELECT: usize = 0x16;
const COMMON_QUEUE_SIZE: usize = 0x18;
const COMMON_QUEUE_MSIX_VECTOR: usize = 0x1A;
const COMMON_QUEUE_ENABLE: usize = 0x1C;
const COMMON_QUEUE_NOTIFY_OFF: usize = 0x1E;
const COMMON_QUEUE_DESC: usize = 0x20;
const COMMON_QUEUE_DRIVER: usize = 0x28;
const COMMON_QUEUE_DEVICE: usize = 0x30;

const PCI_COMMAND: u16 = 0x04;
const PCI_COMMAND_IO_SPACE: u16 = 1 << 0;
const PCI_COMMAND_MEMORY_SPACE: u16 = 1 << 1;
const PCI_COMMAND_BUS_MASTER: u16 = 1 << 2;
const MAX_VIRTIO_MMIO_REGION_SIZE: usize = 1024 * 1024;

const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;
const STATUS_DEVICE_NEEDS_RESET: u8 = 64;
const STATUS_FAILED: u8 = 128;
const STATUS_ERROR_MASK: u8 = STATUS_DEVICE_NEEDS_RESET | STATUS_FAILED;

const FEATURE_BLK_READ_ONLY: u32 = 1 << 5;
const FEATURE_BLK_FLUSH: u32 = 1 << 9;
const FEATURE_VERSION_1: u32 = 1 << 0;
const REQUEST_TYPE_FLUSH: u32 = 4;

const DESC_NEXT: u16 = 1;
const DESC_DEVICE_WRITE: u16 = 2;
const VIRTQ_AVAIL_F_NO_INTERRUPT: u16 = 1;

const QUEUE_ALIGNMENT: usize = 4096;
const MIN_QUEUE_SIZE: u16 = 4;
const REQUEST_DATA_OFFSET: usize = 64;
const IO_TIMEOUT_TICKS: u64 = 500;
const DEVICE_RESET_POLL_LIMIT: usize = 100_000;

/// Maximum number of contiguous sectors that fit in one request DMA page.
pub const MAX_TRANSFER_SECTORS: usize =
    (memory::PAGE_SIZE as usize - REQUEST_DATA_OFFSET) / SECTOR_SIZE;
const MAX_TRANSFER_BYTES: usize = MAX_TRANSFER_SECTORS * SECTOR_SIZE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PciMsixCapability {
    offset: u16,
    control: u16,
    table_bar: u8,
    table_offset: u32,
    table_entries: u16,
    pba_bar: u8,
    pba_offset: u32,
}

fn find_pci_msix_capability(config: &PciConfigAccess) -> Option<PciMsixCapability> {
    let status = config.read_u16(0x06)?;
    if status & PCI_STATUS_CAPABILITIES_LIST == 0 {
        return None;
    }

    let mut offset = config.read_u8(PCI_CAPABILITY_POINTER)?;
    let mut visited = [false; PCI_CAPABILITY_SLOTS];

    while offset != 0 {
        if !(PCI_CAPABILITY_MIN_OFFSET..=PCI_CAPABILITY_MAX_OFFSET).contains(&offset)
            || offset & 0x03 != 0
        {
            return None;
        }
        let slot = usize::from((offset - PCI_CAPABILITY_MIN_OFFSET) / 4);
        if visited[slot] {
            return None;
        }
        visited[slot] = true;

        let pointer = u16::from(offset);
        let id = config.read_u8(pointer)?;
        let next = config.read_u8(pointer + 1)?;

        if id == PCI_CAPABILITY_MSIX {
            // PCI MSI-X is a fixed 12-byte standard capability. Bytes +2..+3
            // are Message Control (including Table Size), not a cap_len field.
            if pointer.checked_add(12)? > 0x100 {
                return None;
            }

            let control = config.read_u16(pointer + 2)?;
            let table = config.read_u32(pointer + 4)?;
            let pba = config.read_u32(pointer + 8)?;
            let table_bar = (table & 0x7) as u8;
            let pba_bar = (pba & 0x7) as u8;
            let table_offset = table & !0x7;
            let pba_offset = pba & !0x7;
            let table_entries = (control & 0x07FF) + 1;

            if table_bar >= 6
                || pba_bar >= 6
                || table_offset
                    .checked_add(PCI_MSIX_TABLE_ENTRY_SIZE)
                    .is_none()
            {
                return None;
            }

            let pba_bytes = u32::from(table_entries).div_ceil(64).checked_mul(8)?;
            pba_offset.checked_add(pba_bytes)?;

            return Some(PciMsixCapability {
                offset: pointer,
                control,
                table_bar,
                table_offset,
                table_entries,
                pba_bar,
                pba_offset,
            });
        }

        if next != 0
            && (!(PCI_CAPABILITY_MIN_OFFSET..=PCI_CAPABILITY_MAX_OFFSET).contains(&next)
                || next & 0x03 != 0)
        {
            return None;
        }
        offset = next;
    }

    None
}

struct MsixState {
    config: PciConfigAccess,
    _table: MmioRegion,
    control_offset: u16,
}

impl Drop for MsixState {
    fn drop(&mut self) {
        if let Some(control) = self.config.read_u16(self.control_offset) {
            let disabled_and_masked =
                (control | PCI_MSIX_CONTROL_FUNCTION_MASK) & !PCI_MSIX_CONTROL_ENABLE;
            let _ = self
                .config
                .write_u16(self.control_offset, disabled_and_masked);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VirtioPciRegionCapability {
    bar: u8,
    offset: u32,
    length: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VirtioPciCapabilities {
    common: VirtioPciRegionCapability,
    notify: VirtioPciRegionCapability,
    device: VirtioPciRegionCapability,
    notify_multiplier: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VirtioPciCapabilityError {
    MissingCapabilityList,
    InvalidCapabilityPointer,
    InvalidCapabilityChain,
    InvalidVendorCapability,
    DuplicateCapability,
    MissingRequiredCapability,
}

fn read_u32_from_config<F>(read: &mut F, offset: u16) -> Option<u32>
where
    F: FnMut(u16) -> Option<u8>,
{
    let bytes = [
        read(offset)?,
        read(offset.checked_add(1)?)?,
        read(offset.checked_add(2)?)?,
        read(offset.checked_add(3)?)?,
    ];
    Some(u32::from_le_bytes(bytes))
}

fn decode_virtio_pci_capabilities<F>(
    status: u16,
    first_capability: u8,
    mut read: F,
) -> Result<VirtioPciCapabilities, VirtioPciCapabilityError>
where
    F: FnMut(u16) -> Option<u8>,
{
    if status & PCI_STATUS_CAPABILITIES_LIST == 0 {
        return Err(VirtioPciCapabilityError::MissingCapabilityList);
    }

    if first_capability != 0 && first_capability & 0x03 != 0 {
        return Err(VirtioPciCapabilityError::InvalidCapabilityPointer);
    }

    let mut offset = first_capability;
    let mut visited = [false; PCI_CAPABILITY_SLOTS];
    let mut common = None;
    let mut notify = None;
    let mut device = None;
    let mut notify_multiplier = None;

    while offset != 0 {
        if !(PCI_CAPABILITY_MIN_OFFSET..=PCI_CAPABILITY_MAX_OFFSET).contains(&offset)
            || offset & 0x03 != 0
        {
            return Err(VirtioPciCapabilityError::InvalidCapabilityPointer);
        }

        let slot = usize::from((offset - PCI_CAPABILITY_MIN_OFFSET) / 4);
        if visited[slot] {
            return Err(VirtioPciCapabilityError::InvalidCapabilityChain);
        }
        visited[slot] = true;

        let pointer = u16::from(offset);
        let id = read(pointer).ok_or(VirtioPciCapabilityError::InvalidCapabilityChain)?;
        let next = read(pointer + 1).ok_or(VirtioPciCapabilityError::InvalidCapabilityChain)?;

        if id == PCI_VENDOR_SPECIFIC_CAPABILITY {
            let capability_length =
                read(pointer + 2).ok_or(VirtioPciCapabilityError::InvalidVendorCapability)?;
            let capability_type =
                read(pointer + 3).ok_or(VirtioPciCapabilityError::InvalidVendorCapability)?;

            let capability_end = pointer
                .checked_add(u16::from(capability_length))
                .ok_or(VirtioPciCapabilityError::InvalidVendorCapability)?;
            if capability_length < PCI_VENDOR_CAP_MIN_LENGTH || capability_end > 0x100 {
                return Err(VirtioPciCapabilityError::InvalidVendorCapability);
            }

            if matches!(
                capability_type,
                VIRTIO_PCI_CAP_COMMON_CFG | VIRTIO_PCI_CAP_NOTIFY_CFG | VIRTIO_PCI_CAP_DEVICE_CFG
            ) {
                let bar =
                    read(pointer + 4).ok_or(VirtioPciCapabilityError::InvalidVendorCapability)?;
                let region_offset = read_u32_from_config(&mut read, pointer + 8)
                    .ok_or(VirtioPciCapabilityError::InvalidVendorCapability)?;
                let region_length = read_u32_from_config(&mut read, pointer + 12)
                    .ok_or(VirtioPciCapabilityError::InvalidVendorCapability)?;
                if bar >= 6
                    || region_length == 0
                    || region_offset.checked_add(region_length).is_none()
                {
                    return Err(VirtioPciCapabilityError::InvalidVendorCapability);
                }

                let region = VirtioPciRegionCapability {
                    bar,
                    offset: region_offset,
                    length: region_length,
                };

                match capability_type {
                    VIRTIO_PCI_CAP_COMMON_CFG => {
                        if common.is_some() {
                            return Err(VirtioPciCapabilityError::DuplicateCapability);
                        }
                        if region_length < VIRTIO_COMMON_CFG_MIN_LENGTH || region_offset & 0x03 != 0
                        {
                            return Err(VirtioPciCapabilityError::InvalidVendorCapability);
                        }
                        common = Some(region);
                    }
                    VIRTIO_PCI_CAP_NOTIFY_CFG => {
                        if notify.is_some() {
                            return Err(VirtioPciCapabilityError::DuplicateCapability);
                        }
                        if capability_length < PCI_NOTIFY_CAP_MIN_LENGTH
                            || region_length < VIRTIO_NOTIFY_CFG_MIN_LENGTH
                            || region_offset & 0x01 != 0
                        {
                            return Err(VirtioPciCapabilityError::InvalidVendorCapability);
                        }
                        let multiplier = read_u32_from_config(&mut read, pointer + 16)
                            .ok_or(VirtioPciCapabilityError::InvalidVendorCapability)?;
                        // VirtIO allows zero (shared notification address) or
                        // an even power-of-two byte stride.
                        if multiplier != 0 && (multiplier < 2 || !multiplier.is_power_of_two()) {
                            return Err(VirtioPciCapabilityError::InvalidVendorCapability);
                        }
                        notify = Some(region);
                        notify_multiplier = Some(multiplier);
                    }
                    VIRTIO_PCI_CAP_DEVICE_CFG => {
                        if device.is_some() {
                            return Err(VirtioPciCapabilityError::DuplicateCapability);
                        }
                        if region_length < VIRTIO_DEVICE_CFG_MIN_LENGTH || region_offset & 0x03 != 0
                        {
                            return Err(VirtioPciCapabilityError::InvalidVendorCapability);
                        }
                        device = Some(region);
                    }
                    _ => {}
                }
            }
        }

        if next != 0
            && (!(PCI_CAPABILITY_MIN_OFFSET..=PCI_CAPABILITY_MAX_OFFSET).contains(&next)
                || next & 0x03 != 0)
        {
            return Err(VirtioPciCapabilityError::InvalidCapabilityPointer);
        }
        offset = next;
    }

    Ok(VirtioPciCapabilities {
        common: common.ok_or(VirtioPciCapabilityError::MissingRequiredCapability)?,
        notify: notify.ok_or(VirtioPciCapabilityError::MissingRequiredCapability)?,
        device: device.ok_or(VirtioPciCapabilityError::MissingRequiredCapability)?,
        notify_multiplier: notify_multiplier
            .ok_or(VirtioPciCapabilityError::MissingRequiredCapability)?,
    })
}

fn find_virtio_pci_capabilities(
    config: &PciConfigAccess,
) -> Result<VirtioPciCapabilities, VirtioPciCapabilityError> {
    let status = config
        .read_u16(0x06)
        .ok_or(VirtioPciCapabilityError::InvalidCapabilityChain)?;
    let first = config
        .read_u8(PCI_CAPABILITY_POINTER)
        .ok_or(VirtioPciCapabilityError::InvalidCapabilityChain)?;

    decode_virtio_pci_capabilities(status, first, |offset| config.read_u8(offset))
}

/// Validates the PCI vendor-capability chain and required modern VirtIO regions.
pub fn capability_decode_self_test() -> bool {
    let mut config = [0u8; 256];
    config[0x06..0x08].copy_from_slice(&PCI_STATUS_CAPABILITIES_LIST.to_le_bytes());
    config[usize::from(PCI_CAPABILITY_POINTER)] = 0x40;

    fn add_cap(
        config: &mut [u8; 256],
        offset: usize,
        next: u8,
        capability_type: u8,
        bar: u8,
        region_offset: u32,
        region_length: u32,
    ) {
        config[offset] = PCI_VENDOR_SPECIFIC_CAPABILITY;
        config[offset + 1] = next;
        config[offset + 2] = if capability_type == VIRTIO_PCI_CAP_NOTIFY_CFG {
            PCI_NOTIFY_CAP_MIN_LENGTH
        } else {
            PCI_VENDOR_CAP_MIN_LENGTH
        };
        config[offset + 3] = capability_type;
        config[offset + 4] = bar;
        config[offset + 8..offset + 12].copy_from_slice(&region_offset.to_le_bytes());
        config[offset + 12..offset + 16].copy_from_slice(&region_length.to_le_bytes());
        if capability_type == VIRTIO_PCI_CAP_NOTIFY_CFG {
            config[offset + 16..offset + 20].copy_from_slice(&4u32.to_le_bytes());
        }
    }

    add_cap(
        &mut config,
        0x40,
        0x54,
        VIRTIO_PCI_CAP_COMMON_CFG,
        0,
        0x100,
        56,
    );
    add_cap(
        &mut config,
        0x54,
        0x68,
        VIRTIO_PCI_CAP_NOTIFY_CFG,
        2,
        0x200,
        4096,
    );
    add_cap(&mut config, 0x68, 0, VIRTIO_PCI_CAP_DEVICE_CFG, 4, 0x400, 8);
    let valid = decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
        config.get(usize::from(offset)).copied()
    });
    let valid_chain = valid.is_ok_and(|caps| {
        caps.common.bar == 0
            && caps.common.offset == 0x100
            && caps.notify.bar == 2
            && caps.notify.length == 4096
            && caps.device.bar == 4
            && caps.notify_multiplier == 4
    });

    config[0x55] = 0x40;
    let cycle_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::InvalidCapabilityChain);

    config[0x55] = 0x68;
    config[0x69] = 0xA1;
    let invalid_pointer_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::InvalidCapabilityPointer);

    config[0x69] = 0;
    config[0x42] = 15;
    let short_capability_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::InvalidVendorCapability);

    let unaligned_head_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x41, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::InvalidCapabilityPointer);
    let missing_list_detected =
        decode_virtio_pci_capabilities(0, 0x40, |offset| config.get(usize::from(offset)).copied())
            == Err(VirtioPciCapabilityError::MissingCapabilityList);

    add_cap(
        &mut config,
        0x40,
        0x54,
        VIRTIO_PCI_CAP_COMMON_CFG,
        0,
        0x100,
        56,
    );
    add_cap(
        &mut config,
        0x54,
        0x68,
        VIRTIO_PCI_CAP_NOTIFY_CFG,
        2,
        0x200,
        4096,
    );
    add_cap(&mut config, 0x68, 0, VIRTIO_PCI_CAP_DEVICE_CFG, 4, 0x400, 8);
    config[0x57] = VIRTIO_PCI_CAP_COMMON_CFG;
    let duplicate_common_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::DuplicateCapability);

    add_cap(
        &mut config,
        0x40,
        0x54,
        VIRTIO_PCI_CAP_COMMON_CFG,
        0,
        0x100,
        56,
    );
    add_cap(
        &mut config,
        0x54,
        0x68,
        VIRTIO_PCI_CAP_NOTIFY_CFG,
        2,
        0x200,
        4096,
    );
    add_cap(&mut config, 0x68, 0, VIRTIO_PCI_CAP_DEVICE_CFG, 4, 0x400, 8);
    config[0x44] = 6;
    let invalid_bar_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::InvalidVendorCapability);

    add_cap(
        &mut config,
        0x40,
        0x54,
        VIRTIO_PCI_CAP_COMMON_CFG,
        0,
        0x100,
        56,
    );
    add_cap(
        &mut config,
        0x54,
        0x68,
        VIRTIO_PCI_CAP_NOTIFY_CFG,
        2,
        0x200,
        4096,
    );
    add_cap(&mut config, 0x68, 0, VIRTIO_PCI_CAP_DEVICE_CFG, 4, 0x400, 8);
    config[0x48..0x4C].copy_from_slice(&u32::MAX.to_le_bytes());
    let overflowing_region_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::InvalidVendorCapability);

    add_cap(
        &mut config,
        0x40,
        0x54,
        VIRTIO_PCI_CAP_COMMON_CFG,
        0,
        0x100,
        56,
    );
    add_cap(
        &mut config,
        0x54,
        0x68,
        VIRTIO_PCI_CAP_NOTIFY_CFG,
        2,
        0x200,
        4096,
    );
    add_cap(&mut config, 0x68, 0, VIRTIO_PCI_CAP_DEVICE_CFG, 4, 0x400, 8);
    config[0x54 + 16..0x54 + 20].copy_from_slice(&0u32.to_le_bytes());
    let zero_multiplier_accepted =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        })
        .is_ok_and(|caps| caps.notify_multiplier == 0);

    config[0x54 + 16..0x54 + 20].copy_from_slice(&1u32.to_le_bytes());
    let invalid_multiplier_detected =
        decode_virtio_pci_capabilities(PCI_STATUS_CAPABILITIES_LIST, 0x40, |offset| {
            config.get(usize::from(offset)).copied()
        }) == Err(VirtioPciCapabilityError::InvalidVendorCapability);

    valid_chain
        && cycle_detected
        && invalid_pointer_detected
        && short_capability_detected
        && unaligned_head_detected
        && missing_list_detected
        && duplicate_common_detected
        && invalid_bar_detected
        && overflowing_region_detected
        && zero_multiplier_accepted
        && invalid_multiplier_detected
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VirtioBlockError {
    AlreadyInitialized,
    PciMappingUnavailable,
    PciConfigurationUnavailable,
    InvalidIoBar,
    InvalidMmioBar,
    InvalidModernCapability,
    ModernFeatureNotSupported,
    MmioMappingUnavailable,
    DmaUnavailable,
    InvalidQueue,
    DeviceRejected,
    InvalidDeviceCapacity,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqueueDescriptor {
    address: u64,
    length: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqueueUsedElement {
    id: u32,
    length: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BlockRequestHeader {
    request_type: u32,
    reserved: u32,
    sector: u64,
}

struct DmaRegion {
    pointer: NonNull<u8>,
    page_count: usize,
    physical_address: u64,
}

impl DmaRegion {
    fn allocate(page_count: usize) -> Result<Self, VirtioBlockError> {
        let pointer = memory::allocate_zeroed_pages_below(page_count, DMA_ADDRESS_LIMIT)
            .ok_or(VirtioBlockError::DmaUnavailable)?;
        let virtual_address = pointer.as_ptr() as u64;
        let release_pages = || {
            for index in 0..page_count {
                let page = unsafe {
                    NonNull::new_unchecked(pointer.as_ptr().add(index * memory::PAGE_SIZE as usize))
                };
                let _ = unsafe { memory::free_page(page) };
            }
        };
        let Some(physical_address) = crate::paging::current_translation(virtual_address)
            .ok()
            .flatten()
        else {
            release_pages();
            return Err(VirtioBlockError::DmaUnavailable);
        };
        let Some(expected_physical_address) = virtual_address.checked_sub(memory::hhdm_offset())
        else {
            release_pages();
            return Err(VirtioBlockError::DmaUnavailable);
        };
        if physical_address != expected_physical_address {
            release_pages();
            return Err(VirtioBlockError::DmaUnavailable);
        }
        let Some(length) = (page_count as u64).checked_mul(memory::PAGE_SIZE) else {
            release_pages();
            return Err(VirtioBlockError::DmaUnavailable);
        };
        let Some(end) = physical_address.checked_add(length) else {
            release_pages();
            return Err(VirtioBlockError::DmaUnavailable);
        };

        let mut contiguous = physical_address != 0
            && physical_address & (memory::PAGE_SIZE - 1) == 0
            && end <= DMA_ADDRESS_LIMIT;
        for index in 1..page_count {
            let Some(page_offset) = (index as u64).checked_mul(memory::PAGE_SIZE) else {
                contiguous = false;
                break;
            };
            let Some(expected) = physical_address.checked_add(page_offset) else {
                contiguous = false;
                break;
            };
            let Some(page_virtual) = virtual_address.checked_add(page_offset) else {
                contiguous = false;
                break;
            };
            if crate::paging::current_translation(page_virtual)
                .ok()
                .flatten()
                != Some(expected)
            {
                contiguous = false;
                break;
            }
        }

        if !contiguous {
            release_pages();
            return Err(VirtioBlockError::DmaUnavailable);
        }

        Ok(Self {
            pointer,
            page_count,
            physical_address,
        })
    }

    fn physical_address(&self) -> Result<u64, VirtioBlockError> {
        Ok(self.physical_address)
    }
}

#[cfg(feature = "smp-test-hooks")]
pub fn dma_ownership_self_test() -> bool {
    let baseline = memory::allocated_page_count();

    let confirmed_queue = match DmaRegion::allocate(1) {
        Ok(region) => region,
        Err(_) => return false,
    };
    let confirmed_request = match DmaRegion::allocate(1) {
        Ok(region) => region,
        Err(_) => return false,
    };
    if memory::allocated_page_count() != baseline + 2 {
        return false;
    }
    if VirtioLifecycle::may_reclaim_dma(true) {
        drop(confirmed_queue);
        drop(confirmed_request);
    } else {
        core::mem::forget(confirmed_queue);
        core::mem::forget(confirmed_request);
        return false;
    }
    if memory::allocated_page_count() != baseline {
        return false;
    }

    let unconfirmed_queue = match DmaRegion::allocate(1) {
        Ok(region) => region,
        Err(_) => return false,
    };
    let unconfirmed_request = match DmaRegion::allocate(1) {
        Ok(region) => region,
        Err(_) => return false,
    };
    let quarantined_addresses = [
        unconfirmed_queue.pointer.as_ptr() as usize,
        unconfirmed_request.pointer.as_ptr() as usize,
    ];
    if VirtioLifecycle::may_reclaim_dma(false) {
        drop(unconfirmed_queue);
        drop(unconfirmed_request);
        return false;
    }
    core::mem::forget(unconfirmed_queue);
    core::mem::forget(unconfirmed_request);
    if memory::allocated_page_count() != baseline + 2
        || quarantined_addresses
            .iter()
            .any(|&address| memory::page_is_reclaimed_for_test(address))
    {
        return false;
    }

    let first_replacement = match memory::allocate_zeroed_page() {
        Some(page) => page,
        None => return false,
    };
    if quarantined_addresses.contains(&(first_replacement.as_ptr() as usize)) {
        // Never return a page still owned by the unconfirmed DMA regions.
        return false;
    }
    let second_replacement = match memory::allocate_zeroed_page() {
        Some(page) => page,
        None => {
            unsafe {
                let _ = memory::free_page(first_replacement);
            }
            return false;
        }
    };
    if quarantined_addresses.contains(&(second_replacement.as_ptr() as usize)) {
        let _ = unsafe { memory::free_page(first_replacement) };
        // Keep the matched frame allocated; it is still owned by the device.
        return false;
    }
    let first_released = unsafe { memory::free_page(first_replacement).is_ok() };
    let second_released = unsafe { memory::free_page(second_replacement).is_ok() };
    first_released && second_released && memory::allocated_page_count() == baseline + 2
}

#[cfg(feature = "smp-test-hooks")]
fn dma_test_snapshot(device: &VirtioBlock) -> Option<([usize; 16], usize)> {
    let queue = device.queue.as_ref()?;
    let request = device.request.as_ref()?;
    let total_pages = queue.page_count.checked_add(request.page_count)?;
    if total_pages > 16 {
        return None;
    }

    let mut addresses = [0usize; 16];
    let mut index = 0usize;
    for region in [queue, request] {
        for page_index in 0..region.page_count {
            let offset = page_index.checked_mul(memory::PAGE_SIZE as usize)?;
            addresses[index] = (region.pointer.as_ptr() as usize).checked_add(offset)?;
            index += 1;
        }
    }

    Some((addresses, total_pages))
}

/// Exercises a real read request with its used-ring completion suppressed
/// until the normal finite request deadline. It then verifies reset-confirmed
/// reclamation and reset-unconfirmed quarantine using the active driver.
#[cfg(feature = "smp-test-hooks")]
pub fn request_timeout_and_dma_self_test() -> bool {
    let (first_dma_addresses, first_dma_pages, first_request, first_retry) = {
        let _guard = DeviceLockGuard::acquire();
        let Some(device) = (unsafe { (*DEVICE.0.get()).as_mut() }) else {
            return false;
        };
        let Some((addresses, dma_pages)) = dma_test_snapshot(device) else {
            return false;
        };

        SUPPRESS_NEXT_COMPLETION_FOR_TEST.store(true, Ordering::Release);
        let mut output = [0u8; SECTOR_SIZE];
        let request = device.read_sectors(0, &mut output);
        let retry = device.read_sectors(0, &mut output);
        (addresses, dma_pages, request, retry)
    };

    if !matches!(first_request, Err(BlockError::Timeout))
        || !matches!(first_retry, Err(BlockError::NotReady))
    {
        return false;
    }

    let allocated_before_drop = memory::allocated_page_count();
    let first_device = {
        let _guard = DeviceLockGuard::acquire();
        unsafe { (*DEVICE.0.get()).take() }
    };
    let Some(first_device) = first_device else {
        return false;
    };
    drop(first_device);
    if memory::allocated_page_count().checked_add(first_dma_pages) != Some(allocated_before_drop)
        || first_dma_addresses[..first_dma_pages]
            .iter()
            .any(|&address| !memory::page_is_reclaimed_for_test(address))
    {
        return false;
    }
    crate::serial_write(b"SHINU_VIRTIO_REQUEST_TIMEOUT_FAIL_CLOSED_OK\r\n");
    crate::serial_write(b"SHINU_VIRTIO_RESET_ACK_DMA_RELEASE_OK\r\n");

    if !matches!(initialize(), Ok(Some(_))) {
        return false;
    }

    let (quarantined_addresses, dma_pages, second_request, second_retry) = {
        let _guard = DeviceLockGuard::acquire();
        let Some(device) = (unsafe { (*DEVICE.0.get()).as_mut() }) else {
            return false;
        };
        let Some((addresses, dma_pages)) = dma_test_snapshot(device) else {
            return false;
        };

        SUPPRESS_NEXT_COMPLETION_FOR_TEST.store(true, Ordering::Release);
        let mut output = [0u8; SECTOR_SIZE];
        let request = device.read_sectors(0, &mut output);
        let retry = device.read_sectors(0, &mut output);
        (addresses, dma_pages, request, retry)
    };

    if !matches!(second_request, Err(BlockError::Timeout))
        || !matches!(second_retry, Err(BlockError::NotReady))
    {
        return false;
    }

    let allocated_before_unconfirmed_drop = memory::allocated_page_count();
    FORCE_RESET_UNACKNOWLEDGED_FOR_TEST.store(true, Ordering::Release);
    let second_device = {
        let _guard = DeviceLockGuard::acquire();
        unsafe { (*DEVICE.0.get()).take() }
    };
    let Some(second_device) = second_device else {
        return false;
    };
    drop(second_device);
    if memory::allocated_page_count() != allocated_before_unconfirmed_drop
        || quarantined_addresses[..dma_pages]
            .iter()
            .any(|&address| memory::page_is_reclaimed_for_test(address))
    {
        return false;
    }

    let mut replacements = [None; 16];
    let mut no_reuse = true;
    for index in 0..dma_pages {
        let Some(page) = memory::allocate_zeroed_page() else {
            for page in replacements.into_iter().flatten() {
                let _ = unsafe { memory::free_page(page) };
            }
            return false;
        };
        if quarantined_addresses[..dma_pages].contains(&(page.as_ptr() as usize)) {
            // Do not free a replacement that aliases DMA memory still owned by the device.
            no_reuse = false;
            break;
        }
        replacements[index] = Some(page);
    }

    let mut replacements_released = true;
    for page in replacements.into_iter().flatten() {
        if unsafe { memory::free_page(page) }.is_err() {
            replacements_released = false;
        }
    }

    let passed = no_reuse
        && replacements_released
        && memory::allocated_page_count() == allocated_before_unconfirmed_drop;
    if passed {
        crate::serial_write(b"SHINU_VIRTIO_RESET_TIMEOUT_DMA_QUARANTINE_OK\r\n");
    }
    passed
}

#[cfg(feature = "smp-test-hooks")]
fn reset_active_device_and_verify_dma_reclaimed_for_test() -> bool {
    let (addresses, page_count) = {
        let _guard = DeviceLockGuard::acquire();
        let Some(device) = (unsafe { (*DEVICE.0.get()).as_ref() }) else {
            return false;
        };
        let Some(snapshot) = dma_test_snapshot(device) else {
            return false;
        };
        snapshot
    };

    if addresses[..page_count]
        .iter()
        .any(|&address| memory::page_is_reclaimed_for_test(address))
    {
        return false;
    }

    let retired = {
        let _guard = DeviceLockGuard::acquire();
        unsafe { (*DEVICE.0.get()).take() }
    };
    let Some(retired) = retired else {
        return false;
    };
    drop(retired);

    addresses[..page_count]
        .iter()
        .all(|&address| memory::page_is_reclaimed_for_test(address))
}

/// Injects notification and used-ring corruption against the active device.
/// Every failure must latch the driver, require a reset, and reclaim DMA only
/// after the device acknowledges that reset. The successful request first
/// proves that timer ticks and MSI-X delivery continue while DEVICE_LOCK is held.
#[cfg(feature = "smp-test-hooks")]
pub fn request_fault_injection_self_test() -> bool {
    let msix_was_enabled = msix_enabled();
    let interrupts_before = completion_interrupt_count();

    WAIT_FOR_TIMER_TICK_AFTER_COMPLETION_FOR_TEST.store(true, Ordering::Release);
    let tick_before = clock::ticks();
    let mut output = [0u8; SECTOR_SIZE];
    if read_sectors(0, &mut output).is_err()
        || clock::ticks().wrapping_sub(tick_before) == 0
        || (msix_was_enabled && completion_interrupt_count() <= interrupts_before)
    {
        return false;
    }

    FORCE_NOTIFICATION_FAILURE_FOR_TEST.store(true, Ordering::Release);
    let notification_failure = read_sectors(0, &mut output);
    let notification_retry = read_sectors(0, &mut output);
    if !matches!(notification_failure, Err(BlockError::DeviceError))
        || !matches!(notification_retry, Err(BlockError::NotReady))
        || !reset_active_device_and_verify_dma_reclaimed_for_test()
        || !matches!(initialize(), Ok(Some(_)))
        || (msix_was_enabled && !enable_msix_interrupts())
    {
        return false;
    }
    crate::serial_write(b"SHINU_VIRTIO_NOTIFICATION_FAILURE_RESET_RELEASE_OK\r\n");

    FORCE_INVALID_COMPLETION_ID_FOR_TEST.store(true, Ordering::Release);
    let invalid_completion = read_sectors(0, &mut output);
    let invalid_retry = read_sectors(0, &mut output);
    if !matches!(
        invalid_completion,
        Err(BlockError::InvalidCompletionId(u32::MAX))
    ) || !matches!(invalid_retry, Err(BlockError::NotReady))
        || !reset_active_device_and_verify_dma_reclaimed_for_test()
        || !matches!(initialize(), Ok(Some(_)))
        || (msix_was_enabled && !enable_msix_interrupts())
    {
        return false;
    }
    crate::serial_write(b"SHINU_VIRTIO_INVALID_COMPLETION_RESET_RELEASE_OK\r\n");
    true
}

impl Drop for DmaRegion {
    fn drop(&mut self) {
        for index in 0..self.page_count {
            let pointer = unsafe {
                self.pointer
                    .as_ptr()
                    .add(index * memory::PAGE_SIZE as usize)
            };
            if let Some(page) = NonNull::new(pointer) {
                let _ = unsafe { memory::free_page(page) };
            }
        }
    }
}

fn device_status_is_operational(status: u8) -> bool {
    status & STATUS_DRIVER_OK != 0 && status & STATUS_ERROR_MASK == 0
}

/// Verifies the driver accepts only a ready device and rejects reset/error states.
pub fn status_contract_self_test() -> bool {
    device_status_is_operational(STATUS_DRIVER_OK)
        && !device_status_is_operational(0)
        && !device_status_is_operational(STATUS_DRIVER_OK | STATUS_DEVICE_NEEDS_RESET)
        && !device_status_is_operational(STATUS_DRIVER_OK | STATUS_FAILED)
}

struct DeviceResetGuard<'a> {
    transport: &'a VirtioTransport,
    armed: bool,
}

impl Drop for DeviceResetGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.transport.reset();
        }
    }
}

struct VirtioBlock {
    transport: VirtioTransport,
    info: BlockDeviceInfo,
    queue: Option<DmaRegion>,
    request: Option<DmaRegion>,
    queue_size: u16,
    descriptor_bytes: usize,
    used_ring_offset: usize,
    available_index: u16,
    used_index: u16,
    requests_submitted: u64,
    lifecycle: VirtioLifecycle,
}

impl VirtioBlock {
    fn queue_dma(&self) -> &DmaRegion {
        self.queue.as_ref().expect("active VirtIO queue DMA region")
    }

    fn request_dma(&self) -> &DmaRegion {
        self.request
            .as_ref()
            .expect("active VirtIO request DMA region")
    }

    fn enable_queue_interrupts(&self) {
        let available_ring = unsafe {
            self.queue_dma()
                .pointer
                .as_ptr()
                .add(self.descriptor_bytes)
                .cast::<u16>()
        };
        let flags = u16::from_le(unsafe { available_ring.read_volatile() });
        unsafe {
            available_ring.write_volatile((flags & !VIRTQ_AVAIL_F_NO_INTERRUPT).to_le());
        }
        fence(Ordering::Release);
    }

    fn ensure_operational(&mut self) -> Result<(), BlockError> {
        if !self.lifecycle.is_ready() {
            return Err(BlockError::NotReady);
        }

        let status = self.transport.read_status();
        if !device_status_is_operational(status) {
            // The device may still own an in-flight descriptor. Latch the
            // failure so no queue or request memory is reused.
            self.lifecycle.record_failure(RequestFailure::DeviceStatus);
            return Err(BlockError::DeviceError);
        }

        Ok(())
    }
}

impl Drop for VirtioBlock {
    fn drop(&mut self) {
        let reset_acknowledged = self.transport.reset();
        if VirtioLifecycle::may_reclaim_dma(reset_acknowledged) {
            // The device has acknowledged reset and can no longer access DMA.
            drop(self.queue.take());
            drop(self.request.take());
        } else {
            // Keep DMA pages reserved if reset completion cannot be proven.
            // Releasing either region could let the device DMA into reused RAM.
            if let Some(queue) = self.queue.take() {
                core::mem::forget(queue);
            }
            if let Some(request) = self.request.take() {
                core::mem::forget(request);
            }
        }
    }
}

struct DeviceSlot(UnsafeCell<Option<VirtioBlock>>);

// Access is serialized by DEVICE_LOCK across all CPUs.
unsafe impl Sync for DeviceSlot {}

static DEVICE: DeviceSlot = DeviceSlot(UnsafeCell::new(None));
static DEVICE_LOCK: AtomicBool = AtomicBool::new(false);
static WRITE_GENERATION: AtomicU64 = AtomicU64::new(0);
static FLUSHED_WRITE_GENERATION: AtomicU64 = AtomicU64::new(0);
static COMPLETION_PENDING: AtomicBool = AtomicBool::new(false);
static COMPLETION_INTERRUPT_COUNT: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "smp-test-hooks")]
static SUPPRESS_NEXT_COMPLETION_FOR_TEST: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static FORCE_RESET_UNACKNOWLEDGED_FOR_TEST: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static FORCE_NOTIFICATION_FAILURE_FOR_TEST: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static FORCE_INVALID_COMPLETION_ID_FOR_TEST: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "smp-test-hooks")]
static WAIT_FOR_TIMER_TICK_AFTER_COMPLETION_FOR_TEST: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "smp-test-hooks")]
fn wait_for_timer_tick_after_completion_for_test() -> bool {
    if !WAIT_FOR_TIMER_TICK_AFTER_COMPLETION_FOR_TEST.swap(false, Ordering::AcqRel) {
        return true;
    }

    // The request owner deliberately holds DEVICE_LOCK and disables task
    // preemption here, but timer interrupts must still be able to advance the
    // global clock. Halt between checks instead of monopolizing a vCPU with a
    // long spin loop; this also avoids starving the virtual timer under SMP
    // QEMU when both guest CPUs are busy.
    let start_tick = clock::ticks();
    for _ in 0..1_000_000 {
        if clock::ticks() != start_tick {
            return true;
        }
        unsafe {
            asm!("sti; hlt", options(nomem, nostack));
        }
    }
    false
}

/// Interrupt entry point for the dedicated VirtIO block MSI-X vector.
///
/// Keep this path lock-free and allocation-free: it only records the event.
/// The request owner consumes the notification and validates the used ring.
pub fn handle_completion_interrupt() {
    COMPLETION_INTERRUPT_COUNT.fetch_add(1, Ordering::Relaxed);
    COMPLETION_PENDING.store(true, Ordering::Release);
}

/// Number of queue-completion MSI-X interrupts observed since boot.
pub fn completion_interrupt_count() -> u64 {
    COMPLETION_INTERRUPT_COUNT.load(Ordering::Acquire)
}

struct DeviceLockGuard {
    // Drop releases the preemption guard after the device lock itself.
    _preemption: crate::scheduler::PreemptionGuard,
}

impl DeviceLockGuard {
    fn acquire() -> Self {
        // Timer interrupts continue to advance the timeout clock while task
        // switching is deferred for the duration of a device transaction.
        let preemption = crate::scheduler::PreemptionGuard::new();
        while DEVICE_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }

        Self {
            _preemption: preemption,
        }
    }

    fn acquire_bounded(timeout_ticks: u64) -> Result<Self, BlockError> {
        let preemption = crate::scheduler::PreemptionGuard::new();
        #[cfg(feature = "smp-test-hooks")]
        if !crate::power::storage_mutations_allowed()
            && crate::power::take_test_fault(crate::power::PowerTestFault::BlockLockTimeout)
        {
            return Err(BlockError::LockTimeout);
        }
        let deadline = clock::ticks().saturating_add(timeout_ticks);
        loop {
            if DEVICE_LOCK
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(Self {
                    _preemption: preemption,
                });
            }
            if clock::ticks() >= deadline {
                return Err(BlockError::LockTimeout);
            }
            spin_loop();
        }
    }
}

impl Drop for DeviceLockGuard {
    fn drop(&mut self) {
        DEVICE_LOCK.store(false, Ordering::Release);
    }
}

#[inline]
fn io_read_u8(port: u16) -> u8 {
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
fn io_read_u16(port: u16) -> u16 {
    let value: u16;
    unsafe {
        asm!(
            "in ax, dx",
            in("dx") port,
            out("ax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
    u16::from_le(value)
}

#[inline]
fn io_read_u32(port: u16) -> u32 {
    let value: u32;
    unsafe {
        asm!(
            "in eax, dx",
            in("dx") port,
            out("eax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
    u32::from_le(value)
}

#[inline]
fn io_write_u8(port: u16, value: u8) {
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
fn io_write_u16(port: u16, value: u16) {
    unsafe {
        asm!(
            "out dx, ax",
            in("dx") port,
            in("ax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

#[inline]
fn io_write_u32(port: u16, value: u32) {
    unsafe {
        asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") value,
            options(nomem, nostack, preserves_flags),
        );
    }
}

struct MmioRegion {
    mapping: MappedRange,
    length: usize,
}

impl MmioRegion {
    fn map(
        device: &PciDevice,
        capability: VirtioPciRegionCapability,
    ) -> Result<Self, VirtioBlockError> {
        let bar = device
            .bars
            .iter()
            .flatten()
            .find(|bar| bar.index == capability.bar)
            .ok_or(VirtioBlockError::InvalidMmioBar)?;
        if !matches!(bar.kind, PciBarKind::Memory32 | PciBarKind::Memory64) || bar.base_address == 0
        {
            return Err(VirtioBlockError::InvalidMmioBar);
        }

        let length = usize::try_from(capability.length)
            .map_err(|_| VirtioBlockError::InvalidModernCapability)?;
        if length == 0 || length > MAX_VIRTIO_MMIO_REGION_SIZE {
            return Err(VirtioBlockError::InvalidModernCapability);
        }

        let physical_address = bar
            .base_address
            .checked_add(u64::from(capability.offset))
            .ok_or(VirtioBlockError::InvalidMmioBar)?;
        physical_address
            .checked_add(u64::from(capability.length))
            .ok_or(VirtioBlockError::InvalidMmioBar)?;

        let window = MappingWindow::new().map_err(|_| VirtioBlockError::MmioMappingUnavailable)?;
        let mapping = window
            .map_uncached(physical_address, length)
            .map_err(|_| VirtioBlockError::MmioMappingUnavailable)?;

        Ok(Self { mapping, length })
    }

    fn register_pointer(&self, offset: usize, size: usize, alignment: usize) -> Option<*mut u8> {
        if alignment == 0 || !alignment.is_power_of_two() || offset & (alignment - 1) != 0 {
            return None;
        }
        let end = offset.checked_add(size)?;
        if end > self.length {
            return None;
        }
        let pointer = unsafe { self.mapping.as_ptr().add(offset) as *mut u8 };
        if pointer as usize & (alignment - 1) != 0 {
            return None;
        }
        Some(pointer)
    }

    fn read_u8(&self, offset: usize) -> Option<u8> {
        let pointer = self.register_pointer(offset, size_of::<u8>(), 1)?;
        Some(unsafe { pointer.read_volatile() })
    }

    fn read_u16(&self, offset: usize) -> Option<u16> {
        let pointer = self.register_pointer(offset, size_of::<u16>(), 2)?;
        Some(u16::from_le(unsafe {
            pointer.cast::<u16>().read_volatile()
        }))
    }

    fn read_u32(&self, offset: usize) -> Option<u32> {
        let pointer = self.register_pointer(offset, size_of::<u32>(), 4)?;
        Some(u32::from_le(unsafe {
            pointer.cast::<u32>().read_volatile()
        }))
    }

    fn read_u64_pair(&self, low_offset: usize) -> Option<u64> {
        let high_offset = low_offset.checked_add(size_of::<u32>())?;
        let low = self.read_u32(low_offset)?;
        let high = self.read_u32(high_offset)?;
        Some((u64::from(high) << 32) | u64::from(low))
    }

    fn write_u8(&self, offset: usize, value: u8) -> bool {
        let Some(pointer) = self.register_pointer(offset, size_of::<u8>(), 1) else {
            return false;
        };
        unsafe { pointer.write_volatile(value) };
        true
    }

    fn write_u16(&self, offset: usize, value: u16) -> bool {
        let Some(pointer) = self.register_pointer(offset, size_of::<u16>(), 2) else {
            return false;
        };
        unsafe { pointer.cast::<u16>().write_volatile(value.to_le()) };
        true
    }

    fn write_u32(&self, offset: usize, value: u32) -> bool {
        let Some(pointer) = self.register_pointer(offset, size_of::<u32>(), 4) else {
            return false;
        };
        unsafe { pointer.cast::<u32>().write_volatile(value.to_le()) };
        true
    }

    fn write_u64_pair(&self, low_offset: usize, value: u64) -> bool {
        let Some(high_offset) = low_offset.checked_add(size_of::<u32>()) else {
            return false;
        };
        // The common config ABI defines each queue address as adjacent
        // little-endian 32-bit low/high registers.
        self.write_u32(low_offset, value as u32)
            && self.write_u32(high_offset, (value >> 32) as u32)
    }
}

struct ModernVirtioPci {
    pci_device: PciDevice,
    common: MmioRegion,
    notify: MmioRegion,
    device: MmioRegion,
    notify_multiplier: u32,
    msix: Option<MsixState>,
}

impl ModernVirtioPci {
    fn map(
        device: &PciDevice,
        capabilities: VirtioPciCapabilities,
    ) -> Result<Self, VirtioBlockError> {
        Ok(Self {
            pci_device: *device,
            common: MmioRegion::map(device, capabilities.common)?,
            notify: MmioRegion::map(device, capabilities.notify)?,
            device: MmioRegion::map(device, capabilities.device)?,
            notify_multiplier: capabilities.notify_multiplier,
            msix: None,
        })
    }

    fn enable_msix(&mut self, local_apic_id: u8) -> bool {
        if self.msix.is_some() {
            return true;
        }

        let Ok(window) = MappingWindow::new() else {
            return false;
        };
        let Ok(config) = pci::open_config(&self.pci_device, &window) else {
            return false;
        };
        let Some(capability) = find_pci_msix_capability(&config) else {
            return false;
        };
        if capability.table_entries == 0 {
            return false;
        }

        let Some(table_bar) = self
            .pci_device
            .bars
            .iter()
            .flatten()
            .find(|bar| bar.index == capability.table_bar)
        else {
            return false;
        };
        let Some(pba_bar) = self
            .pci_device
            .bars
            .iter()
            .flatten()
            .find(|bar| bar.index == capability.pba_bar)
        else {
            return false;
        };
        if !matches!(table_bar.kind, PciBarKind::Memory32 | PciBarKind::Memory64)
            || !matches!(pba_bar.kind, PciBarKind::Memory32 | PciBarKind::Memory64)
            || table_bar.base_address == 0
            || pba_bar.base_address == 0
        {
            return false;
        }

        let pba_bytes = u32::from(capability.table_entries).div_ceil(64) * 8;
        if pba_bar
            .base_address
            .checked_add(u64::from(capability.pba_offset))
            .and_then(|base| base.checked_add(u64::from(pba_bytes)))
            .is_none()
        {
            return false;
        }

        let table_capability = VirtioPciRegionCapability {
            bar: capability.table_bar,
            offset: capability.table_offset,
            length: PCI_MSIX_TABLE_ENTRY_SIZE,
        };
        let Ok(table) = MmioRegion::map(&self.pci_device, table_capability) else {
            return false;
        };

        let control_offset = capability.offset + 2;
        let masked_control =
            capability.control | PCI_MSIX_CONTROL_ENABLE | PCI_MSIX_CONTROL_FUNCTION_MASK;
        if !config.write_u16(control_offset, masked_control)
            || config.read_u16(control_offset).is_none_or(|value| {
                value & (PCI_MSIX_CONTROL_ENABLE | PCI_MSIX_CONTROL_FUNCTION_MASK)
                    != (PCI_MSIX_CONTROL_ENABLE | PCI_MSIX_CONTROL_FUNCTION_MASK)
            })
        {
            return false;
        }

        let message_address = 0xFEE0_0000u64 | (u64::from(local_apic_id) << 12);
        let vector = u32::from(crate::interrupts::VIRTIO_BLOCK_VECTOR);
        if !table.write_u32(12, PCI_MSIX_TABLE_VECTOR_MASK)
            || !table.write_u32(0, message_address as u32)
            || !table.write_u32(4, (message_address >> 32) as u32)
            || !table.write_u32(8, vector)
            || table.read_u32(0) != Some(message_address as u32)
            || table.read_u32(4) != Some((message_address >> 32) as u32)
            || table.read_u32(8) != Some(vector)
            || !self.common.write_u16(COMMON_QUEUE_SELECT, 0)
            || !self.common.write_u16(COMMON_QUEUE_MSIX_VECTOR, 0)
            || self.common.read_u16(COMMON_QUEUE_MSIX_VECTOR) != Some(0)
            || !table.write_u32(12, 0)
            || table.read_u32(12) != Some(0)
        {
            let _ = config.write_u16(control_offset, masked_control & !PCI_MSIX_CONTROL_ENABLE);
            let _ = self.common.write_u16(COMMON_QUEUE_MSIX_VECTOR, u16::MAX);
            return false;
        }

        let enabled_control = masked_control & !PCI_MSIX_CONTROL_FUNCTION_MASK;
        if !config.write_u16(control_offset, enabled_control)
            || config.read_u16(control_offset).is_none_or(|value| {
                value & (PCI_MSIX_CONTROL_ENABLE | PCI_MSIX_CONTROL_FUNCTION_MASK)
                    != PCI_MSIX_CONTROL_ENABLE
            })
        {
            let _ = table.write_u32(12, PCI_MSIX_TABLE_VECTOR_MASK);
            let _ = config.write_u16(
                control_offset,
                enabled_control & !PCI_MSIX_CONTROL_ENABLE | PCI_MSIX_CONTROL_FUNCTION_MASK,
            );
            let _ = self.common.write_u16(COMMON_QUEUE_MSIX_VECTOR, u16::MAX);
            return false;
        }

        self.msix = Some(MsixState {
            config,
            _table: table,
            control_offset,
        });
        true
    }

    const fn msix_enabled(&self) -> bool {
        self.msix.is_some()
    }

    fn read_capacity(&self) -> Option<u64> {
        for _ in 0..8 {
            let generation_before = self.common.read_u8(COMMON_CONFIG_GENERATION)?;
            let low = self.device.read_u32(0)?;
            let high = self.device.read_u32(4)?;
            let generation_after = self.common.read_u8(COMMON_CONFIG_GENERATION)?;
            if generation_before == generation_after {
                return Some((u64::from(high) << 32) | u64::from(low));
            }
        }
        None
    }

    fn notify_queue(&self, queue_index: u16) -> bool {
        let Some(queue_notify_offset) = self.common.read_u16(COMMON_QUEUE_NOTIFY_OFF) else {
            return false;
        };
        let byte_offset =
            u64::from(queue_notify_offset).checked_mul(u64::from(self.notify_multiplier));
        let Some(byte_offset) = byte_offset.and_then(|value| usize::try_from(value).ok()) else {
            return false;
        };
        self.notify.write_u16(byte_offset, queue_index)
    }

    fn configure_queue(
        &self,
        queue_size: u16,
        descriptor_address: u64,
        driver_address: u64,
        device_address: u64,
    ) -> bool {
        if !self.common.write_u16(COMMON_QUEUE_SIZE, queue_size)
            || !self.common.write_u16(COMMON_QUEUE_MSIX_VECTOR, u16::MAX)
            || !self
                .common
                .write_u64_pair(COMMON_QUEUE_DESC, descriptor_address)
            || !self
                .common
                .write_u64_pair(COMMON_QUEUE_DRIVER, driver_address)
            || !self
                .common
                .write_u64_pair(COMMON_QUEUE_DEVICE, device_address)
        {
            return false;
        }

        if self.common.read_u16(COMMON_QUEUE_SIZE) != Some(queue_size)
            || self.common.read_u64_pair(COMMON_QUEUE_DESC) != Some(descriptor_address)
            || self.common.read_u64_pair(COMMON_QUEUE_DRIVER) != Some(driver_address)
            || self.common.read_u64_pair(COMMON_QUEUE_DEVICE) != Some(device_address)
        {
            return false;
        }

        self.common.write_u16(COMMON_QUEUE_ENABLE, 1)
            && self.common.read_u16(COMMON_QUEUE_ENABLE) == Some(1)
    }
}

enum VirtioTransport {
    LegacyIo { io_base: u16 },
    ModernPci(ModernVirtioPci),
}

impl VirtioTransport {
    fn read_status(&self) -> u8 {
        match self {
            Self::LegacyIo { io_base } => io_read_u8(*io_base + REG_DEVICE_STATUS),
            Self::ModernPci(modern) => modern
                .common
                .read_u8(COMMON_DEVICE_STATUS)
                .unwrap_or(STATUS_FAILED),
        }
    }

    fn write_status(&self, status: u8) -> bool {
        match self {
            Self::LegacyIo { io_base } => {
                io_write_u8(*io_base + REG_DEVICE_STATUS, status);
                true
            }
            Self::ModernPci(modern) => modern.common.write_u8(COMMON_DEVICE_STATUS, status),
        }
    }

    fn reset(&self) -> bool {
        #[cfg(feature = "smp-test-hooks")]
        if FORCE_RESET_UNACKNOWLEDGED_FOR_TEST.swap(false, Ordering::AcqRel) {
            return crate::virtio_lifecycle::reset_device(
                || self.write_status(0),
                || 1,
                DEVICE_RESET_POLL_LIMIT,
            );
        }

        crate::virtio_lifecycle::reset_device(
            || self.write_status(0),
            || self.read_status(),
            DEVICE_RESET_POLL_LIMIT,
        )
    }

    fn read_device_features(&self, selector: u32) -> Option<u32> {
        match self {
            Self::LegacyIo { io_base } => {
                if selector == 0 {
                    Some(io_read_u32(*io_base + REG_HOST_FEATURES))
                } else {
                    Some(0)
                }
            }
            Self::ModernPci(modern) => {
                if !modern
                    .common
                    .write_u32(COMMON_DEVICE_FEATURE_SELECT, selector)
                {
                    return None;
                }
                modern.common.read_u32(COMMON_DEVICE_FEATURE)
            }
        }
    }

    fn write_driver_features(&self, selector: u32, features: u32) -> bool {
        match self {
            Self::LegacyIo { io_base } => {
                if selector != 0 {
                    return features == 0;
                }
                io_write_u32(*io_base + REG_GUEST_FEATURES, features);
                true
            }
            Self::ModernPci(modern) => {
                modern
                    .common
                    .write_u32(COMMON_DRIVER_FEATURE_SELECT, selector)
                    && modern.common.write_u32(COMMON_DRIVER_FEATURE, features)
            }
        }
    }

    fn select_queue_zero(&self) -> bool {
        match self {
            Self::LegacyIo { io_base } => {
                io_write_u16(*io_base + REG_QUEUE_SELECT, 0);
                true
            }
            Self::ModernPci(modern) => modern.common.write_u16(COMMON_QUEUE_SELECT, 0),
        }
    }

    fn queue_size(&self) -> Option<u16> {
        match self {
            Self::LegacyIo { io_base } => Some(io_read_u16(*io_base + REG_QUEUE_SIZE)),
            Self::ModernPci(modern) => modern.common.read_u16(COMMON_QUEUE_SIZE),
        }
    }

    fn queue_is_unconfigured(&self) -> bool {
        match self {
            Self::LegacyIo { io_base } => io_read_u32(*io_base + REG_QUEUE_PFN) == 0,
            Self::ModernPci(modern) => modern.common.read_u16(COMMON_QUEUE_ENABLE) == Some(0),
        }
    }

    fn configure_queue(
        &self,
        queue_size: u16,
        queue_page_number: u32,
        descriptor_address: u64,
        driver_address: u64,
        device_address: u64,
    ) -> bool {
        match self {
            Self::LegacyIo { io_base } => {
                io_write_u32(*io_base + REG_QUEUE_PFN, queue_page_number);
                io_read_u32(*io_base + REG_QUEUE_PFN) == queue_page_number
            }
            Self::ModernPci(modern) => modern.configure_queue(
                queue_size,
                descriptor_address,
                driver_address,
                device_address,
            ),
        }
    }

    fn capacity_sectors(&self) -> Option<u64> {
        match self {
            Self::LegacyIo { io_base } => {
                let capacity = read_capacity(*io_base);
                (capacity != 0).then_some(capacity)
            }
            Self::ModernPci(modern) => modern.read_capacity().filter(|capacity| *capacity != 0),
        }
    }

    fn notify_queue(&self, queue_index: u16) -> bool {
        match self {
            Self::LegacyIo { io_base } => {
                io_write_u16(*io_base + REG_QUEUE_NOTIFY, queue_index);
                true
            }
            Self::ModernPci(modern) => modern.notify_queue(queue_index),
        }
    }

    fn enable_msix(&mut self, local_apic_id: u8) -> bool {
        match self {
            Self::LegacyIo { .. } => false,
            Self::ModernPci(modern) => modern.enable_msix(local_apic_id),
        }
    }

    const fn msix_enabled(&self) -> bool {
        match self {
            Self::LegacyIo { .. } => false,
            Self::ModernPci(modern) => modern.msix_enabled(),
        }
    }

    const fn is_modern(&self) -> bool {
        matches!(self, Self::ModernPci(_))
    }
}

fn choose_queue_size(maximum: u16) -> Option<u16> {
    // The legacy PCI transport exposes a read-only Queue Size register.
    // It has no mechanism to negotiate a smaller queue, so the complete
    // device-reported queue must be represented in guest memory.
    (maximum >= MIN_QUEUE_SIZE && maximum.is_power_of_two()).then_some(maximum)
}

fn queue_layout(queue_size: u16) -> Option<(usize, usize)> {
    let descriptor_bytes = usize::from(queue_size).checked_mul(size_of::<VirtqueueDescriptor>())?;
    let available_bytes = 6usize.checked_add(usize::from(queue_size).checked_mul(2)?)?;
    let used_unaligned = descriptor_bytes.checked_add(available_bytes)?;
    let used_ring_offset =
        used_unaligned.checked_add(QUEUE_ALIGNMENT - 1)? & !(QUEUE_ALIGNMENT - 1);
    let used_bytes = 6usize
        .checked_add(usize::from(queue_size).checked_mul(size_of::<VirtqueueUsedElement>())?)?;
    let total_bytes = used_ring_offset.checked_add(used_bytes)?;
    let rounded_bytes = total_bytes.checked_add(QUEUE_ALIGNMENT - 1)?;
    let queue_pages = rounded_bytes / QUEUE_ALIGNMENT;

    Some((used_ring_offset, queue_pages))
}

fn find_io_base(device: &PciDevice) -> Result<u16, VirtioBlockError> {
    let bar = device
        .bars
        .iter()
        .flatten()
        .find(|bar| bar.kind == PciBarKind::Io)
        .ok_or(VirtioBlockError::InvalidIoBar)?;

    let base = u16::try_from(bar.base_address).map_err(|_| VirtioBlockError::InvalidIoBar)?;
    if base == 0
        || base
            .checked_add(REG_DEVICE_CONFIG_CAPACITY_HIGH + 4)
            .is_none()
    {
        return Err(VirtioBlockError::InvalidIoBar);
    }

    Ok(base)
}

fn enable_pci_io_and_bus_master(config: &PciConfigAccess) -> Result<(), VirtioBlockError> {
    let command = config
        .read_u16(PCI_COMMAND)
        .ok_or(VirtioBlockError::PciConfigurationUnavailable)?;
    let enabled = command | PCI_COMMAND_IO_SPACE | PCI_COMMAND_BUS_MASTER;

    if !config.write_u16(PCI_COMMAND, enabled) {
        return Err(VirtioBlockError::PciConfigurationUnavailable);
    }

    let readback = config
        .read_u16(PCI_COMMAND)
        .ok_or(VirtioBlockError::PciConfigurationUnavailable)?;
    if readback & (PCI_COMMAND_IO_SPACE | PCI_COMMAND_BUS_MASTER)
        != (PCI_COMMAND_IO_SPACE | PCI_COMMAND_BUS_MASTER)
    {
        return Err(VirtioBlockError::DeviceRejected);
    }

    Ok(())
}

fn enable_pci_memory_and_bus_master(config: &PciConfigAccess) -> Result<(), VirtioBlockError> {
    let command = config
        .read_u16(PCI_COMMAND)
        .ok_or(VirtioBlockError::PciConfigurationUnavailable)?;
    let required = PCI_COMMAND_MEMORY_SPACE | PCI_COMMAND_BUS_MASTER;
    if !config.write_u16(PCI_COMMAND, command | required) {
        return Err(VirtioBlockError::PciConfigurationUnavailable);
    }

    let readback = config
        .read_u16(PCI_COMMAND)
        .ok_or(VirtioBlockError::PciConfigurationUnavailable)?;
    if readback & required != required {
        return Err(VirtioBlockError::DeviceRejected);
    }

    Ok(())
}

impl VirtioBlock {
    fn initialize(transport: VirtioTransport) -> Result<Self, VirtioBlockError> {
        if !transport.reset() {
            return Err(VirtioBlockError::DeviceRejected);
        }

        let mut reset_guard = DeviceResetGuard {
            transport: &transport,
            armed: true,
        };

        if !transport.write_status(STATUS_ACKNOWLEDGE)
            || !transport.write_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER)
        {
            return Err(VirtioBlockError::DeviceRejected);
        }
        let driver_status = transport.read_status();
        if driver_status & (STATUS_ACKNOWLEDGE | STATUS_DRIVER)
            != (STATUS_ACKNOWLEDGE | STATUS_DRIVER)
            || driver_status & STATUS_ERROR_MASK != 0
        {
            return Err(VirtioBlockError::DeviceRejected);
        }

        let modern = transport.is_modern();
        let host_features_low = transport
            .read_device_features(0)
            .ok_or(VirtioBlockError::DeviceRejected)?;
        let host_features_high = transport
            .read_device_features(1)
            .ok_or(VirtioBlockError::DeviceRejected)?;
        if modern && host_features_high & FEATURE_VERSION_1 == 0 {
            return Err(VirtioBlockError::ModernFeatureNotSupported);
        }

        let negotiated_features_low =
            host_features_low & (FEATURE_BLK_READ_ONLY | FEATURE_BLK_FLUSH);
        let negotiated_features_high = if modern { FEATURE_VERSION_1 } else { 0 };
        if !transport.write_driver_features(0, negotiated_features_low)
            || !transport.write_driver_features(1, negotiated_features_high)
        {
            return Err(VirtioBlockError::DeviceRejected);
        }

        if modern {
            if !transport.write_status(STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK) {
                return Err(VirtioBlockError::DeviceRejected);
            }
            let features_status = transport.read_status();
            if features_status & STATUS_FEATURES_OK == 0 || features_status & STATUS_ERROR_MASK != 0
            {
                return Err(VirtioBlockError::DeviceRejected);
            }
        }

        if !transport.select_queue_zero() || !transport.queue_is_unconfigured() {
            return Err(VirtioBlockError::InvalidQueue);
        }
        let maximum_queue_size = transport
            .queue_size()
            .ok_or(VirtioBlockError::InvalidQueue)?;
        let queue_size =
            choose_queue_size(maximum_queue_size).ok_or(VirtioBlockError::InvalidQueue)?;
        let (used_ring_offset, queue_pages) =
            queue_layout(queue_size).ok_or(VirtioBlockError::InvalidQueue)?;

        let queue = DmaRegion::allocate(queue_pages)?;
        let request = DmaRegion::allocate(1)?;
        let queue_physical = queue.physical_address()?;
        let queue_page_number = u32::try_from(queue_physical / memory::PAGE_SIZE)
            .map_err(|_| VirtioBlockError::DmaUnavailable)?;
        let descriptor_bytes = usize::from(queue_size) * size_of::<VirtqueueDescriptor>();
        let driver_address = queue_physical
            .checked_add(
                u64::try_from(descriptor_bytes).map_err(|_| VirtioBlockError::DmaUnavailable)?,
            )
            .ok_or(VirtioBlockError::DmaUnavailable)?;
        let device_address = queue_physical
            .checked_add(
                u64::try_from(used_ring_offset).map_err(|_| VirtioBlockError::DmaUnavailable)?,
            )
            .ok_or(VirtioBlockError::DmaUnavailable)?;

        // No queue is active until it is explicitly configured below. Once
        // the guard is disarmed, VirtioBlock owns transport reset and DMA.
        reset_guard.armed = false;
        drop(reset_guard);

        let mut device = Self {
            transport,
            info: BlockDeviceInfo {
                capacity_sectors: 0,
                device_read_only: negotiated_features_low & FEATURE_BLK_READ_ONLY != 0,
                flush_supported: negotiated_features_low & FEATURE_BLK_FLUSH != 0,
            },
            queue: Some(queue),
            request: Some(request),
            queue_size,
            descriptor_bytes,
            used_ring_offset,
            available_index: 0,
            used_index: 0,
            requests_submitted: 0,
            lifecycle: VirtioLifecycle::new(),
        };

        let available_ring = unsafe {
            device
                .queue_dma()
                .pointer
                .as_ptr()
                .add(device.descriptor_bytes)
                .cast::<u16>()
        };
        unsafe {
            // Start in polling mode; MSI-X is configured after APIC routing is ready.
            available_ring.write_volatile(VIRTQ_AVAIL_F_NO_INTERRUPT.to_le());
            available_ring.add(1).write_volatile(0);
        }

        if !device.transport.configure_queue(
            queue_size,
            queue_page_number,
            queue_physical,
            driver_address,
            device_address,
        ) {
            return Err(VirtioBlockError::InvalidQueue);
        }

        let capacity = device
            .transport
            .capacity_sectors()
            .ok_or(VirtioBlockError::InvalidDeviceCapacity)?;
        device.info.capacity_sectors = capacity;
        device.used_index = device.read_used_index();

        let ready_status = STATUS_ACKNOWLEDGE
            | STATUS_DRIVER
            | if modern { STATUS_FEATURES_OK } else { 0 }
            | STATUS_DRIVER_OK;
        if !device.transport.write_status(ready_status) {
            return Err(VirtioBlockError::DeviceRejected);
        }
        let device_status = device.transport.read_status();
        if !device_status_is_operational(device_status)
            || (modern && device_status & STATUS_FEATURES_OK == 0)
        {
            return Err(VirtioBlockError::DeviceRejected);
        }

        Ok(device)
    }
    fn wait_for_request_completion(
        &mut self,
        start_tick: u64,
        force_timeout: bool,
    ) -> Result<(), BlockError> {
        let saved_flags: u64;
        unsafe {
            asm!("pushfq", "pop {}", out(reg) saved_flags, options(preserves_flags));
        }
        let interrupts_were_enabled = saved_flags & (1 << 9) != 0;
        let restore_interrupt_state = || unsafe {
            if interrupts_were_enabled {
                asm!("sti", options(nomem, nostack));
            } else {
                asm!("cli", options(nomem, nostack));
            }
        };

        // This fault is injected after the request is submitted and notified,
        // so it exercises the same fail-closed path as a missing completion.
        if force_timeout {
            let _ = self.lifecycle.observe_request_progress(true, false, true);
            restore_interrupt_state();
            return Err(BlockError::Timeout);
        }

        #[cfg(feature = "smp-test-hooks")]
        let suppress_completion = SUPPRESS_NEXT_COMPLETION_FOR_TEST.swap(false, Ordering::AcqRel);
        #[cfg(not(feature = "smp-test-hooks"))]
        let suppress_completion = false;

        // Keep maskable interrupts enabled for the complete bounded poll. The
        // preemption guard prevents a task switch, while timer IRQs must advance
        // the deadline and the lock-free VirtIO IRQ handler may publish completion.
        // Restore the caller's original IF state on every return path below.
        unsafe {
            asm!("sti", options(nomem, nostack));
        }

        if self.transport.msix_enabled() {
            loop {
                let status = self.transport.read_status();
                fence(Ordering::Acquire);
                let progress = self.lifecycle.observe_request_progress(
                    device_status_is_operational(status),
                    !suppress_completion && self.read_used_index() != self.used_index,
                    clock::ticks().wrapping_sub(start_tick) >= IO_TIMEOUT_TICKS,
                );
                match progress {
                    Ok(crate::virtio_lifecycle::RequestProgress::Completed) => {
                        #[cfg(feature = "smp-test-hooks")]
                        if !wait_for_timer_tick_after_completion_for_test() {
                            self.lifecycle.record_failure(RequestFailure::Timeout);
                            restore_interrupt_state();
                            return Err(BlockError::Timeout);
                        }
                        restore_interrupt_state();
                        return Ok(());
                    }
                    Ok(crate::virtio_lifecycle::RequestProgress::Pending) => {}
                    Err(RequestFailure::DeviceStatus) => {
                        restore_interrupt_state();
                        return Err(BlockError::DeviceError);
                    }
                    Err(RequestFailure::Timeout) => {
                        restore_interrupt_state();
                        return Err(BlockError::Timeout);
                    }
                    Err(RequestFailure::Notification) => {
                        restore_interrupt_state();
                        return Err(BlockError::DeviceError);
                    }
                    Err(RequestFailure::InvalidCompletionId(id)) => {
                        restore_interrupt_state();
                        return Err(BlockError::InvalidCompletionId(id));
                    }
                }

                // The used ring is authoritative; a pending vector without a new
                // used entry is treated as a spurious wake and does not complete I/O.
                let _ = COMPLETION_PENDING.swap(false, Ordering::Acquire);
                core::hint::spin_loop();
            }
        }

        loop {
            let status = self.transport.read_status();
            let progress = self.lifecycle.observe_request_progress(
                device_status_is_operational(status),
                !suppress_completion && self.read_used_index() != self.used_index,
                clock::ticks().wrapping_sub(start_tick) >= IO_TIMEOUT_TICKS,
            );
            match progress {
                Ok(crate::virtio_lifecycle::RequestProgress::Completed) => {
                    #[cfg(feature = "smp-test-hooks")]
                    if !wait_for_timer_tick_after_completion_for_test() {
                        self.lifecycle.record_failure(RequestFailure::Timeout);
                        restore_interrupt_state();
                        return Err(BlockError::Timeout);
                    }
                    restore_interrupt_state();
                    return Ok(());
                }
                Ok(crate::virtio_lifecycle::RequestProgress::Pending) => {}
                Err(RequestFailure::DeviceStatus) => {
                    restore_interrupt_state();
                    return Err(BlockError::DeviceError);
                }
                Err(RequestFailure::Timeout) => {
                    restore_interrupt_state();
                    return Err(BlockError::Timeout);
                }
                Err(RequestFailure::Notification) => {
                    restore_interrupt_state();
                    return Err(BlockError::DeviceError);
                }
                Err(RequestFailure::InvalidCompletionId(id)) => {
                    restore_interrupt_state();
                    return Err(BlockError::InvalidCompletionId(id));
                }
            }
            // Legacy polling has no completion IRQ, but timer interrupts must
            // remain enabled so the finite request deadline continues to advance.
            core::hint::spin_loop();
        }
    }

    fn read_used_index(&self) -> u16 {
        let pointer = unsafe {
            self.queue_dma()
                .pointer
                .as_ptr()
                .add(self.used_ring_offset + 2)
                .cast::<u16>()
        };
        u16::from_le(unsafe { pointer.read_volatile() })
    }

    fn submit_request(&mut self, force_timeout: bool) -> Result<(), BlockError> {
        self.ensure_operational()?;
        // Arm completion observation before publishing the descriptor to the
        // device. A fast device may complete as soon as the available index is
        // visible, before notify_queue() returns.
        if self.transport.msix_enabled() {
            COMPLETION_PENDING.store(false, Ordering::Release);
        }
        let available_ring = unsafe {
            self.queue_dma()
                .pointer
                .as_ptr()
                .add(self.descriptor_bytes)
                .cast::<u16>()
        };
        let ring_slot = usize::from(self.available_index % self.queue_size);
        unsafe {
            // Every serialized request currently uses descriptor 0 as its head.
            available_ring.add(2 + ring_slot).write_volatile(0u16);
            fence(Ordering::Release);
            self.available_index = self.available_index.wrapping_add(1);
            available_ring
                .add(1)
                .write_volatile(self.available_index.to_le());
        }

        self.requests_submitted = self.requests_submitted.wrapping_add(1);
        #[cfg(feature = "smp-test-hooks")]
        let notified = if FORCE_NOTIFICATION_FAILURE_FOR_TEST.swap(false, Ordering::AcqRel) {
            false
        } else {
            self.transport.notify_queue(0)
        };
        #[cfg(not(feature = "smp-test-hooks"))]
        let notified = self.transport.notify_queue(0);
        if self.lifecycle.record_notification(notified).is_err() {
            return Err(BlockError::DeviceError);
        }

        let start_tick = clock::ticks();
        self.wait_for_request_completion(start_tick, force_timeout)?;

        fence(Ordering::Acquire);
        let used_elements = unsafe {
            self.queue_dma()
                .pointer
                .as_ptr()
                .add(self.used_ring_offset + 4)
                .cast::<VirtqueueUsedElement>()
        };
        let used_slot = usize::from(self.used_index % self.queue_size);
        let completed = unsafe { used_elements.add(used_slot).read_volatile() };
        self.used_index = self.used_index.wrapping_add(1);

        #[cfg(feature = "smp-test-hooks")]
        let completed_id = if FORCE_INVALID_COMPLETION_ID_FOR_TEST.swap(false, Ordering::AcqRel) {
            u32::MAX
        } else {
            u32::from_le(completed.id)
        };
        #[cfg(not(feature = "smp-test-hooks"))]
        let completed_id = u32::from_le(completed.id);
        match self.lifecycle.record_completion(completed_id) {
            Ok(()) => {}
            Err(RequestFailure::InvalidCompletionId(invalid_id)) => {
                return Err(BlockError::InvalidCompletionId(invalid_id));
            }
            Err(_) => return Err(BlockError::NotReady),
        }

        // Legacy VirtIO PCI drivers must ignore used lengths: devices have
        // historically reported both writable-buffer length and total length.
        let _completed_length = u32::from_le(completed.length);
        Ok(())
    }

    fn flush_request(&mut self) -> Result<(), BlockError> {
        self.ensure_operational()?;
        if !self.info.flush_supported {
            return Err(BlockError::UnsupportedOperation);
        }

        let request_virtual = self.request_dma().pointer.as_ptr();
        let request_physical = self
            .request_dma()
            .physical_address()
            .map_err(|_| BlockError::DeviceError)?;
        let status_physical = request_physical
            .checked_add(size_of::<BlockRequestHeader>() as u64)
            .ok_or(BlockError::DeviceError)?;

        let header = BlockRequestHeader {
            request_type: REQUEST_TYPE_FLUSH.to_le(),
            reserved: 0,
            sector: 0,
        };
        unsafe {
            request_virtual
                .cast::<BlockRequestHeader>()
                .write_volatile(header);
            request_virtual
                .add(size_of::<BlockRequestHeader>())
                .write_volatile(0xFF);
        }

        let descriptors = self
            .queue_dma()
            .pointer
            .as_ptr()
            .cast::<VirtqueueDescriptor>();
        unsafe {
            descriptors.add(0).write_volatile(VirtqueueDescriptor {
                address: request_physical.to_le(),
                length: size_of::<BlockRequestHeader>() as u32,
                flags: DESC_NEXT.to_le(),
                next: 1u16.to_le(),
            });
            descriptors.add(1).write_volatile(VirtqueueDescriptor {
                address: status_physical.to_le(),
                length: 1,
                flags: DESC_DEVICE_WRITE.to_le(),
                next: 0,
            });
        }

        #[cfg(feature = "smp-test-hooks")]
        let force_timeout = crate::power::force_flush_completion_timeout_for_test();
        #[cfg(not(feature = "smp-test-hooks"))]
        let force_timeout = false;
        self.submit_request(force_timeout)?;
        let status = unsafe {
            request_virtual
                .add(size_of::<BlockRequestHeader>())
                .read_volatile()
        };
        if status != 0 {
            return Err(BlockError::DeviceStatus(status));
        }

        Ok(())
    }

    fn transfer_sectors(
        &mut self,
        first_sector: u64,
        input: &[u8],
        output: Option<&mut [u8]>,
    ) -> Result<(), BlockError> {
        self.ensure_operational()?;
        let write = output.is_none();
        let buffer_length = match output.as_ref() {
            Some(buffer) => buffer.len(),
            None => input.len(),
        };
        if buffer_length == 0
            || buffer_length % SECTOR_SIZE != 0
            || buffer_length > MAX_TRANSFER_BYTES
            || (write && input.len() != buffer_length)
            || (!write && !input.is_empty())
        {
            return Err(BlockError::InvalidBufferLength);
        }

        let request_virtual = self.request_dma().pointer.as_ptr();
        let request_physical = self
            .request_dma()
            .physical_address()
            .map_err(|_| BlockError::DeviceError)?;
        let data_virtual = unsafe { request_virtual.add(REQUEST_DATA_OFFSET) };
        let data_physical = request_physical
            .checked_add(REQUEST_DATA_OFFSET as u64)
            .ok_or(BlockError::DeviceError)?;
        let status_offset = size_of::<BlockRequestHeader>();
        let status_virtual = unsafe { request_virtual.add(status_offset) };
        let status_physical = request_physical
            .checked_add(status_offset as u64)
            .ok_or(BlockError::DeviceError)?;
        let data_length =
            u32::try_from(buffer_length).map_err(|_| BlockError::InvalidBufferLength)?;

        if write {
            unsafe {
                core::ptr::copy_nonoverlapping(input.as_ptr(), data_virtual, buffer_length);
            }
        }

        let header = BlockRequestHeader {
            request_type: (if write { 1u32 } else { 0u32 }).to_le(), // VIRTIO_BLK_T_OUT / VIRTIO_BLK_T_IN
            reserved: 0,
            sector: first_sector.to_le(),
        };
        unsafe {
            request_virtual
                .cast::<BlockRequestHeader>()
                .write_volatile(header);
            status_virtual.write_volatile(0xFF);
        }

        let descriptors = self
            .queue_dma()
            .pointer
            .as_ptr()
            .cast::<VirtqueueDescriptor>();
        unsafe {
            descriptors.add(0).write_volatile(VirtqueueDescriptor {
                address: request_physical.to_le(),
                length: size_of::<BlockRequestHeader>() as u32,
                flags: DESC_NEXT.to_le(),
                next: 1u16.to_le(),
            });
            descriptors.add(1).write_volatile(VirtqueueDescriptor {
                address: data_physical.to_le(),
                length: data_length.to_le(),
                flags: (DESC_NEXT | if write { 0 } else { DESC_DEVICE_WRITE }).to_le(),
                next: 2u16.to_le(),
            });
            descriptors.add(2).write_volatile(VirtqueueDescriptor {
                address: status_physical.to_le(),
                length: 1,
                flags: DESC_DEVICE_WRITE.to_le(),
                next: 0u16.to_le(),
            });
        }

        self.submit_request(false)?;

        let status = unsafe { status_virtual.read_volatile() };
        if status != 0 {
            return Err(BlockError::DeviceStatus(status));
        }

        if let Some(output) = output {
            unsafe {
                core::ptr::copy_nonoverlapping(data_virtual, output.as_mut_ptr(), buffer_length);
            }
        }

        Ok(())
    }
}

impl BlockDevice for VirtioBlock {
    fn info(&self) -> Result<BlockDeviceInfo, BlockError> {
        if !self.lifecycle.is_ready() {
            Err(BlockError::NotReady)
        } else {
            Ok(self.info)
        }
    }

    fn read_sectors(&mut self, first_sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        self.ensure_operational()?;
        if output.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::InvalidBufferLength);
        }
        if output.is_empty() {
            return Ok(());
        }

        let sector_count =
            u64::try_from(output.len() / SECTOR_SIZE).map_err(|_| BlockError::OutOfRange)?;
        let end_sector = first_sector
            .checked_add(sector_count)
            .ok_or(BlockError::OutOfRange)?;
        if end_sector > self.info.capacity_sectors {
            return Err(BlockError::OutOfRange);
        }

        let mut current_sector = first_sector;
        for chunk in output.chunks_mut(MAX_TRANSFER_BYTES) {
            self.transfer_sectors(current_sector, &[], Some(chunk))?;
            current_sector = current_sector
                .checked_add((chunk.len() / SECTOR_SIZE) as u64)
                .ok_or(BlockError::OutOfRange)?;
        }

        Ok(())
    }

    fn write_sectors(&mut self, first_sector: u64, input: &[u8]) -> Result<(), BlockError> {
        self.ensure_operational()?;
        if self.info.device_read_only {
            return Err(BlockError::ReadOnly);
        }
        if input.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::InvalidBufferLength);
        }
        if input.is_empty() {
            return Ok(());
        }

        let sector_count =
            u64::try_from(input.len() / SECTOR_SIZE).map_err(|_| BlockError::OutOfRange)?;
        let end_sector = first_sector
            .checked_add(sector_count)
            .ok_or(BlockError::OutOfRange)?;
        if end_sector > self.info.capacity_sectors {
            return Err(BlockError::OutOfRange);
        }

        let mut current_sector = first_sector;
        for chunk in input.chunks(MAX_TRANSFER_BYTES) {
            self.transfer_sectors(current_sector, chunk, None)?;
            current_sector = current_sector
                .checked_add((chunk.len() / SECTOR_SIZE) as u64)
                .ok_or(BlockError::OutOfRange)?;
        }

        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.flush_request()
    }
}

fn read_capacity(io_base: u16) -> u64 {
    for _ in 0..8 {
        let high_before = io_read_u32(io_base + REG_DEVICE_CONFIG_CAPACITY_HIGH);
        let low = io_read_u32(io_base + REG_DEVICE_CONFIG_CAPACITY_LOW);
        let high_after = io_read_u32(io_base + REG_DEVICE_CONFIG_CAPACITY_HIGH);
        if high_before == high_after {
            return (u64::from(high_after) << 32) | u64::from(low);
        }
    }

    0
}

pub fn initialize() -> Result<Option<BlockDeviceInfo>, VirtioBlockError> {
    let _guard = DeviceLockGuard::acquire();
    if unsafe { (*DEVICE.0.get()).is_some() } {
        return Err(VirtioBlockError::AlreadyInitialized);
    }

    let device_count = pci::summary().device_count;
    let mut modern_candidate = None;
    let mut legacy_candidate = None;
    for index in 0..device_count {
        let Some(device) = pci::device(index) else {
            continue;
        };
        if device.vendor_id != VIRTIO_VENDOR_ID {
            continue;
        }
        match device.device_id {
            VIRTIO_BLK_MODERN_DEVICE_ID if modern_candidate.is_none() => {
                modern_candidate = Some(device);
            }
            VIRTIO_BLK_LEGACY_DEVICE_ID if legacy_candidate.is_none() => {
                legacy_candidate = Some(device);
            }
            _ => {}
        }
    }

    let Some(device) = modern_candidate.or(legacy_candidate) else {
        return Ok(None);
    };

    let window = MappingWindow::new().map_err(|_| VirtioBlockError::PciMappingUnavailable)?;
    let config = pci::open_config(&device, &window)
        .map_err(|_| VirtioBlockError::PciConfigurationUnavailable)?;

    let transport = if device.device_id == VIRTIO_BLK_MODERN_DEVICE_ID {
        enable_pci_memory_and_bus_master(&config)?;
        let capabilities = find_virtio_pci_capabilities(&config)
            .map_err(|_| VirtioBlockError::InvalidModernCapability)?;
        VirtioTransport::ModernPci(ModernVirtioPci::map(&device, capabilities)?)
    } else {
        enable_pci_io_and_bus_master(&config)?;
        VirtioTransport::LegacyIo {
            io_base: find_io_base(&device)?,
        }
    };

    let driver = VirtioBlock::initialize(transport)?;
    let info = driver.info;
    let modern = driver.transport.is_modern();
    WRITE_GENERATION.store(0, Ordering::Release);
    FLUSHED_WRITE_GENERATION.store(0, Ordering::Release);
    unsafe {
        *DEVICE.0.get() = Some(driver);
    }

    if modern {
        crate::serial_write(b"VirtIO PCI transport: modern\r\n");
        crate::serial_write(b"SHINU_VIRTIO_PCI_MODERN_READY\r\n");
    } else {
        crate::serial_write(b"VirtIO PCI transport: legacy\r\n");
        crate::serial_write(b"SHINU_VIRTIO_PCI_LEGACY_READY\r\n");
    }

    Ok(Some(info))
}

/// Enables the modern VirtIO queue MSI-X entry once the Local APIC is ready.
/// Devices without MSI-X support retain the bounded polling fallback.
pub fn enable_msix_interrupts() -> bool {
    let Some(local_apic_id) = crate::apic::local_apic_id() else {
        return false;
    };

    let _guard = DeviceLockGuard::acquire();
    let Some(device) = (unsafe { (*DEVICE.0.get()).as_mut() }) else {
        return false;
    };

    if device.ensure_operational().is_err() || !device.transport.enable_msix(local_apic_id) {
        return false;
    }

    // The device may now notify the configured MSI-X vector when used buffers arrive.
    device.enable_queue_interrupts();
    COMPLETION_PENDING.store(false, Ordering::Release);
    true
}

/// Returns whether the active block device uses MSI-X queue completions.
pub fn msix_enabled() -> bool {
    let _guard = DeviceLockGuard::acquire();
    unsafe {
        (*DEVICE.0.get())
            .as_ref()
            .is_some_and(|device| device.transport.msix_enabled())
    }
}

pub fn info() -> Option<BlockDeviceInfo> {
    let _guard = DeviceLockGuard::acquire();
    unsafe {
        (*DEVICE.0.get())
            .as_ref()
            .filter(|device| device.lifecycle.is_ready())
            .map(|device| device.info)
    }
}

pub fn read_sectors(first_sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
    let _guard = DeviceLockGuard::acquire();
    let device = unsafe { (*DEVICE.0.get()).as_mut() }.ok_or(BlockError::NotReady)?;
    device.read_sectors(first_sector, output)
}

pub fn write_sectors(first_sector: u64, input: &[u8]) -> Result<(), BlockError> {
    if !crate::power::storage_mutations_allowed() {
        return Err(BlockError::NotReady);
    }
    let _guard = DeviceLockGuard::acquire();
    // Recheck under the device lock to close the admission-check/write race.
    if !crate::power::storage_mutations_allowed() {
        return Err(BlockError::NotReady);
    }
    let device = unsafe { (*DEVICE.0.get()).as_mut() }.ok_or(BlockError::NotReady)?;
    // Mark the device dirty before submission: a failed multi-chunk write may
    // have completed earlier chunks and still requires a durability flush.
    if WRITE_GENERATION
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_add(1)
        })
        .is_err()
    {
        return Err(BlockError::DirtyGenerationMismatch);
    }
    device.write_sectors(first_sector, input)
}

pub fn flush() -> Result<(), BlockError> {
    flush_bounded(IO_TIMEOUT_TICKS)
}

/// Acquires the device lock and completes a durability flush under a finite
/// lock deadline. The write generation is sampled while the device lock is held.
pub fn flush_bounded(timeout_ticks: u64) -> Result<(), BlockError> {
    let _guard = DeviceLockGuard::acquire_bounded(timeout_ticks)?;
    let device = unsafe { (*DEVICE.0.get()).as_mut() }.ok_or(BlockError::NotReady)?;
    #[cfg(feature = "smp-test-hooks")]
    if !crate::power::storage_mutations_allowed()
        && crate::power::take_test_fault(crate::power::PowerTestFault::FlushUnsupported)
    {
        return Err(BlockError::UnsupportedOperation);
    }
    if !device.info.flush_supported {
        return Err(BlockError::UnsupportedOperation);
    }
    #[cfg(feature = "smp-test-hooks")]
    if crate::power::fail_flush_for_test() {
        return Err(BlockError::DeviceError);
    }
    let generation = WRITE_GENERATION.load(Ordering::Acquire);
    device.flush()?;
    #[cfg(feature = "smp-test-hooks")]
    if !crate::power::storage_mutations_allowed()
        && crate::power::take_test_fault(crate::power::PowerTestFault::DirtyGenerationMismatch)
    {
        if WRITE_GENERATION
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current.checked_add(1)
            })
            .is_err()
        {
            return Err(BlockError::DirtyGenerationMismatch);
        }
    }
    FLUSHED_WRITE_GENERATION.store(generation, Ordering::Release);
    if WRITE_GENERATION.load(Ordering::Acquire) != generation {
        return Err(BlockError::DirtyGenerationMismatch);
    }
    Ok(())
}

/// Monotonic generation of all submitted or partially completed writes.
pub fn write_generation() -> u64 {
    WRITE_GENERATION.load(Ordering::Acquire)
}

/// Reports whether a device transaction currently owns the block lock.
pub fn is_locked() -> bool {
    DEVICE_LOCK.load(Ordering::Acquire)
}

/// Returns true when a successful or partially completed write has not yet
/// been covered by a successful device flush.
pub fn has_unflushed_writes() -> bool {
    WRITE_GENERATION.load(Ordering::Acquire) != FLUSHED_WRITE_GENERATION.load(Ordering::Acquire)
}

/// Returns the number of block requests submitted since device initialization.
pub fn submitted_requests() -> u64 {
    let _guard = DeviceLockGuard::acquire();
    unsafe {
        (*DEVICE.0.get())
            .as_ref()
            .map_or(0, |device| device.requests_submitted)
    }
}

/// Zero-sized adapter that exposes the initialized VirtIO disk through the
/// transport-independent block-device contract.
#[derive(Clone, Copy, Debug, Default)]
pub struct VirtioBlockDevice;

impl BlockDevice for VirtioBlockDevice {
    fn info(&self) -> Result<BlockDeviceInfo, BlockError> {
        crate::virtio_blk::info().ok_or(BlockError::NotReady)
    }

    fn read_sectors(&mut self, first_sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        crate::virtio_blk::read_sectors(first_sector, output)
    }

    fn write_sectors(&mut self, first_sector: u64, input: &[u8]) -> Result<(), BlockError> {
        crate::virtio_blk::write_sectors(first_sector, input)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        crate::virtio_blk::flush()
    }
}
