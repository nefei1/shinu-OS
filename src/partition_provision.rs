use alloc::vec::Vec;

use crate::{
    block::{BlockDevice, BlockError, SECTOR_SIZE},
    partition::{Partition, PartitionType, GPT_TYPE_BASIC_DATA},
};

const MBR_TABLE_OFFSET: usize = 446;
const MBR_ENTRY_SIZE: usize = 16;
const MBR_SIGNATURE_OFFSET: usize = 510;
const MBR_TYPE_PROTECTIVE: u8 = 0xEE;
const MBR_TYPE_EXTENDED: [u8; 3] = [0x05, 0x0F, 0x85];
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const GPT_HEADER_MIN_SIZE: usize = 92;
const GPT_ENTRY_MIN_SIZE: usize = 128;
const GPT_ENTRY_MAX_SIZE: usize = 4096;
const GPT_MAX_ENTRY_COUNT: u32 = 8192;
const GPT_MAX_ARRAY_BYTES: usize = 1024 * 1024;
const ALIGNMENT_SECTORS: u64 = 2048;
const SECTORS_PER_GIB: u64 = 2 * 1024 * 1024;
const FAT32_MIN_CLUSTERS: u64 = 65_525;
const FAT32_MIN_SECTORS: u64 = 66_600;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionTable {
    Mbr,
    Gpt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProvisioningInfo {
    pub table: PartitionTable,
    pub maximum_sectors: u64,
    pub maximum_gib_hundredths: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProvisioningPlan {
    pub table: PartitionTable,
    pub start_lba: u64,
    pub sector_count: u64,
    pub entry_index: usize,
}

impl ProvisioningPlan {
    pub const fn end_lba_inclusive(self) -> u64 {
        self.start_lba + self.sector_count - 1
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProvisionError {
    Block(BlockError),
    ReadOnly,
    InvalidTable,
    DegradedGpt,
    NoFreeExtent,
    NoFreeEntry,
    WholeDiskRequiresInitialization,
    TooSmall,
    InvalidSize,
    StalePlan,
    VerificationFailed,
    ArithmeticOverflow,
}

#[derive(Clone, Copy)]
struct Extent {
    start: u64,
    end: u64,
}

impl Extent {
    fn len(self) -> u64 {
        self.end - self.start
    }
}

struct GptCopy {
    header_lba: u64,
    entries_lba: u64,
    header_size: usize,
    first_usable: u64,
    last_usable: u64,
    disk_guid: [u8; 16],
    entry_count: u32,
    entry_size: usize,
    entries: Vec<u8>,
    padded_entries: Vec<u8>,
    header: [u8; SECTOR_SIZE],
}

struct Layout {
    table: PartitionTable,
    occupied: Vec<Extent>,
    free: Vec<Extent>,
    free_entry_indices: Vec<usize>,
    mbr_sector: Option<[u8; SECTOR_SIZE]>,
    primary: Option<GptCopy>,
    backup: Option<GptCopy>,
    capacity: u64,
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, ProvisionError> {
    let value = bytes.get(offset..offset + 2).ok_or(ProvisionError::InvalidTable)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, ProvisionError> {
    let value = bytes.get(offset..offset + 4).ok_or(ProvisionError::InvalidTable)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, ProvisionError> {
    let value = bytes.get(offset..offset + 8).ok_or(ProvisionError::InvalidTable)?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn read_gpt_copy<B: BlockDevice>(
    device: &mut B,
    capacity: u64,
    header_lba: u64,
    expected_alternate: u64,
    primary: bool,
) -> Result<GptCopy, ProvisionError> {
    let last_lba = capacity.checked_sub(1).ok_or(ProvisionError::InvalidTable)?;
    let mut header = [0u8; SECTOR_SIZE];
    device.read_sectors(header_lba, &mut header).map_err(ProvisionError::Block)?;
    if &header[..8] != GPT_SIGNATURE {
        return Err(ProvisionError::DegradedGpt);
    }

    let revision = read_u32(&header, 8)?;
    let header_size = read_u32(&header, 12)? as usize;
    let stored_header_crc = read_u32(&header, 16)?;
    let reserved = read_u32(&header, 20)?;
    let current_lba = read_u64(&header, 24)?;
    let alternate_lba = read_u64(&header, 32)?;
    let first_usable = read_u64(&header, 40)?;
    let last_usable = read_u64(&header, 48)?;
    let disk_guid: [u8; 16] = header[56..72]
        .try_into()
        .map_err(|_| ProvisionError::DegradedGpt)?;
    let entries_lba = read_u64(&header, 72)?;
    let entry_count = read_u32(&header, 80)?;
    let entry_size = read_u32(&header, 84)? as usize;
    let entries_crc = read_u32(&header, 88)?;

    if revision != 0x0001_0000
        || !(GPT_HEADER_MIN_SIZE..=SECTOR_SIZE).contains(&header_size)
        || reserved != 0
        || current_lba != header_lba
        || alternate_lba != expected_alternate
        || first_usable < 2
        || first_usable > last_usable
        || last_usable >= last_lba
        || disk_guid.iter().all(|byte| *byte == 0)
        || entry_count == 0
        || entry_count > GPT_MAX_ENTRY_COUNT
        || !(GPT_ENTRY_MIN_SIZE..=GPT_ENTRY_MAX_SIZE).contains(&entry_size)
        || entry_size % 8 != 0
    {
        return Err(ProvisionError::DegradedGpt);
    }

    let mut crc_header = header;
    crc_header[16..20].fill(0);
    if crc32(&crc_header[..header_size]) != stored_header_crc {
        return Err(ProvisionError::DegradedGpt);
    }

    let entries_bytes = (entry_count as u64)
        .checked_mul(entry_size as u64)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    let entries_len = usize::try_from(entries_bytes).map_err(|_| ProvisionError::ArithmeticOverflow)?;
    if entries_len > GPT_MAX_ARRAY_BYTES {
        return Err(ProvisionError::DegradedGpt);
    }
    let sectors = entries_bytes
        .checked_add(SECTOR_SIZE as u64 - 1)
        .ok_or(ProvisionError::ArithmeticOverflow)?
        / SECTOR_SIZE as u64;
    let entries_end = entries_lba.checked_add(sectors).ok_or(ProvisionError::ArithmeticOverflow)?;
    let location_valid = if primary {
        entries_lba > header_lba && entries_end <= first_usable
    } else {
        entries_lba > last_usable && entries_end <= header_lba
    };
    if !location_valid || entries_end > capacity {
        return Err(ProvisionError::DegradedGpt);
    }

    let padded_len = usize::try_from(sectors)
        .ok()
        .and_then(|count| count.checked_mul(SECTOR_SIZE))
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    let mut padded_entries = Vec::new();
    padded_entries.try_reserve_exact(padded_len).map_err(|_| ProvisionError::DegradedGpt)?;
    padded_entries.resize(padded_len, 0);
    for index in 0..sectors {
        let start = usize::try_from(index).map_err(|_| ProvisionError::ArithmeticOverflow)? * SECTOR_SIZE;
        device
            .read_sectors(entries_lba + index, &mut padded_entries[start..start + SECTOR_SIZE])
            .map_err(ProvisionError::Block)?;
    }
    let entries = padded_entries[..entries_len].to_vec();
    if crc32(&entries) != entries_crc {
        return Err(ProvisionError::DegradedGpt);
    }

    Ok(GptCopy {
        header_lba,
        entries_lba,
        header_size,
        first_usable,
        last_usable,
        disk_guid,
        entry_count,
        entry_size,
        entries,
        padded_entries,
        header,
    })
}

fn validate_entries(
    entries: &[u8],
    entry_count: u32,
    entry_size: usize,
    first_usable: u64,
    last_usable: u64,
) -> Result<(Vec<Extent>, Vec<usize>), ProvisionError> {
    let mut occupied = Vec::new();
    let mut free_slots = Vec::new();
    let mut unique_guids: Vec<[u8; 16]> = Vec::new();
    for index in 0..entry_count as usize {
        let offset = index.checked_mul(entry_size).ok_or(ProvisionError::ArithmeticOverflow)?;
        let entry = entries.get(offset..offset + entry_size).ok_or(ProvisionError::InvalidTable)?;
        if entry[..16].iter().all(|byte| *byte == 0) {
            free_slots.push(index);
            continue;
        }
        let unique_guid: [u8; 16] = entry[16..32]
            .try_into()
            .map_err(|_| ProvisionError::InvalidTable)?;
        if unique_guid.iter().all(|byte| *byte == 0) || unique_guids.contains(&unique_guid) {
            return Err(ProvisionError::InvalidTable);
        }
        unique_guids.push(unique_guid);
        let start = read_u64(entry, 32)?;
        let last = read_u64(entry, 40)?;
        if start < first_usable || last > last_usable || start > last {
            return Err(ProvisionError::InvalidTable);
        }
        let end = last.checked_add(1).ok_or(ProvisionError::ArithmeticOverflow)?;
        occupied.push(Extent { start, end });
    }
    occupied.sort_unstable_by_key(|extent| extent.start);
    for pair in occupied.windows(2) {
        if pair[0].end > pair[1].start {
            return Err(ProvisionError::InvalidTable);
        }
    }
    Ok((occupied, free_slots))
}

fn gaps(start: u64, end: u64, occupied: &[Extent]) -> Vec<Extent> {
    let mut result = Vec::new();
    let mut cursor = start;
    for extent in occupied {
        if extent.start > cursor {
            result.push(Extent { start: cursor, end: extent.start });
        }
        cursor = cursor.max(extent.end);
    }
    if cursor < end {
        result.push(Extent { start: cursor, end });
    }
    result
}

fn inspect_layout<B: BlockDevice>(device: &mut B) -> Result<Layout, ProvisionError> {
    let info = device.info().map_err(ProvisionError::Block)?;
    if info.device_read_only {
        return Err(ProvisionError::ReadOnly);
    }
    if info.capacity_sectors < 2 {
        return Err(ProvisionError::InvalidTable);
    }

    let mut mbr = [0u8; SECTOR_SIZE];
    device.read_sectors(0, &mut mbr).map_err(ProvisionError::Block)?;
    if mbr[MBR_SIGNATURE_OFFSET] != 0x55 || mbr[MBR_SIGNATURE_OFFSET + 1] != 0xAA {
        return Err(ProvisionError::InvalidTable);
    }

    let protective_count = (0..4)
        .filter(|index| mbr[MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE + 4] == MBR_TYPE_PROTECTIVE)
        .count();
    if protective_count != 0 {
        if protective_count != 1 {
            return Err(ProvisionError::DegradedGpt);
        }
        let last_lba = info.capacity_sectors - 1;
        let primary = read_gpt_copy(device, info.capacity_sectors, 1, last_lba, true)?;
        let backup = read_gpt_copy(device, info.capacity_sectors, last_lba, 1, false)?;
        let protective_offset = (0..4)
            .map(|index| MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE)
            .find(|offset| mbr[*offset + 4] == MBR_TYPE_PROTECTIVE)
            .ok_or(ProvisionError::DegradedGpt)?;
        let protective = &mbr[protective_offset..protective_offset + MBR_ENTRY_SIZE];
        let protective_count = u32::try_from(info.capacity_sectors - 1).unwrap_or(u32::MAX);
        if protective[0] != 0
            || u32::from_le_bytes([protective[8], protective[9], protective[10], protective[11]]) != 1
            || u32::from_le_bytes([protective[12], protective[13], protective[14], protective[15]]) != protective_count
            || (0..4).any(|index| {
                let offset = MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE;
                offset != protective_offset
                    && (mbr[offset + 4] != 0
                        || mbr[offset] != 0
                        || mbr[offset + 8..offset + 16].iter().any(|byte| *byte != 0))
            })
            || primary.first_usable != backup.first_usable
            || primary.last_usable != backup.last_usable
            || primary.disk_guid != backup.disk_guid
            || primary.entry_count != backup.entry_count
            || primary.entry_size != backup.entry_size
            || primary.header_size != backup.header_size
            || primary.entries != backup.entries
        {
            return Err(ProvisionError::DegradedGpt);
        }
        let (occupied, free_entry_indices) = validate_entries(
            &primary.entries,
            primary.entry_count,
            primary.entry_size,
            primary.first_usable,
            primary.last_usable,
        )?;
        if occupied.is_empty() {
            return Err(ProvisionError::WholeDiskRequiresInitialization);
        }
        let free = gaps(
            primary.first_usable,
            primary.last_usable.checked_add(1).ok_or(ProvisionError::ArithmeticOverflow)?,
            &occupied,
        );
        return Ok(Layout {
            table: PartitionTable::Gpt,
            occupied,
            free,
            free_entry_indices,
            mbr_sector: None,
            primary: Some(primary),
            backup: Some(backup),
            capacity: info.capacity_sectors,
        });
    }

    let mut occupied = Vec::new();
    let mut free_entry_indices = Vec::new();
    for index in 0..4 {
        let offset = MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE;
        let entry = &mbr[offset..offset + MBR_ENTRY_SIZE];
        let kind = entry[4];
        let start = u64::from(u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]));
        let count = u64::from(u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]));
        if kind == 0 {
            if start != 0 || count != 0 || entry[0] != 0 {
                return Err(ProvisionError::InvalidTable);
            }
            free_entry_indices.push(index);
            continue;
        }
        if kind == MBR_TYPE_PROTECTIVE || (entry[0] != 0 && entry[0] != 0x80) || start == 0 || count == 0 {
            return Err(ProvisionError::InvalidTable);
        }
        let end = start.checked_add(count).ok_or(ProvisionError::ArithmeticOverflow)?;
        if end > info.capacity_sectors {
            return Err(ProvisionError::InvalidTable);
        }
        // Extended partitions reserve their complete extent; this implementation
        // never allocates logical partitions inside an EBR chain.
        let _is_extended = MBR_TYPE_EXTENDED.contains(&kind);
        occupied.push(Extent { start, end });
    }
    occupied.sort_unstable_by_key(|extent| extent.start);
    for pair in occupied.windows(2) {
        if pair[0].end > pair[1].start {
            return Err(ProvisionError::InvalidTable);
        }
    }
    if occupied.is_empty() {
        return Err(ProvisionError::WholeDiskRequiresInitialization);
    }
    let free = gaps(1, info.capacity_sectors, &occupied);
    Ok(Layout {
        table: PartitionTable::Mbr,
        occupied,
        free,
        free_entry_indices,
        mbr_sector: Some(mbr),
        primary: None,
        backup: None,
        capacity: info.capacity_sectors,
    })
}

fn aligned_candidate(extent: Extent) -> Option<Extent> {
    let aligned_start = extent.start.checked_add(ALIGNMENT_SECTORS - 1)?
        / ALIGNMENT_SECTORS * ALIGNMENT_SECTORS;
    (aligned_start < extent.end).then_some(Extent { start: aligned_start, end: extent.end })
}

fn choose_plan(
    layout: &Layout,
    requested_sectors: Option<u64>,
) -> Result<ProvisioningPlan, ProvisionError> {
    let entry_index = *layout.free_entry_indices.first().ok_or(ProvisionError::NoFreeEntry)?;
    let mut candidates: Vec<Extent> = layout.free.iter().filter_map(|gap| aligned_candidate(*gap))
        .filter(|candidate| candidate.len() >= FAT32_MIN_SECTORS)
        .collect();
    if candidates.is_empty() {
        return Err(ProvisionError::NoFreeExtent);
    }
    let (selected, sector_count) = match requested_sectors {
        None => {
            let selected = *candidates.iter().max_by_key(|candidate| candidate.len().min(u64::from(u32::MAX))).unwrap();
            (selected, selected.len().min(u64::from(u32::MAX)))
        }
        Some(size) => {
            if size < FAT32_MIN_SECTORS {
                return Err(ProvisionError::TooSmall);
            }
            if size > u64::from(u32::MAX) {
                return Err(ProvisionError::InvalidSize);
            }
            let selected = candidates.iter()
                .filter(|candidate| candidate.len() >= size)
                .min_by_key(|candidate| candidate.len())
                .copied()
                .ok_or(ProvisionError::NoFreeExtent)?;
            (selected, size)
        }
    };
    if sector_count == 0 {
        return Err(ProvisionError::TooSmall);
    }
    Ok(ProvisioningPlan {
        table: layout.table,
        start_lba: selected.start,
        sector_count,
        entry_index,
    })
}

pub fn inspect<B: BlockDevice>(device: &mut B) -> Result<ProvisioningInfo, ProvisionError> {
    let layout = inspect_layout(device)?;
    if layout.free_entry_indices.is_empty() {
        return Err(ProvisionError::NoFreeEntry);
    }
    let max = layout.free.iter().filter_map(|gap| aligned_candidate(*gap))
        .map(|candidate| candidate.len().min(u64::from(u32::MAX)))
        .filter(|sectors| *sectors >= FAT32_MIN_SECTORS)
        .max()
        .ok_or(ProvisionError::NoFreeExtent)?;
    Ok(ProvisioningInfo {
        table: layout.table,
        maximum_sectors: max,
        maximum_gib_hundredths: max.saturating_mul(100) / SECTORS_PER_GIB,
    })
}

pub fn plan_maximum<B: BlockDevice>(device: &mut B) -> Result<ProvisioningPlan, ProvisionError> {
    let layout = inspect_layout(device)?;
    choose_plan(&layout, None)
}

pub fn plan_custom_gib<B: BlockDevice>(
    device: &mut B,
    gib: u64,
) -> Result<ProvisioningPlan, ProvisionError> {
    if gib == 0 {
        return Err(ProvisionError::InvalidSize);
    }
    let sectors = gib.checked_mul(SECTORS_PER_GIB).ok_or(ProvisionError::ArithmeticOverflow)?;
    let layout = inspect_layout(device)?;
    choose_plan(&layout, Some(sectors))
}

fn write_all_sectors<B: BlockDevice>(
    device: &mut B,
    first_lba: u64,
    bytes: &[u8],
) -> Result<(), ProvisionError> {
    if bytes.len() % SECTOR_SIZE != 0 {
        return Err(ProvisionError::InvalidTable);
    }
    for (index, sector) in bytes.chunks_exact(SECTOR_SIZE).enumerate() {
        let lba = first_lba.checked_add(index as u64).ok_or(ProvisionError::ArithmeticOverflow)?;
        device.write_sectors(lba, sector).map_err(ProvisionError::Block)?;
    }
    Ok(())
}

fn flush_if_supported<B: BlockDevice>(device: &mut B) -> Result<(), ProvisionError> {
    if device.info().map_err(ProvisionError::Block)?.flush_supported {
        device.flush().map_err(ProvisionError::Block)?;
    }
    Ok(())
}

fn make_unique_guid(layout: &Layout, plan: ProvisioningPlan, entries: &[u8], entry_size: usize) -> [u8; 16] {
    let disk_guid = layout.primary.as_ref().map(|copy| copy.disk_guid).unwrap_or([0; 16]);
    let mut salt = 0u32;
    loop {
        let mut seed = Vec::with_capacity(44);
        seed.extend_from_slice(&disk_guid);
        seed.extend_from_slice(&plan.start_lba.to_le_bytes());
        seed.extend_from_slice(&plan.sector_count.to_le_bytes());
        seed.extend_from_slice(&(plan.entry_index as u64).to_le_bytes());
        seed.extend_from_slice(&salt.to_le_bytes());
        let mut guid = [0u8; 16];
        for chunk in 0..4 {
            let value = crc32(&seed).wrapping_add((chunk as u32).wrapping_mul(0x9E37_79B9));
            guid[chunk * 4..chunk * 4 + 4].copy_from_slice(&value.to_le_bytes());
            seed.push(chunk as u8);
        }
        guid[7] = (guid[7] & 0x0F) | 0x40;
        guid[8] = (guid[8] & 0x3F) | 0x80;
        let collision = (0..entries.len() / entry_size).any(|index| {
            let offset = index * entry_size + 16;
            entries[offset..offset + 16] == guid
        });
        if guid.iter().any(|byte| *byte != 0) && !collision {
            return guid;
        }
        salt = salt.wrapping_add(1);
    }
}

fn update_gpt_copy<B: BlockDevice>(
    device: &mut B,
    copy: &GptCopy,
    padded_entries: &[u8],
    entries_crc: u32,
) -> Result<(), ProvisionError> {
    write_all_sectors(device, copy.entries_lba, padded_entries)?;
    let mut header = copy.header;
    write_u32(&mut header, 88, entries_crc);
    header[16..20].fill(0);
    let crc = crc32(&header[..copy.header_size]);
    write_u32(&mut header, 16, crc);
    device.write_sectors(copy.header_lba, &header).map_err(ProvisionError::Block)
}

fn commit_gpt<B: BlockDevice>(
    device: &mut B,
    layout: &Layout,
    plan: ProvisioningPlan,
) -> Result<Partition, ProvisionError> {
    let primary = layout.primary.as_ref().ok_or(ProvisionError::InvalidTable)?;
    let backup = layout.backup.as_ref().ok_or(ProvisionError::DegradedGpt)?;
    let entry_offset = plan.entry_index.checked_mul(primary.entry_size)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if entry_offset + primary.entry_size > primary.entries.len()
        || primary.entries[entry_offset..entry_offset + 16].iter().any(|byte| *byte != 0)
    {
        return Err(ProvisionError::StalePlan);
    }
    let end = plan.start_lba.checked_add(plan.sector_count)
        .and_then(|value| value.checked_sub(1))
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if plan.start_lba < primary.first_usable || end > primary.last_usable {
        return Err(ProvisionError::StalePlan);
    }

    let mut entries = primary.entries.clone();
    let entry = &mut entries[entry_offset..entry_offset + primary.entry_size];
    entry.fill(0);
    entry[..16].copy_from_slice(&GPT_TYPE_BASIC_DATA);
    let unique_guid = make_unique_guid(layout, plan, &entries, primary.entry_size);
    entry[16..32].copy_from_slice(&unique_guid);
    write_u64(entry, 32, plan.start_lba);
    write_u64(entry, 40, end);
    let name = "SHINU FAT32".encode_utf16().collect::<Vec<_>>();
    for (index, unit) in name.iter().enumerate() {
        let offset = 56 + index * 2;
        if offset + 2 <= entry.len() {
            entry[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
        }
    }

    let mut primary_padded = primary.padded_entries.clone();
    primary_padded[..entries.len()].copy_from_slice(&entries);
    let mut backup_padded = backup.padded_entries.clone();
    backup_padded[..entries.len()].copy_from_slice(&entries);
    let entries_crc = crc32(&entries);

    update_gpt_copy(device, backup, &backup_padded, entries_crc)?;
    flush_if_supported(device)?;
    let verified_backup = read_gpt_copy(
        device,
        layout.capacity,
        backup.header_lba,
        1,
        false,
    )?;
    if verified_backup.entries != entries {
        return Err(ProvisionError::VerificationFailed);
    }

    update_gpt_copy(device, primary, &primary_padded, entries_crc)?;
    flush_if_supported(device)?;
    let verified_primary = read_gpt_copy(
        device,
        layout.capacity,
        primary.header_lba,
        layout.capacity - 1,
        true,
    )?;
    let verified_backup = read_gpt_copy(
        device,
        layout.capacity,
        backup.header_lba,
        1,
        false,
    )?;
    if verified_primary.entries != entries || verified_backup.entries != entries {
        return Err(ProvisionError::VerificationFailed);
    }
    let (occupied, _) = validate_entries(
        &verified_primary.entries,
        verified_primary.entry_count,
        verified_primary.entry_size,
        verified_primary.first_usable,
        verified_primary.last_usable,
    )?;
    if !occupied.iter().any(|extent| extent.start == plan.start_lba && extent.end == end + 1) {
        return Err(ProvisionError::VerificationFailed);
    }
    Ok(Partition {
        start_lba: plan.start_lba,
        sector_count: plan.sector_count,
        kind: PartitionType::Gpt(GPT_TYPE_BASIC_DATA),
    })
}

fn commit_mbr<B: BlockDevice>(
    device: &mut B,
    layout: &Layout,
    plan: ProvisioningPlan,
) -> Result<Partition, ProvisionError> {
    let mut sector = layout.mbr_sector.ok_or(ProvisionError::InvalidTable)?;
    let offset = MBR_TABLE_OFFSET.checked_add(plan.entry_index * MBR_ENTRY_SIZE)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if offset + MBR_ENTRY_SIZE > MBR_SIGNATURE_OFFSET
        || sector[offset + 4] != 0
        || plan.start_lba > u64::from(u32::MAX)
        || plan.sector_count > u64::from(u32::MAX)
    {
        return Err(ProvisionError::StalePlan);
    }
    let end = plan.start_lba.checked_add(plan.sector_count)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if end > layout.capacity {
        return Err(ProvisionError::StalePlan);
    }
    sector[offset..offset + MBR_ENTRY_SIZE].fill(0);
    sector[offset + 4] = 0x0C;
    sector[offset + 8..offset + 12].copy_from_slice(&(plan.start_lba as u32).to_le_bytes());
    sector[offset + 12..offset + 16].copy_from_slice(&(plan.sector_count as u32).to_le_bytes());
    device.write_sectors(0, &sector).map_err(ProvisionError::Block)?;
    flush_if_supported(device)?;
    let mut readback = [0u8; SECTOR_SIZE];
    device.read_sectors(0, &mut readback).map_err(ProvisionError::Block)?;
    if readback != sector || readback[MBR_SIGNATURE_OFFSET] != 0x55 || readback[MBR_SIGNATURE_OFFSET + 1] != 0xAA {
        return Err(ProvisionError::VerificationFailed);
    }
    Ok(Partition {
        start_lba: plan.start_lba,
        sector_count: plan.sector_count,
        kind: PartitionType::Mbr(0x0C),
    })
}

pub fn commit<B: BlockDevice>(
    device: &mut B,
    plan: ProvisioningPlan,
) -> Result<Partition, ProvisionError> {
    let layout = inspect_layout(device)?;
    if layout.table != plan.table || !layout.free_entry_indices.contains(&plan.entry_index) {
        return Err(ProvisionError::StalePlan);
    }
    let plan_end = plan.start_lba.checked_add(plan.sector_count)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    let contained = layout.free.iter().any(|gap| {
        aligned_candidate(*gap).is_some_and(|candidate| {
            plan.start_lba >= candidate.start && plan_end <= candidate.end
        })
    });
    if !contained || plan.sector_count < FAT32_MIN_SECTORS {
        return Err(ProvisionError::StalePlan);
    }
    match layout.table {
        PartitionTable::Mbr => commit_mbr(device, &layout, plan),
        PartitionTable::Gpt => commit_gpt(device, &layout, plan),
    }
}
