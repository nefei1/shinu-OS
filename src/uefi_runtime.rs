//! Validates and initializes the narrow UEFI runtime reset capability.
//!
//! EFI memory-map attributes describe supported capabilities, not necessarily
//! active settings. Runtime RAM prefers write-back caching; code execution
//! follows the XP attribute and writes follow the RO/WP attributes.
//! SetVirtualAddressMap runs with verified physical identity mappings; later
//! Runtime Services calls use the converted virtual aliases. ResetSystem
//! remains kernel-private until the BSP/AP transition is safe.

use alloc::{vec, vec::Vec};
use core::{
    arch::asm,
    ptr::{self, NonNull},
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{memory, paging};

const EFI_SYSTEM_TABLE_SIGNATURE: u64 = 0x5453_5953_2049_4249;
const EFI_RUNTIME_SERVICES_SIGNATURE: u64 = 0x5652_4553_544E_5552;
const EFI_MEMORY_RUNTIME: u64 = 1 << 63;
const EFI_MEMORY_MAPPED_IO_PORT_SPACE: u32 = 12;
const EFI_MEMORY_UC: u64 = 1 << 0;
const EFI_MEMORY_WC: u64 = 1 << 1;
const EFI_MEMORY_WT: u64 = 1 << 2;
const EFI_MEMORY_WB: u64 = 1 << 3;
const EFI_MEMORY_UCE: u64 = 1 << 4;
const EFI_MEMORY_WP: u64 = 1 << 12;
const EFI_MEMORY_XP: u64 = 1 << 14;
const EFI_MEMORY_RO: u64 = 1 << 17;
const EFI_MEMORY_DESCRIPTOR_VERSION: u32 = 1;
const EFI_CONVENTIONAL_MEMORY: u32 = 7;
const EFI_MEMORY_DESCRIPTOR_MIN_SIZE: usize = 40;
const EFI_PAGE_SIZE: u64 = 4096;
const EFI_SYSTEM_TABLE_RUNTIME_SERVICES_OFFSET: usize = 88;
const EFI_RUNTIME_SERVICES_SET_VIRTUAL_ADDRESS_MAP_OFFSET: usize = 56;
const EFI_RUNTIME_SERVICES_RESET_SYSTEM_OFFSET: usize = 104;
const EFI_SYSTEM_TABLE_MIN_SIZE: usize = 120;
const EFI_RUNTIME_SERVICES_MIN_SIZE: usize = 112;
const MAX_EFI_TABLE_SIZE: usize = 4096;
const MAX_RUNTIME_PAGES: u64 = 1 << 20;

static RESET_SYSTEM_POINTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeMemoryMapInfo {
    pub descriptor_count: usize,
    pub runtime_region_count: usize,
    pub runtime_page_count: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Discovery {
    Unavailable,
    Invalid,
    Ready(RuntimeMemoryMapInfo),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InitializationError {
    InvalidMemoryMap,
    InvalidSystemTable,
    InvalidRuntimeServicesTable,
    UnsupportedRuntimeDescriptor,
    UnsupportedMemoryAttributes,
    RuntimeMappingFailed,
    SetVirtualAddressMapFailed,
    InvalidConvertedRuntimeServices,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeServicesInfo {
    pub descriptor_count: usize,
    pub runtime_region_count: usize,
    pub runtime_page_count: u64,
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?,
    ))
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) -> Result<(), ()> {
    let destination = bytes
        .get_mut(offset..offset.checked_add(8).ok_or(())?)
        .ok_or(())?;
    destination.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn parse_memory_map(
    bytes: &[u8],
    descriptor_size: usize,
    descriptor_version: u32,
) -> Result<RuntimeMemoryMapInfo, ()> {
    if descriptor_version != EFI_MEMORY_DESCRIPTOR_VERSION
        || descriptor_size < EFI_MEMORY_DESCRIPTOR_MIN_SIZE
        || descriptor_size % core::mem::size_of::<u64>() != 0
        || bytes.is_empty()
        || bytes.len() % descriptor_size != 0
    {
        return Err(());
    }

    let descriptor_count = bytes.len() / descriptor_size;
    let mut runtime_region_count = 0usize;
    let mut runtime_page_count = 0u64;

    for descriptor in bytes.chunks_exact(descriptor_size) {
        let memory_type = read_u32(descriptor, 0).ok_or(())?;
        let physical_start = read_u64(descriptor, 8).ok_or(())?;
        let page_count = read_u64(descriptor, 24).ok_or(())?;
        let attributes = read_u64(descriptor, 32).ok_or(())?;

        if attributes & EFI_MEMORY_RUNTIME == 0 || memory_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE {
            continue;
        }
        if physical_start % EFI_PAGE_SIZE != 0 || page_count == 0 {
            return Err(());
        }
        let length = page_count.checked_mul(EFI_PAGE_SIZE).ok_or(())?;
        physical_start.checked_add(length).ok_or(())?;
        runtime_region_count = runtime_region_count.checked_add(1).ok_or(())?;
        runtime_page_count = runtime_page_count.checked_add(page_count).ok_or(())?;
    }

    if runtime_region_count == 0 {
        return Err(());
    }

    Ok(RuntimeMemoryMapInfo {
        descriptor_count,
        runtime_region_count,
        runtime_page_count,
    })
}

/// Validates the EFI System Table response and runtime memory-map descriptors.
/// A successful discovery result is not yet permission to call firmware.
pub fn discover(
    system_table_address: Option<u64>,
    memory_map: Option<(&[u8], usize, u32)>,
) -> Discovery {
    let Some(system_table_address) = system_table_address else {
        return Discovery::Unavailable;
    };
    if system_table_address == 0 || system_table_address & 7 != 0 {
        return Discovery::Invalid;
    }
    let Some((bytes, descriptor_size, descriptor_version)) = memory_map else {
        return Discovery::Unavailable;
    };
    match parse_memory_map(bytes, descriptor_size, descriptor_version) {
        Ok(info) => Discovery::Ready(info),
        Err(()) => Discovery::Invalid,
    }
}

fn mapped_range(address: u64, length: usize) -> bool {
    if length == 0 {
        return false;
    }
    let Some(last) = address.checked_add((length - 1) as u64) else {
        return false;
    };
    let first_page = address & !(EFI_PAGE_SIZE - 1);
    let last_page = last & !(EFI_PAGE_SIZE - 1);
    let mut page = first_page;
    loop {
        if !matches!(paging::current_translation(page), Ok(Some(_))) {
            return false;
        }
        if page == last_page {
            return true;
        }
        let Some(next) = page.checked_add(EFI_PAGE_SIZE) else {
            return false;
        };
        page = next;
    }
}

fn resolve_firmware_pointer(pointer: u64, hhdm_offset: u64) -> Option<u64> {
    if pointer == 0 {
        return None;
    }
    if matches!(paging::current_translation(pointer), Ok(Some(_))) {
        return Some(pointer);
    }
    let hhdm_pointer = hhdm_offset.checked_add(pointer)?;
    if paging::current_translation(hhdm_pointer).ok().flatten() == Some(pointer) {
        Some(hhdm_pointer)
    } else {
        None
    }
}

fn read_table_u32(address: u64, offset: usize) -> Option<u32> {
    if !mapped_range(address.checked_add(offset as u64)?, 4) {
        return None;
    }
    Some(unsafe { ptr::read_volatile((address + offset as u64) as *const u32) })
}

fn read_table_u64(address: u64, offset: usize) -> Option<u64> {
    if !mapped_range(address.checked_add(offset as u64)?, 8) {
        return None;
    }
    Some(unsafe { ptr::read_volatile((address + offset as u64) as *const u64) })
}

fn table_crc32(address: u64, size: usize) -> Option<u32> {
    if !mapped_range(address, size) {
        return None;
    }
    let mut crc = !0u32;
    for offset in 0..size {
        let byte = if (16..20).contains(&offset) {
            0
        } else {
            unsafe { ptr::read_volatile((address + offset as u64) as *const u8) }
        };
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    Some(!crc)
}

fn validate_table_header(
    address: u64,
    signature: u64,
    minimum_size: usize,
) -> Result<usize, InitializationError> {
    if address & 7 != 0 || read_table_u64(address, 0) != Some(signature) {
        return Err(InitializationError::InvalidSystemTable);
    }
    let size = read_table_u32(address, 12)
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value >= minimum_size && *value <= MAX_EFI_TABLE_SIZE)
        .ok_or(InitializationError::InvalidSystemTable)?;
    let expected_crc =
        read_table_u32(address, 16).ok_or(InitializationError::InvalidSystemTable)?;
    if table_crc32(address, size) != Some(expected_crc) {
        return Err(InitializationError::InvalidSystemTable);
    }
    Ok(size)
}

fn validate_runtime_map_for_mapping(
    bytes: &[u8],
    descriptor_size: usize,
    info: RuntimeMemoryMapInfo,
) -> Result<(), InitializationError> {
    if info.runtime_page_count > MAX_RUNTIME_PAGES {
        return Err(InitializationError::InvalidMemoryMap);
    }

    for (index, descriptor) in bytes.chunks_exact(descriptor_size).enumerate() {
        let memory_type = read_u32(descriptor, 0).ok_or(InitializationError::InvalidMemoryMap)?;
        let attributes = read_u64(descriptor, 32).ok_or(InitializationError::InvalidMemoryMap)?;
        if attributes & EFI_MEMORY_RUNTIME == 0 || memory_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE {
            continue;
        }

        let physical_start =
            read_u64(descriptor, 8).ok_or(InitializationError::InvalidMemoryMap)?;
        let page_count = read_u64(descriptor, 24).ok_or(InitializationError::InvalidMemoryMap)?;
        let length = page_count
            .checked_mul(EFI_PAGE_SIZE)
            .ok_or(InitializationError::InvalidMemoryMap)?;
        let end = physical_start
            .checked_add(length)
            .ok_or(InitializationError::InvalidMemoryMap)?;
        if physical_start >= (1 << 52) || end > (1 << 52) {
            return Err(InitializationError::InvalidMemoryMap);
        }
        // SetVirtualAddressMap itself runs in physical mode, so every runtime
        // physical address must also be representable as a canonical identity VA.
        if physical_start >= (1 << 47) || end > (1 << 47) {
            return Err(InitializationError::RuntimeMappingFailed);
        }

        for previous in bytes.chunks_exact(descriptor_size).take(index) {
            let previous_type =
                read_u32(previous, 0).ok_or(InitializationError::InvalidMemoryMap)?;
            let previous_attributes =
                read_u64(previous, 32).ok_or(InitializationError::InvalidMemoryMap)?;
            if previous_attributes & EFI_MEMORY_RUNTIME == 0
                || previous_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE
            {
                continue;
            }
            let previous_start =
                read_u64(previous, 8).ok_or(InitializationError::InvalidMemoryMap)?;
            let previous_pages =
                read_u64(previous, 24).ok_or(InitializationError::InvalidMemoryMap)?;
            let previous_end = previous_start
                .checked_add(
                    previous_pages
                        .checked_mul(EFI_PAGE_SIZE)
                        .ok_or(InitializationError::InvalidMemoryMap)?,
                )
                .ok_or(InitializationError::InvalidMemoryMap)?;
            if physical_start < previous_end && previous_start < end {
                return Err(InitializationError::InvalidMemoryMap);
            }
        }
    }
    Ok(())
}

fn runtime_descriptor_for_address(
    bytes: &[u8],
    descriptor_size: usize,
    address: u64,
    expected_type: u32,
) -> bool {
    bytes.chunks_exact(descriptor_size).any(|descriptor| {
        let Some(memory_type) = read_u32(descriptor, 0) else {
            return false;
        };
        let Some(start) = read_u64(descriptor, 8) else {
            return false;
        };
        let Some(pages) = read_u64(descriptor, 24) else {
            return false;
        };
        let Some(attributes) = read_u64(descriptor, 32) else {
            return false;
        };
        let Some(length) = pages.checked_mul(EFI_PAGE_SIZE) else {
            return false;
        };
        let Some(end) = start.checked_add(length) else {
            return false;
        };
        memory_type == expected_type
            && attributes & EFI_MEMORY_RUNTIME != 0
            && (expected_type != 5 || attributes & EFI_MEMORY_XP == 0)
            && address >= start
            && address < end
    })
}

/// Selects one cache mode from the capabilities advertised by an EFI descriptor.
/// Runtime RAM prefers WB, then WT, then UC/UCE. Runtime MMIO requires UC/UCE
/// (or WT as a conservative fallback); WC-only and WB-only MMIO are rejected
/// because the current page-table API does not model those device cache modes.
fn runtime_cache_policy(memory_type: u32, attributes: u64) -> Option<(bool, bool)> {
    let cache_attributes = attributes
        & (EFI_MEMORY_UC | EFI_MEMORY_WC | EFI_MEMORY_WT | EFI_MEMORY_WB | EFI_MEMORY_UCE);

    match memory_type {
        5 | 6 if cache_attributes & EFI_MEMORY_WB != 0 => Some((false, false)),
        5 | 6 if cache_attributes & EFI_MEMORY_WT != 0 => Some((false, true)),
        5 | 6 if cache_attributes & (EFI_MEMORY_UC | EFI_MEMORY_UCE) != 0 => Some((true, false)),
        11 if cache_attributes & (EFI_MEMORY_UC | EFI_MEMORY_UCE) != 0 => Some((true, false)),
        11 if cache_attributes & EFI_MEMORY_WT != 0 => Some((false, true)),
        _ => None,
    }
}

fn runtime_descriptor_permissions(memory_type: u32, attributes: u64) -> (bool, bool) {
    // Preserve firmware protection attributes. Runtime code may remain
    // writable when firmware has not marked it RO/WP; imposing RX
    // unconditionally can break SetVirtualAddressMap on real firmware.
    let writable = attributes & (EFI_MEMORY_RO | EFI_MEMORY_WP) == 0;
    let executable = memory_type == 5 && attributes & EFI_MEMORY_XP == 0;
    (writable, executable)
}

fn runtime_descriptor_supported(memory_type: u32, attributes: u64) -> bool {
    matches!(memory_type, 5 | 6 | 11) && runtime_cache_policy(memory_type, attributes).is_some()
}

/// Returns the first runtime descriptor rejected by the current permission/cache policy.
pub fn first_unsupported_runtime_descriptor(
    memory_map: Option<(&[u8], usize, u32)>,
) -> Option<(u32, u64)> {
    let (bytes, descriptor_size, descriptor_version) = memory_map?;
    if descriptor_version != EFI_MEMORY_DESCRIPTOR_VERSION
        || descriptor_size < EFI_MEMORY_DESCRIPTOR_MIN_SIZE
        || descriptor_size % core::mem::size_of::<u64>() != 0
        || bytes.is_empty()
        || bytes.len() % descriptor_size != 0
    {
        return None;
    }
    for descriptor in bytes.chunks_exact(descriptor_size) {
        let memory_type = read_u32(descriptor, 0)?;
        let attributes = read_u64(descriptor, 32)?;
        if attributes & EFI_MEMORY_RUNTIME == 0 || memory_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE {
            continue;
        }
        if !runtime_descriptor_supported(memory_type, attributes) {
            return Some((memory_type, attributes));
        }
    }
    None
}

/// Tracks identity mappings created only for the physical-mode firmware handoff.
/// Existing identity mappings are validated and re-protected but are never removed.
struct IdentityMappingSet {
    mapped_pages: Vec<u64>,
    released: bool,
}

impl IdentityMappingSet {
    fn new(capacity: usize) -> Result<Self, InitializationError> {
        let mut mapped_pages = Vec::new();
        mapped_pages
            .try_reserve_exact(capacity)
            .map_err(|_| InitializationError::RuntimeMappingFailed)?;
        Ok(Self {
            mapped_pages,
            released: false,
        })
    }

    fn map_page(
        &mut self,
        physical_address: u64,
        writable: bool,
        executable: bool,
        uncacheable: bool,
        write_through: bool,
    ) -> Result<(), InitializationError> {
        if physical_address & (EFI_PAGE_SIZE - 1) != 0 || physical_address >= (1 << 47) {
            return Err(InitializationError::RuntimeMappingFailed);
        }

        match paging::current_translation(physical_address) {
            Ok(Some(mapped)) if mapped == physical_address => {
                paging::protect_firmware_page(
                    physical_address,
                    physical_address,
                    writable,
                    executable,
                    uncacheable,
                    write_through,
                )
                .map_err(|_| InitializationError::RuntimeMappingFailed)?;
            }
            Ok(Some(_)) => return Err(InitializationError::RuntimeMappingFailed),
            Ok(None) => {
                paging::map_firmware_page(
                    physical_address,
                    physical_address,
                    writable,
                    executable,
                    uncacheable,
                    write_through,
                )
                .map_err(|_| InitializationError::RuntimeMappingFailed)?;
                self.mapped_pages.push(physical_address);
            }
            Err(_) => return Err(InitializationError::RuntimeMappingFailed),
        }

        Ok(())
    }

    fn release(&mut self) -> Result<(), InitializationError> {
        while let Some(&page) = self.mapped_pages.last() {
            paging::unmap_firmware_page(page)
                .map_err(|_| InitializationError::RuntimeMappingFailed)?;
            self.mapped_pages.pop();
        }
        self.released = true;
        Ok(())
    }
}

impl Drop for IdentityMappingSet {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.release();
        }
    }
}

fn free_allocated_pages(base: NonNull<u8>, page_count: usize) -> Result<(), InitializationError> {
    for index in 0..page_count {
        let offset = index
            .checked_mul(EFI_PAGE_SIZE as usize)
            .ok_or(InitializationError::RuntimeMappingFailed)?;
        let address = unsafe { base.as_ptr().add(offset) };
        let page = NonNull::new(address).ok_or(InitializationError::RuntimeMappingFailed)?;
        unsafe {
            memory::free_page(page).map_err(|_| InitializationError::RuntimeMappingFailed)?;
        }
    }
    Ok(())
}

fn identity_ram_range_is_write_back(
    bytes: &[u8],
    descriptor_size: usize,
    physical_start: u64,
    length: u64,
) -> bool {
    let Some(end) = physical_start.checked_add(length) else {
        return false;
    };

    let mut current = physical_start;
    while current < end {
        let mut covering_region = None;
        for descriptor in bytes.chunks_exact(descriptor_size) {
            let Some(memory_type) = read_u32(descriptor, 0) else {
                return false;
            };
            let Some(start) = read_u64(descriptor, 8) else {
                return false;
            };
            let Some(pages) = read_u64(descriptor, 24) else {
                return false;
            };
            let Some(attributes) = read_u64(descriptor, 32) else {
                return false;
            };
            let cache_attributes = attributes
                & (EFI_MEMORY_UC | EFI_MEMORY_WC | EFI_MEMORY_WT | EFI_MEMORY_WB | EFI_MEMORY_UCE);
            let write_back_available =
                cache_attributes == 0 || cache_attributes & EFI_MEMORY_WB != 0;
            let Some(region_length) = pages.checked_mul(EFI_PAGE_SIZE) else {
                return false;
            };
            let Some(region_end) = start.checked_add(region_length) else {
                return false;
            };
            if current < start || current >= region_end {
                continue;
            }

            if covering_region.is_some()
                || !matches!(memory_type, 1 | 2 | 3 | 4 | EFI_CONVENTIONAL_MEMORY)
                || attributes & EFI_MEMORY_RUNTIME != 0
                || !write_back_available
                || attributes & (EFI_MEMORY_RO | EFI_MEMORY_WP) != 0
            {
                return false;
            }
            covering_region = Some(region_end);
        }

        let Some(region_end) = covering_region else {
            return false;
        };
        current = region_end.min(end);
    }

    true
}

/// Contiguous usable RAM used as the physical VirtualMap buffer or call stack.
struct TemporaryIdentityPages {
    hhdm_base: NonNull<u8>,
    physical_base: u64,
    page_count: usize,
    mappings: IdentityMappingSet,
    released: bool,
}

impl TemporaryIdentityPages {
    fn allocate(
        page_count: usize,
        bytes: &[u8],
        descriptor_size: usize,
        hhdm_offset: u64,
    ) -> Result<Self, InitializationError> {
        if page_count == 0 {
            return Err(InitializationError::RuntimeMappingFailed);
        }
        let hhdm_base = memory::allocate_zeroed_pages(page_count)
            .ok_or(InitializationError::RuntimeMappingFailed)?;
        let hhdm_address = hhdm_base.as_ptr() as u64;
        let Some(physical_base) = hhdm_address.checked_sub(hhdm_offset) else {
            let _ = free_allocated_pages(hhdm_base, page_count);
            return Err(InitializationError::RuntimeMappingFailed);
        };
        let Some(length) = u64::try_from(page_count)
            .ok()
            .and_then(|count| count.checked_mul(EFI_PAGE_SIZE))
        else {
            let _ = free_allocated_pages(hhdm_base, page_count);
            return Err(InitializationError::RuntimeMappingFailed);
        };
        let Some(end) = physical_base.checked_add(length) else {
            let _ = free_allocated_pages(hhdm_base, page_count);
            return Err(InitializationError::RuntimeMappingFailed);
        };
        if physical_base & (EFI_PAGE_SIZE - 1) != 0
            || end > (1 << 47)
            || !identity_ram_range_is_write_back(bytes, descriptor_size, physical_base, length)
        {
            let _ = free_allocated_pages(hhdm_base, page_count);
            return Err(InitializationError::RuntimeMappingFailed);
        }

        let mut hhdm_range_valid = true;
        for index in 0..page_count {
            let offset = (index as u64) * EFI_PAGE_SIZE;
            let Some(virtual_address) = hhdm_address.checked_add(offset) else {
                hhdm_range_valid = false;
                break;
            };
            let Some(physical_address) = physical_base.checked_add(offset) else {
                hhdm_range_valid = false;
                break;
            };
            if paging::current_translation(virtual_address).ok().flatten() != Some(physical_address)
                || paging::protect_firmware_page(
                    virtual_address,
                    physical_address,
                    true,
                    false,
                    false,
                    false,
                )
                .is_err()
            {
                hhdm_range_valid = false;
                break;
            }
        }
        if !hhdm_range_valid {
            let _ = free_allocated_pages(hhdm_base, page_count);
            return Err(InitializationError::RuntimeMappingFailed);
        }

        let mappings = match IdentityMappingSet::new(page_count) {
            Ok(mappings) => mappings,
            Err(error) => {
                let _ = free_allocated_pages(hhdm_base, page_count);
                return Err(error);
            }
        };

        Ok(Self {
            hhdm_base,
            physical_base,
            page_count,
            mappings,
            released: false,
        })
    }

    fn map_identity(&mut self) -> Result<(), InitializationError> {
        for index in 0..self.page_count {
            let offset = (index as u64)
                .checked_mul(EFI_PAGE_SIZE)
                .ok_or(InitializationError::RuntimeMappingFailed)?;
            let physical_address = self
                .physical_base
                .checked_add(offset)
                .ok_or(InitializationError::RuntimeMappingFailed)?;
            self.mappings
                .map_page(physical_address, true, false, false, false)?;
        }
        Ok(())
    }

    fn physical_base(&self) -> u64 {
        self.physical_base
    }

    fn stack_top(&self) -> Result<u64, InitializationError> {
        let length = u64::try_from(self.page_count)
            .ok()
            .and_then(|count| count.checked_mul(EFI_PAGE_SIZE))
            .ok_or(InitializationError::RuntimeMappingFailed)?;
        self.physical_base
            .checked_add(length)
            .ok_or(InitializationError::RuntimeMappingFailed)
    }

    fn as_mut_ptr(&self) -> *mut u8 {
        self.hhdm_base.as_ptr()
    }

    fn unmap_identity(&mut self) -> Result<(), InitializationError> {
        self.mappings.release()
    }

    fn release(mut self) -> Result<(), InitializationError> {
        self.unmap_identity()?;
        self.released = true;
        free_allocated_pages(self.hhdm_base, self.page_count)
    }
}

impl Drop for TemporaryIdentityPages {
    fn drop(&mut self) {
        if !self.released && self.unmap_identity().is_ok() {
            self.released = true;
            let _ = free_allocated_pages(self.hhdm_base, self.page_count);
        }
    }
}

fn map_runtime_identity_descriptors(
    bytes: &[u8],
    descriptor_size: usize,
    info: RuntimeMemoryMapInfo,
) -> Result<IdentityMappingSet, InitializationError> {
    let page_capacity = usize::try_from(info.runtime_page_count)
        .map_err(|_| InitializationError::RuntimeMappingFailed)?;
    let mut mappings = IdentityMappingSet::new(page_capacity)?;

    for descriptor in bytes.chunks_exact(descriptor_size) {
        let attributes = read_u64(descriptor, 32).ok_or(InitializationError::InvalidMemoryMap)?;
        if attributes & EFI_MEMORY_RUNTIME == 0 {
            continue;
        }
        let memory_type = read_u32(descriptor, 0).ok_or(InitializationError::InvalidMemoryMap)?;
        if memory_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE {
            continue;
        }
        if !runtime_descriptor_supported(memory_type, attributes) {
            return Err(InitializationError::UnsupportedRuntimeDescriptor);
        }

        let physical_start =
            read_u64(descriptor, 8).ok_or(InitializationError::InvalidMemoryMap)?;
        let page_count = read_u64(descriptor, 24).ok_or(InitializationError::InvalidMemoryMap)?;
        let (uncacheable, write_through) = runtime_cache_policy(memory_type, attributes)
            .ok_or(InitializationError::UnsupportedMemoryAttributes)?;
        let (writable, executable) = runtime_descriptor_permissions(memory_type, attributes);

        for index in 0..page_count {
            let offset = index
                .checked_mul(EFI_PAGE_SIZE)
                .ok_or(InitializationError::InvalidMemoryMap)?;
            let physical_address = physical_start
                .checked_add(offset)
                .ok_or(InitializationError::InvalidMemoryMap)?;
            mappings.map_page(
                physical_address,
                writable,
                executable,
                uncacheable,
                write_through,
            )?;
        }
    }

    Ok(mappings)
}

fn call_set_virtual_address_map_physical(
    function: u64,
    memory_map_size: usize,
    descriptor_size: usize,
    descriptor_version: u32,
    memory_map_physical: u64,
    stack_top: u64,
) -> usize {
    let status: u64;
    unsafe {
        asm!(
            "push r12",
            "mov r12, rsp",
            "mov rsp, r10",
            "and rsp, -16",
            "sub rsp, 32",
            "cld",
            "call r11",
            "mov rsp, r12",
            "pop r12",
            inlateout("r10") stack_top => _,
            inlateout("r11") function => _,
            inlateout("rcx") memory_map_size as u64 => _,
            inlateout("rdx") descriptor_size as u64 => _,
            inlateout("r8") descriptor_version as u64 => _,
            inlateout("r9") memory_map_physical => _,
            lateout("rax") status,
            clobber_abi("efiapi"),
        );
    }
    status as usize
}

fn map_runtime_descriptors(
    bytes: &[u8],
    descriptor_size: usize,
    hhdm_offset: u64,
    mapping: &paging::FirmwareMapping,
) -> Result<(), InitializationError> {
    for descriptor in bytes.chunks_exact(descriptor_size) {
        let attributes = read_u64(descriptor, 32).ok_or(InitializationError::InvalidMemoryMap)?;
        if attributes & EFI_MEMORY_RUNTIME == 0 {
            continue;
        }
        let memory_type = read_u32(descriptor, 0).ok_or(InitializationError::InvalidMemoryMap)?;
        if memory_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE {
            continue;
        }
        let physical_start =
            read_u64(descriptor, 8).ok_or(InitializationError::InvalidMemoryMap)?;
        let virtual_start =
            read_u64(descriptor, 16).ok_or(InitializationError::InvalidMemoryMap)?;
        let page_count = read_u64(descriptor, 24).ok_or(InitializationError::InvalidMemoryMap)?;

        if !runtime_descriptor_supported(memory_type, attributes) {
            return Err(InitializationError::UnsupportedRuntimeDescriptor);
        }
        let (uncacheable, write_through) = runtime_cache_policy(memory_type, attributes)
            .ok_or(InitializationError::UnsupportedMemoryAttributes)?;

        let (writable, executable) = runtime_descriptor_permissions(memory_type, attributes);

        for page_index in 0..page_count {
            let offset = page_index
                .checked_mul(EFI_PAGE_SIZE)
                .ok_or(InitializationError::InvalidMemoryMap)?;
            let physical = physical_start
                .checked_add(offset)
                .ok_or(InitializationError::InvalidMemoryMap)?;
            let virtual_address = virtual_start
                .checked_add(offset)
                .ok_or(InitializationError::InvalidMemoryMap)?;
            mapping
                .map_page(
                    virtual_address,
                    physical,
                    writable,
                    executable,
                    uncacheable,
                    write_through,
                )
                .map_err(|_| InitializationError::RuntimeMappingFailed)?;

            // Keep every original HHDM alias NX and preserve the same
            // write/cache policy across aliases to this physical page.
            let hhdm_address = hhdm_offset
                .checked_add(physical)
                .ok_or(InitializationError::InvalidMemoryMap)?;
            match paging::current_translation(hhdm_address) {
                Ok(Some(mapped_physical)) if mapped_physical == physical => {
                    paging::protect_firmware_page(
                        hhdm_address,
                        physical,
                        writable,
                        false,
                        uncacheable,
                        write_through,
                    )
                    .map_err(|_| InitializationError::RuntimeMappingFailed)?;
                }
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => {
                    return Err(InitializationError::RuntimeMappingFailed);
                }
            }
        }
    }
    Ok(())
}

type SetVirtualAddressMap = unsafe extern "efiapi" fn(usize, usize, u32, *mut u8) -> usize;

fn prepare_virtual_map(
    bytes: &[u8],
    descriptor_size: usize,
    virtual_base: u64,
) -> Result<Vec<u64>, InitializationError> {
    let word_count = bytes
        .len()
        .checked_add(core::mem::size_of::<u64>() - 1)
        .ok_or(InitializationError::InvalidMemoryMap)?
        / core::mem::size_of::<u64>();
    let mut words = vec![0u64; word_count];
    let map_bytes =
        unsafe { core::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), bytes.len()) };
    map_bytes.copy_from_slice(bytes);

    let mut next_virtual_address = virtual_base;
    for descriptor in map_bytes.chunks_exact_mut(descriptor_size) {
        let attributes = read_u64(descriptor, 32).ok_or(InitializationError::InvalidMemoryMap)?;
        let memory_type = read_u32(descriptor, 0).ok_or(InitializationError::InvalidMemoryMap)?;
        if attributes & EFI_MEMORY_RUNTIME == 0 || memory_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE {
            write_u64(descriptor, 16, 0).map_err(|_| InitializationError::InvalidMemoryMap)?;
            continue;
        }

        let page_count = read_u64(descriptor, 24).ok_or(InitializationError::InvalidMemoryMap)?;
        let length = page_count
            .checked_mul(EFI_PAGE_SIZE)
            .ok_or(InitializationError::InvalidMemoryMap)?;
        let next = next_virtual_address
            .checked_add(length)
            .ok_or(InitializationError::InvalidMemoryMap)?;
        write_u64(descriptor, 16, next_virtual_address)
            .map_err(|_| InitializationError::InvalidMemoryMap)?;
        next_virtual_address = next;
    }
    if next_virtual_address
        .checked_sub(virtual_base)
        .is_none_or(|length| length > MAX_RUNTIME_PAGES * EFI_PAGE_SIZE)
    {
        return Err(InitializationError::InvalidMemoryMap);
    }
    Ok(words)
}

