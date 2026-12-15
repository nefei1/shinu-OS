//! Conservative discovery and validation of Limine's UEFI runtime metadata.
//!
//! This module does not call firmware. Runtime regions must be mapped and
//! SetVirtualAddressMap must complete before any Runtime Service is callable.

const EFI_MEMORY_RUNTIME: u64 = 1 << 63;
const EFI_MEMORY_MAPPED_IO_PORT_SPACE: u32 = 12;
const EFI_MEMORY_DESCRIPTOR_VERSION: u32 = 1;
const EFI_MEMORY_DESCRIPTOR_MIN_SIZE: usize = 40;
const EFI_PAGE_SIZE: u64 = 4096;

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

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?))
}

fn parse_memory_map(
    bytes: &[u8],
    descriptor_size: usize,
    descriptor_version: u32,
) -> Result<RuntimeMemoryMapInfo, ()> {
    if descriptor_version != EFI_MEMORY_DESCRIPTOR_VERSION
        || descriptor_size < EFI_MEMORY_DESCRIPTOR_MIN_SIZE
        || descriptor_size % core::mem::size_of::<u64>() != 0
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

        if attributes & EFI_MEMORY_RUNTIME == 0
            || memory_type == EFI_MEMORY_MAPPED_IO_PORT_SPACE
        {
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
/// A successful result is discovery only: it is not permission to call a
/// Runtime Service until runtime mappings and SetVirtualAddressMap are ready.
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

/// Exercises descriptor bounds, runtime-region accounting, and overflow checks
/// without relying on firmware-provided data.
pub fn self_test() -> bool {
    let mut descriptor = [0u8; EFI_MEMORY_DESCRIPTOR_MIN_SIZE];
    descriptor[0..4].copy_from_slice(&5u32.to_le_bytes());
    descriptor[8..16].copy_from_slice(&0x20_0000u64.to_le_bytes());
    descriptor[24..32].copy_from_slice(&2u64.to_le_bytes());
    descriptor[32..40].copy_from_slice(&EFI_MEMORY_RUNTIME.to_le_bytes());

    let Ok(info) = parse_memory_map(
        &descriptor,
        descriptor.len(),
        EFI_MEMORY_DESCRIPTOR_VERSION,
    ) else {
        return false;
    };
    if info.descriptor_count != 1
        || info.runtime_region_count != 1
        || info.runtime_page_count != 2
    {
        return false;
    }

    let mut non_runtime = descriptor;
    non_runtime[32..40].copy_from_slice(&0u64.to_le_bytes());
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
    port_space[0..4].copy_from_slice(&EFI_MEMORY_MAPPED_IO_PORT_SPACE.to_le_bytes());
    if parse_memory_map(
        &port_space,
        port_space.len(),
        EFI_MEMORY_DESCRIPTOR_VERSION,
    )
    .is_ok()
    {
        return false;
    }

    let mut overflow = descriptor;
    overflow[8..16].copy_from_slice(&(u64::MAX & !(EFI_PAGE_SIZE - 1)).to_le_bytes());
    overflow[24..32].copy_from_slice(&1u64.to_le_bytes());
    if parse_memory_map(
        &overflow,
        overflow.len(),
        EFI_MEMORY_DESCRIPTOR_VERSION,
    )
    .is_ok()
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