fn runtime_virtual_address_for_physical(
    bytes: &[u8],
    descriptor_size: usize,
    physical_address: u64,
    expected_type: u32,
) -> Option<u64> {
    for descriptor in bytes.chunks_exact(descriptor_size) {
        let memory_type = read_u32(descriptor, 0)?;
        let attributes = read_u64(descriptor, 32)?;
        if memory_type != expected_type
            || attributes & EFI_MEMORY_RUNTIME == 0
            || (expected_type == 5 && attributes & EFI_MEMORY_XP != 0)
        {
            continue;
        }
        let physical_start = read_u64(descriptor, 8)?;
        let page_count = read_u64(descriptor, 24)?;
        let length = page_count.checked_mul(EFI_PAGE_SIZE)?;
        let physical_end = physical_start.checked_add(length)?;
        if physical_address >= physical_start && physical_address < physical_end {
            let virtual_start = read_u64(descriptor, 16)?;
            return virtual_start.checked_add(physical_address - physical_start);
        }
    }
    None
}

fn runtime_physical_address_for_virtual(
    bytes: &[u8],
    descriptor_size: usize,
    virtual_address: u64,
    expected_type: u32,
) -> Option<u64> {
    for descriptor in bytes.chunks_exact(descriptor_size) {
        let memory_type = read_u32(descriptor, 0)?;
        let attributes = read_u64(descriptor, 32)?;
        if memory_type != expected_type
            || attributes & EFI_MEMORY_RUNTIME == 0
            || (expected_type == 5 && attributes & EFI_MEMORY_XP != 0)
        {
            continue;
        }
        let virtual_start = read_u64(descriptor, 16)?;
        let page_count = read_u64(descriptor, 24)?;
        let length = page_count.checked_mul(EFI_PAGE_SIZE)?;
        let virtual_end = virtual_start.checked_add(length)?;
        if virtual_address >= virtual_start && virtual_address < virtual_end {
            let physical_start = read_u64(descriptor, 8)?;
            return physical_start.checked_add(virtual_address - virtual_start);
        }
    }
    None
}

/// Builds the runtime virtual map, calls SetVirtualAddressMap exactly once
/// through its physical identity mapping, and validates the converted
/// ResetSystem pointer. This runs on the BSP before AP release; no system-power
/// syscall is enabled by this initialization alone.
pub fn initialize(
    system_table_address: Option<u64>,
    memory_map: Option<(&[u8], usize, u32)>,
    hhdm_offset: u64,
) -> Result<Option<RuntimeServicesInfo>, InitializationError> {
    let Some(system_table_address) = system_table_address else {
        return Ok(None);
    };
    let Some((bytes, descriptor_size, descriptor_version)) = memory_map else {
        return Ok(None);
    };
    let info = parse_memory_map(bytes, descriptor_size, descriptor_version)
        .map_err(|_| InitializationError::InvalidMemoryMap)?;
    validate_runtime_map_for_mapping(bytes, descriptor_size, info)?;

    let system_table = resolve_firmware_pointer(system_table_address, hhdm_offset)
        .ok_or(InitializationError::InvalidSystemTable)?;
    let system_table_size = validate_table_header(
        system_table,
        EFI_SYSTEM_TABLE_SIGNATURE,
        EFI_SYSTEM_TABLE_MIN_SIZE,
    )?;

    let runtime_services_raw =
        read_table_u64(system_table, EFI_SYSTEM_TABLE_RUNTIME_SERVICES_OFFSET)
            .ok_or(InitializationError::InvalidSystemTable)?;
    let runtime_services = resolve_firmware_pointer(runtime_services_raw, hhdm_offset)
        .ok_or(InitializationError::InvalidRuntimeServicesTable)?;
    validate_table_header(
        runtime_services,
        EFI_RUNTIME_SERVICES_SIGNATURE,
        EFI_RUNTIME_SERVICES_MIN_SIZE,
    )
    .map_err(|_| InitializationError::InvalidRuntimeServicesTable)?;

    let set_virtual_address_map_raw = read_table_u64(
        runtime_services,
        EFI_RUNTIME_SERVICES_SET_VIRTUAL_ADDRESS_MAP_OFFSET,
    )
    .ok_or(InitializationError::InvalidRuntimeServicesTable)?;
    let set_virtual_address_map =
        resolve_firmware_pointer(set_virtual_address_map_raw, hhdm_offset)
            .ok_or(InitializationError::InvalidRuntimeServicesTable)?;
    let set_virtual_address_map_physical = paging::current_translation(set_virtual_address_map)
        .ok()
        .flatten()
        .ok_or(InitializationError::InvalidRuntimeServicesTable)?;
    if !runtime_descriptor_for_address(bytes, descriptor_size, set_virtual_address_map_physical, 5)
    {
        return Err(InitializationError::InvalidRuntimeServicesTable);
    }

    let system_table_physical = paging::current_translation(system_table)
        .ok()
        .flatten()
        .ok_or(InitializationError::InvalidSystemTable)?;
    let runtime_services_physical = paging::current_translation(runtime_services)
        .ok()
        .flatten()
        .ok_or(InitializationError::InvalidRuntimeServicesTable)?;
    if !runtime_descriptor_for_address(bytes, descriptor_size, system_table_physical, 6)
        || !runtime_descriptor_for_address(bytes, descriptor_size, runtime_services_physical, 6)
    {
        return Err(InitializationError::InvalidRuntimeServicesTable);
    }

    // Validate every descriptor before allocating or mutating runtime mappings.
    // The HHDM need not cover every firmware runtime page: the dedicated
    // runtime region below provides the mappings required by SetVirtualAddressMap.
    for descriptor in bytes.chunks_exact(descriptor_size) {
        let attributes = read_u64(descriptor, 32).ok_or(InitializationError::InvalidMemoryMap)?;
        if attributes & EFI_MEMORY_RUNTIME == 0 {
            continue;
        }
        let memory_type = read_u32(descriptor, 0).ok_or(InitializationError::InvalidMemoryMap)?;
        if memory_type != EFI_MEMORY_MAPPED_IO_PORT_SPACE
            && !runtime_descriptor_supported(memory_type, attributes)
        {
            return Err(InitializationError::UnsupportedRuntimeDescriptor);
        }
    }

    let firmware_mapping =
        paging::FirmwareMapping::new().map_err(|_| InitializationError::RuntimeMappingFailed)?;
    let virtual_map = prepare_virtual_map(bytes, descriptor_size, firmware_mapping.base())?;
    let virtual_map_bytes =
        unsafe { core::slice::from_raw_parts(virtual_map.as_ptr().cast::<u8>(), bytes.len()) };
    map_runtime_descriptors(
        virtual_map_bytes,
        descriptor_size,
        hhdm_offset,
        &firmware_mapping,
    )?;

    let set_virtual_address_map_virtual = runtime_virtual_address_for_physical(
        virtual_map_bytes,
        descriptor_size,
        set_virtual_address_map_physical,
        5,
    )
    .ok_or(InitializationError::InvalidRuntimeServicesTable)?;
    let system_table_virtual = runtime_virtual_address_for_physical(
        virtual_map_bytes,
        descriptor_size,
        system_table_physical,
        6,
    )
    .ok_or(InitializationError::InvalidSystemTable)?;
    let runtime_services_virtual = runtime_virtual_address_for_physical(
        virtual_map_bytes,
        descriptor_size,
        runtime_services_physical,
        6,
    )
    .ok_or(InitializationError::InvalidRuntimeServicesTable)?;

    for (virtual_address, physical_address) in [
        (
            set_virtual_address_map_virtual,
            set_virtual_address_map_physical,
        ),
        (system_table_virtual, system_table_physical),
        (runtime_services_virtual, runtime_services_physical),
    ] {
        if paging::current_translation(virtual_address).ok().flatten() != Some(physical_address) {
            return Err(InitializationError::RuntimeMappingFailed);
        }
    }

    // UEFI requires SetVirtualAddressMap to execute while every runtime
    // descriptor is identity mapped. The map buffer and call stack must also
    // be reachable through physical addresses during this transition.
    let mut runtime_identity = map_runtime_identity_descriptors(bytes, descriptor_size, info)?;
    let map_page_count = bytes
        .len()
        .checked_add(EFI_PAGE_SIZE as usize - 1)
        .ok_or(InitializationError::RuntimeMappingFailed)?
        / EFI_PAGE_SIZE as usize;
    let mut physical_map =
        TemporaryIdentityPages::allocate(map_page_count, bytes, descriptor_size, hhdm_offset)?;
    let mut physical_stack =
        TemporaryIdentityPages::allocate(32, bytes, descriptor_size, hhdm_offset)?;
    unsafe {
        ptr::copy_nonoverlapping(
            virtual_map.as_ptr().cast::<u8>(),
            physical_map.as_mut_ptr(),
            bytes.len(),
        );
    }
    drop(virtual_map);
    physical_map.map_identity()?;
    physical_stack.map_identity()?;

    let physical_stack_top = physical_stack.stack_top()?;
    let interrupt_flags: u64;
    unsafe {
        asm!(
            "pushfq",
            "pop {}",
            "cli",
            out(reg) interrupt_flags,
            options(nomem),
        );
    }
    let status = call_set_virtual_address_map_physical(
        set_virtual_address_map_physical,
        bytes.len(),
        descriptor_size,
        descriptor_version,
        physical_map.physical_base(),
        physical_stack_top,
    );
    let stack_cleanup = physical_stack.release();
    let map_cleanup = physical_map.unmap_identity();
    let runtime_cleanup = runtime_identity.release();
    if interrupt_flags & (1 << 9) != 0 {
        unsafe {
            asm!("sti", options(nomem, nostack));
        }
    }
    stack_cleanup?;
    map_cleanup?;
    runtime_cleanup?;
    if status != 0 {
        return Err(InitializationError::SetVirtualAddressMapFailed);
    }

    // SetVirtualAddressMap converts pointers to the dedicated runtime aliases.
    if !mapped_range(system_table_virtual, system_table_size) {
        return Err(InitializationError::InvalidConvertedRuntimeServices);
    }
    validate_table_header(
        system_table_virtual,
        EFI_SYSTEM_TABLE_SIGNATURE,
        EFI_SYSTEM_TABLE_MIN_SIZE,
    )
    .map_err(|_| InitializationError::InvalidConvertedRuntimeServices)?;
    let converted_runtime_services = read_table_u64(
        system_table_virtual,
        EFI_SYSTEM_TABLE_RUNTIME_SERVICES_OFFSET,
    )
    .ok_or(InitializationError::InvalidConvertedRuntimeServices)?;
    if converted_runtime_services != runtime_services_virtual
        || !mapped_range(runtime_services_virtual, EFI_RUNTIME_SERVICES_MIN_SIZE)
    {
        return Err(InitializationError::InvalidConvertedRuntimeServices);
    }
    validate_table_header(
        runtime_services_virtual,
        EFI_RUNTIME_SERVICES_SIGNATURE,
        EFI_RUNTIME_SERVICES_MIN_SIZE,
    )
    .map_err(|_| InitializationError::InvalidConvertedRuntimeServices)?;

    let reset_system = read_table_u64(
        runtime_services_virtual,
        EFI_RUNTIME_SERVICES_RESET_SYSTEM_OFFSET,
    )
    .ok_or(InitializationError::InvalidConvertedRuntimeServices)?;
    let virtual_map_bytes =
        unsafe { core::slice::from_raw_parts(physical_map.as_mut_ptr().cast::<u8>(), bytes.len()) };
    let reset_system_physical =
        runtime_physical_address_for_virtual(virtual_map_bytes, descriptor_size, reset_system, 5)
            .ok_or(InitializationError::InvalidConvertedRuntimeServices)?;
    if paging::current_translation(reset_system).ok().flatten() != Some(reset_system_physical) {
        return Err(InitializationError::InvalidConvertedRuntimeServices);
    }

    physical_map.release()?;
    RESET_SYSTEM_POINTER.store(reset_system, Ordering::Release);
    Ok(Some(RuntimeServicesInfo {
        descriptor_count: info.descriptor_count,
        runtime_region_count: info.runtime_region_count,
        runtime_page_count: info.runtime_page_count,
    }))
}

/// Reports whether a validated ResetSystem entry point is retained by the kernel.
pub fn reset_system_available() -> bool {
    RESET_SYSTEM_POINTER.load(Ordering::Acquire) != 0
}

/// Invokes the validated UEFI ResetSystem entry point. The caller must be the
/// BSP firmware worker after storage durability and AP quiescence are proven.
pub(crate) unsafe fn invoke_reset_system(reset_type: u32) {
    type ResetSystem = unsafe extern "efiapi" fn(u32, u64, usize, *const u16);
    let pointer = RESET_SYSTEM_POINTER.load(Ordering::Acquire);
    if pointer == 0 {
        return;
    }
    let reset: ResetSystem = unsafe { core::mem::transmute(pointer as usize) };
    unsafe { reset(reset_type, 0, 0, core::ptr::null()) };
}

/// Exercises descriptor bounds, runtime-region accounting, and overflow checks
/// without relying on firmware-provided data.
pub fn self_test() -> bool {
    let mut descriptor = [0u8; EFI_MEMORY_DESCRIPTOR_MIN_SIZE];
    descriptor[0..4].copy_from_slice(&5u32.to_le_bytes());
    descriptor[8..16].copy_from_slice(&0x20_0000u64.to_le_bytes());
    descriptor[24..32].copy_from_slice(&2u64.to_le_bytes());
    descriptor[32..40].copy_from_slice(&(EFI_MEMORY_RUNTIME | EFI_MEMORY_WB).to_le_bytes());

    let Ok(info) = parse_memory_map(&descriptor, descriptor.len(), EFI_MEMORY_DESCRIPTOR_VERSION)
    else {
        return false;
    };
    if info.descriptor_count != 1 || info.runtime_region_count != 1 || info.runtime_page_count != 2
    {
        return false;
    }

    let mut non_runtime = descriptor;
    non_runtime[32..40].copy_from_slice(&EFI_MEMORY_WB.to_le_bytes());
    if parse_memory_map(
        &non_runtime,
        non_runtime.len(),
        EFI_MEMORY_DESCRIPTOR_VERSION,
    )
    .is_ok()
    {
        return false;
    }

    let mut port_space = descriptor;
    port_space[0..4].copy_from_slice(&12u32.to_le_bytes());
    if parse_memory_map(&port_space, port_space.len(), EFI_MEMORY_DESCRIPTOR_VERSION).is_ok() {
        return false;
    }

    let mut overflow = descriptor;
    overflow[8..16].copy_from_slice(&(u64::MAX & !(EFI_PAGE_SIZE - 1)).to_le_bytes());
    overflow[24..32].copy_from_slice(&1u64.to_le_bytes());
    if parse_memory_map(&overflow, overflow.len(), EFI_MEMORY_DESCRIPTOR_VERSION).is_ok() {
        return false;
    }

    let mut layout = [0u8; EFI_MEMORY_DESCRIPTOR_MIN_SIZE * 3];
    for (index, (memory_type, physical_start, page_count, attributes)) in [
        (5u32, 0x20_0000u64, 2u64, EFI_MEMORY_RUNTIME | EFI_MEMORY_WB),
        (6u32, 0x30_0000u64, 3u64, EFI_MEMORY_RUNTIME | EFI_MEMORY_WB),
        (7u32, 0x40_0000u64, 1u64, EFI_MEMORY_WB),
    ]
    .into_iter()
    .enumerate()
    {
        let start = index * EFI_MEMORY_DESCRIPTOR_MIN_SIZE;
        let descriptor = &mut layout[start..start + EFI_MEMORY_DESCRIPTOR_MIN_SIZE];
        descriptor[0..4].copy_from_slice(&memory_type.to_le_bytes());
        descriptor[8..16].copy_from_slice(&physical_start.to_le_bytes());
        descriptor[24..32].copy_from_slice(&page_count.to_le_bytes());
        descriptor[32..40].copy_from_slice(&attributes.to_le_bytes());
    }
    if !identity_ram_range_is_write_back(
        &layout,
        EFI_MEMORY_DESCRIPTOR_MIN_SIZE,
        0x40_0000,
        EFI_PAGE_SIZE,
    ) || identity_ram_range_is_write_back(
        &layout,
        EFI_MEMORY_DESCRIPTOR_MIN_SIZE,
        0x40_0000,
        2 * EFI_PAGE_SIZE,
    ) {
        return false;
    }

    let mut adjacent_scratch = [0u8; EFI_MEMORY_DESCRIPTOR_MIN_SIZE * 2];
    for (index, memory_type) in [7u32, 4u32].into_iter().enumerate() {
        let start = index * EFI_MEMORY_DESCRIPTOR_MIN_SIZE;
        let descriptor = &mut adjacent_scratch[start..start + EFI_MEMORY_DESCRIPTOR_MIN_SIZE];
        descriptor[0..4].copy_from_slice(&memory_type.to_le_bytes());
        descriptor[8..16]
            .copy_from_slice(&(0x50_0000u64 + index as u64 * EFI_PAGE_SIZE).to_le_bytes());
        descriptor[24..32].copy_from_slice(&1u64.to_le_bytes());
        let attributes = if index == 0 { EFI_MEMORY_WB } else { 0 };
        descriptor[32..40].copy_from_slice(&attributes.to_le_bytes());
    }
    if !identity_ram_range_is_write_back(
        &adjacent_scratch,
        EFI_MEMORY_DESCRIPTOR_MIN_SIZE,
        0x50_0000,
        2 * EFI_PAGE_SIZE,
    ) {
        return false;
    }

    const TEST_RUNTIME_BASE: u64 = 0xFFFF_C000_0000_0000;
    let Ok(layout_words) =
        prepare_virtual_map(&layout, EFI_MEMORY_DESCRIPTOR_MIN_SIZE, TEST_RUNTIME_BASE)
    else {
        return false;
    };
    let layout_bytes =
        unsafe { core::slice::from_raw_parts(layout_words.as_ptr().cast::<u8>(), layout.len()) };
    if read_u64(layout_bytes, 16) != Some(TEST_RUNTIME_BASE)
        || read_u64(layout_bytes, EFI_MEMORY_DESCRIPTOR_MIN_SIZE + 16)
            != Some(TEST_RUNTIME_BASE + 2 * EFI_PAGE_SIZE)
        || read_u64(layout_bytes, EFI_MEMORY_DESCRIPTOR_MIN_SIZE * 2 + 16) != Some(0)
        || runtime_virtual_address_for_physical(
            layout_bytes,
            EFI_MEMORY_DESCRIPTOR_MIN_SIZE,
            0x30_1000,
            6,
        ) != Some(TEST_RUNTIME_BASE + 3 * EFI_PAGE_SIZE)
        || runtime_physical_address_for_virtual(
            layout_bytes,
            EFI_MEMORY_DESCRIPTOR_MIN_SIZE,
            TEST_RUNTIME_BASE + 3 * EFI_PAGE_SIZE,
            6,
        ) != Some(0x30_1000)
    {
        return false;
    }

    let all_cache_modes =
        EFI_MEMORY_RUNTIME | EFI_MEMORY_UC | EFI_MEMORY_WC | EFI_MEMORY_WT | EFI_MEMORY_WB;
    if runtime_cache_policy(6, all_cache_modes) != Some((false, false))
        || !runtime_descriptor_supported(6, all_cache_modes)
    {
        return false;
    }

    if runtime_descriptor_permissions(5, EFI_MEMORY_RUNTIME | EFI_MEMORY_WB) != (true, true)
        || runtime_descriptor_permissions(5, EFI_MEMORY_RUNTIME | EFI_MEMORY_WB | EFI_MEMORY_RO)
            != (false, true)
        || runtime_descriptor_permissions(5, EFI_MEMORY_RUNTIME | EFI_MEMORY_WB | EFI_MEMORY_XP)
            != (true, false)
        || runtime_descriptor_permissions(6, EFI_MEMORY_RUNTIME | EFI_MEMORY_WB) != (true, false)
    {
        return false;
    }

    // Runtime MMIO must not use write-back or write-combining cache modes.
    if runtime_descriptor_supported(11, EFI_MEMORY_RUNTIME | EFI_MEMORY_WB)
        || runtime_descriptor_supported(11, EFI_MEMORY_RUNTIME | EFI_MEMORY_WC)
        || runtime_cache_policy(11, EFI_MEMORY_RUNTIME | EFI_MEMORY_UC) != Some((true, false))
    {
        return false;
    }

    let mut wc = descriptor;
    wc[32..40].copy_from_slice(&(EFI_MEMORY_RUNTIME | EFI_MEMORY_WC).to_le_bytes());
    if parse_memory_map(&wc, wc.len(), EFI_MEMORY_DESCRIPTOR_VERSION).is_err()
        || runtime_descriptor_supported(5, EFI_MEMORY_RUNTIME | EFI_MEMORY_WC)
    {
        return false;
    }

    parse_memory_map(
        &descriptor,
        EFI_MEMORY_DESCRIPTOR_MIN_SIZE - 1,
        EFI_MEMORY_DESCRIPTOR_VERSION,
    )
    .is_err()
        && parse_memory_map(
            &descriptor,
            descriptor.len() + 8,
            EFI_MEMORY_DESCRIPTOR_VERSION,
        )
        .is_err()
        && parse_memory_map(&descriptor, descriptor.len(), 2).is_err()
}
