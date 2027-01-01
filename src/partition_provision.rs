use alloc::vec::Vec;

use crate::{
    block::{BlockDevice, BlockError, SECTOR_SIZE},
    partition::{
        self, GPT_TYPE_BASIC_DATA, GPT_TYPE_EFI_SYSTEM, GptCopy,
        MBR_PARTITION_ENTRY_SIZE as MBR_ENTRY_SIZE, MBR_PARTITION_TABLE_OFFSET as MBR_TABLE_OFFSET,
        MBR_SIGNATURE_OFFSET, MBR_TYPE_PROTECTIVE_GPT as MBR_TYPE_PROTECTIVE, Partition,
        PartitionError, PartitionType, crc32, read_u16, read_u32, read_u64,
    },
};

const MBR_TYPE_EXTENDED: [u8; 3] = [0x05, 0x0F, 0x85];
const ALIGNMENT_SECTORS: u64 = 2048;
const SECTORS_PER_GIB: u64 = 2 * 1024 * 1024;
const FAT32_MIN_CLUSTERS: u32 = 65_525;
const JFS_MIN_SECTORS: u64 = 84 * 8;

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
    ExistingFat32Damaged,
    WholeDiskRequiresInitialization,
    TooSmall,
    InvalidSize,
    StalePlan,
    VerificationFailed,
    ArithmeticOverflow,
}

impl From<PartitionError> for ProvisionError {
    fn from(error: PartitionError) -> Self {
        match error {
            PartitionError::Block(error) => Self::Block(error),
            _ => Self::InvalidTable,
        }
    }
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

struct Layout {
    table: PartitionTable,
    free: Vec<Extent>,
    free_entry_indices: Vec<usize>,
    mbr_sector: Option<[u8; SECTOR_SIZE]>,
    primary: Option<GptCopy>,
    backup: Option<GptCopy>,
    capacity: u64,
}

fn write_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn read_provision_gpt_copy<B: BlockDevice>(
    device: &mut B,
    capacity: u64,
    header_lba: u64,
    expected_alternate: u64,
    primary: bool,
) -> Result<GptCopy, ProvisionError> {
    partition::read_gpt_copy(device, capacity, header_lba, expected_alternate, primary).map_err(
        |error| match error {
            PartitionError::Block(error) => ProvisionError::Block(error),
            _ => ProvisionError::DegradedGpt,
        },
    )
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
        let offset = index
            .checked_mul(entry_size)
            .ok_or(ProvisionError::ArithmeticOverflow)?;
        let entry = entries
            .get(offset..offset + entry_size)
            .ok_or(ProvisionError::InvalidTable)?;
        if entry.iter().all(|byte| *byte == 0) {
            free_slots.push(index);
            continue;
        }
        if entry[..16].iter().all(|byte| *byte == 0) {
            return Err(ProvisionError::InvalidTable);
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
        let end = last
            .checked_add(1)
            .ok_or(ProvisionError::ArithmeticOverflow)?;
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
            result.push(Extent {
                start: cursor,
                end: extent.start,
            });
        }
        cursor = cursor.max(extent.end);
    }
    if cursor < end {
        result.push(Extent { start: cursor, end });
    }
    result
}

fn has_damaged_gpt_fat32_marker<B: BlockDevice>(
    device: &mut B,
    entries: &[u8],
    entry_count: u32,
    entry_size: usize,
) -> Result<bool, ProvisionError> {
    const SHINU_NAME: [u8; 22] = [
        b'S', 0, b'H', 0, b'I', 0, b'N', 0, b'U', 0, b' ', 0, b'F', 0, b'A', 0, b'T', 0, b'3', 0,
        b'2', 0,
    ];
    for index in 0..entry_count as usize {
        let offset = index
            .checked_mul(entry_size)
            .ok_or(ProvisionError::ArithmeticOverflow)?;
        let entry = entries
            .get(offset..offset + entry_size)
            .ok_or(ProvisionError::InvalidTable)?;
        if entry[..16] != GPT_TYPE_BASIC_DATA && entry[..16] != GPT_TYPE_EFI_SYSTEM {
            continue;
        }
        let name_matches = entry.get(56..56 + SHINU_NAME.len()) == Some(SHINU_NAME.as_slice());
        let start = read_u64(entry, 32)?;
        let last = read_u64(entry, 40)?;
        let partition_sectors = last
            .checked_sub(start)
            .and_then(|length| length.checked_add(1))
            .ok_or(ProvisionError::InvalidTable)?;
        let mut boot = [0u8; SECTOR_SIZE];
        device
            .read_sectors(start, &mut boot)
            .map_err(ProvisionError::Block)?;
        let has_fat32_label = &boot[82..90] == b"FAT32   ";
        if !name_matches && !has_fat32_label {
            continue;
        }
        let bps = read_u16(&boot, 11)?;
        let spc = boot[13];
        let reserved = u32::from(read_u16(&boot, 14)?);
        let fats = u32::from(boot[16]);
        let root_entries = read_u16(&boot, 17)?;
        let total16 = read_u16(&boot, 19)?;
        let fat16 = read_u16(&boot, 22)?;
        let total32 = read_u32(&boot, 32)?;
        let fat32 = read_u32(&boot, 36)?;
        let fs_version = read_u16(&boot, 42)?;
        let root_cluster = read_u32(&boot, 44)? & 0x0FFF_FFFF;
        let fat_area = fats.checked_mul(fat32);
        let first_data = fat_area.and_then(|area| reserved.checked_add(area));
        let cluster_count = first_data.and_then(|first| {
            (first < total32).then_some((total32 - first) / u32::from(spc.max(1)))
        });
        let valid_bpb = boot[510] == 0x55
            && boot[511] == 0xAA
            && bps as usize == SECTOR_SIZE
            && spc != 0
            && spc.is_power_of_two()
            && spc <= 128
            && reserved != 0
            && (1..=2).contains(&fats)
            && root_entries == 0
            && total16 == 0
            && fat16 == 0
            && total32 != 0
            && u64::from(total32) <= partition_sectors
            && fat32 != 0
            && fs_version == 0
            && cluster_count.is_some_and(|count| {
                (FAT32_MIN_CLUSTERS..=0x0FFF_FFEE).contains(&count)
                    && root_cluster >= 2
                    && root_cluster <= count.saturating_add(1)
                    && u64::from(fat32) * 128 >= u64::from(count) + 2
            });
        if !valid_bpb {
            return Ok(true);
        }
    }
    Ok(false)
}

fn inspect_layout<B: BlockDevice>(device: &mut B) -> Result<Layout, ProvisionError> {
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_INSPECT_BEGIN\r\n");
    let info = device.info().map_err(ProvisionError::Block)?;
    if info.device_read_only {
        return Err(ProvisionError::ReadOnly);
    }
    if info.capacity_sectors < 2 {
        return Err(ProvisionError::InvalidTable);
    }

    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_INSPECT_MBR_READ_BEGIN\r\n");
    let mbr =
        partition::read_mbr_sector(device, info.capacity_sectors).map_err(|error| match error {
            PartitionError::Block(error) => ProvisionError::Block(error),
            _ => ProvisionError::InvalidTable,
        })?;
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_INSPECT_MBR_READ_OK\r\n");

    let protective_count = (0..4)
        .filter(|index| mbr[MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE + 4] == MBR_TYPE_PROTECTIVE)
        .count();
    if protective_count != 0 {
        if protective_count != 1 {
            return Err(ProvisionError::DegradedGpt);
        }
        let last_lba = info.capacity_sectors - 1;
        let primary = read_provision_gpt_copy(device, info.capacity_sectors, 1, last_lba, true)?;
        let backup = read_provision_gpt_copy(device, info.capacity_sectors, last_lba, 1, false)?;
        let protective_offset = (0..4)
            .map(|index| MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE)
            .find(|offset| mbr[*offset + 4] == MBR_TYPE_PROTECTIVE)
            .ok_or(ProvisionError::DegradedGpt)?;
        let protective = &mbr[protective_offset..protective_offset + MBR_ENTRY_SIZE];
        let protective_count = u32::try_from(info.capacity_sectors - 1).unwrap_or(u32::MAX);
        if protective[0] != 0
            || u32::from_le_bytes([protective[8], protective[9], protective[10], protective[11]])
                != 1
            || u32::from_le_bytes([
                protective[12],
                protective[13],
                protective[14],
                protective[15],
            ]) != protective_count
            || (0..4).any(|index| {
                let offset = MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE;
                offset != protective_offset
                    && mbr[offset..offset + MBR_ENTRY_SIZE]
                        .iter()
                        .any(|byte| *byte != 0)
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
        if has_damaged_gpt_fat32_marker(
            device,
            &primary.entries,
            primary.entry_count,
            primary.entry_size,
        )? {
            return Err(ProvisionError::ExistingFat32Damaged);
        }
        if occupied.is_empty() {
            return Err(ProvisionError::WholeDiskRequiresInitialization);
        }
        let free = gaps(
            primary.first_usable,
            primary
                .last_usable
                .checked_add(1)
                .ok_or(ProvisionError::ArithmeticOverflow)?,
            &occupied,
        );
        return Ok(Layout {
            table: PartitionTable::Gpt,
            free,
            free_entry_indices,
            mbr_sector: None,
            primary: Some(primary),
            backup: Some(backup),
            capacity: info.capacity_sectors,
        });
    }

    for lba in [1, info.capacity_sectors - 1] {
        #[cfg(feature = "smp-test-hooks")]
        crate::serial_write_raw(if lba == 1 {
            b"SHINU_PROVISION_INSPECT_GPT_PRIMARY_READ_BEGIN\r\n"
        } else {
            b"SHINU_PROVISION_INSPECT_GPT_BACKUP_READ_BEGIN\r\n"
        });
        let mut possible_stale_gpt = [0u8; SECTOR_SIZE];
        device
            .read_sectors(lba, &mut possible_stale_gpt)
            .map_err(ProvisionError::Block)?;
        #[cfg(feature = "smp-test-hooks")]
        crate::serial_write_raw(if lba == 1 {
            b"SHINU_PROVISION_INSPECT_GPT_PRIMARY_READ_OK\r\n"
        } else {
            b"SHINU_PROVISION_INSPECT_GPT_BACKUP_READ_OK\r\n"
        });
        if &possible_stale_gpt[..8] == b"EFI PART" {
            return Err(ProvisionError::DegradedGpt);
        }
    }

    let mut occupied = Vec::new();
    let mut free_entry_indices = Vec::new();
    for index in 0..4 {
        let offset = MBR_TABLE_OFFSET + index * MBR_ENTRY_SIZE;
        let entry = &mbr[offset..offset + MBR_ENTRY_SIZE];
        let kind = entry[4];
        let start = u64::from(u32::from_le_bytes([
            entry[8], entry[9], entry[10], entry[11],
        ]));
        let count = u64::from(u32::from_le_bytes([
            entry[12], entry[13], entry[14], entry[15],
        ]));
        if kind == 0 {
            if entry.iter().any(|byte| *byte != 0) {
                return Err(ProvisionError::InvalidTable);
            }
            free_entry_indices.push(index);
            continue;
        }
        if kind == MBR_TYPE_PROTECTIVE
            || (entry[0] != 0 && entry[0] != 0x80)
            || start == 0
            || count == 0
        {
            return Err(ProvisionError::InvalidTable);
        }
        let end = start
            .checked_add(count)
            .ok_or(ProvisionError::ArithmeticOverflow)?;
        if end > info.capacity_sectors || end > u64::from(u32::MAX) + 1 {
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
    let free = gaps(
        1,
        info.capacity_sectors.min(u64::from(u32::MAX) + 1),
        &occupied,
    );
    Ok(Layout {
        table: PartitionTable::Mbr,
        free,
        free_entry_indices,
        mbr_sector: Some(mbr),
        primary: None,
        backup: None,
        capacity: info.capacity_sectors,
    })
}

fn aligned_candidate(extent: Extent) -> Option<Extent> {
    let aligned_start =
        extent.start.checked_add(ALIGNMENT_SECTORS - 1)? / ALIGNMENT_SECTORS * ALIGNMENT_SECTORS;
    let aligned_end = extent.end / crate::jfs::SECTORS_PER_BLOCK * crate::jfs::SECTORS_PER_BLOCK;
    (aligned_start < aligned_end).then_some(Extent {
        start: aligned_start,
        end: aligned_end,
    })
}

fn choose_plan(
    layout: &Layout,
    requested_sectors: Option<u64>,
) -> Result<ProvisioningPlan, ProvisionError> {
    let entry_index = *layout
        .free_entry_indices
        .first()
        .ok_or(ProvisionError::NoFreeEntry)?;
    let candidates: Vec<Extent> = layout
        .free
        .iter()
        .filter_map(|gap| aligned_candidate(*gap))
        .filter(|candidate| candidate.len() >= JFS_MIN_SECTORS)
        .collect();
    if candidates.is_empty() {
        return Err(ProvisionError::NoFreeExtent);
    }
    let (selected, sector_count) = match requested_sectors {
        None => {
            let selected = *candidates
                .iter()
                .max_by_key(|candidate| candidate.len().min(u64::from(u32::MAX)))
                .unwrap();
            (selected, selected.len().min(u64::from(u32::MAX)))
        }
        Some(size) => {
            if size < JFS_MIN_SECTORS {
                return Err(ProvisionError::TooSmall);
            }
            if size > u64::from(u32::MAX) {
                return Err(ProvisionError::InvalidSize);
            }
            let selected = candidates
                .iter()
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
    let max = layout
        .free
        .iter()
        .filter_map(|gap| aligned_candidate(*gap))
        .map(|candidate| candidate.len().min(u64::from(u32::MAX)))
        .filter(|sectors| *sectors >= JFS_MIN_SECTORS)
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
    let sectors = gib
        .checked_mul(SECTORS_PER_GIB)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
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
        let lba = first_lba
            .checked_add(index as u64)
            .ok_or(ProvisionError::ArithmeticOverflow)?;
        device
            .write_sectors(lba, sector)
            .map_err(ProvisionError::Block)?;
    }
    Ok(())
}

fn flush_if_supported<B: BlockDevice>(device: &mut B) -> Result<(), ProvisionError> {
    if device
        .info()
        .map_err(ProvisionError::Block)?
        .flush_supported
    {
        device.flush().map_err(ProvisionError::Block)?;
    }
    Ok(())
}

fn make_unique_guid(
    layout: &Layout,
    plan: ProvisioningPlan,
    entries: &[u8],
    entry_size: usize,
) -> [u8; 16] {
    let disk_guid = layout
        .primary
        .as_ref()
        .map(|copy| copy.disk_guid)
        .unwrap_or([0; 16]);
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
    device
        .write_sectors(copy.header_lba, &header)
        .map_err(ProvisionError::Block)
}

fn commit_gpt<B: BlockDevice>(
    device: &mut B,
    layout: &Layout,
    plan: ProvisioningPlan,
) -> Result<Partition, ProvisionError> {
    let primary = layout
        .primary
        .as_ref()
        .ok_or(ProvisionError::InvalidTable)?;
    let backup = layout.backup.as_ref().ok_or(ProvisionError::DegradedGpt)?;
    let entry_offset = plan
        .entry_index
        .checked_mul(primary.entry_size)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if entry_offset + primary.entry_size > primary.entries.len()
        || primary.entries[entry_offset..entry_offset + 16]
            .iter()
            .any(|byte| *byte != 0)
    {
        return Err(ProvisionError::StalePlan);
    }
    let end = plan
        .start_lba
        .checked_add(plan.sector_count)
        .and_then(|value| value.checked_sub(1))
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if plan.start_lba < primary.first_usable || end > primary.last_usable {
        return Err(ProvisionError::StalePlan);
    }

    let mut entries = primary.entries.clone();
    let unique_guid = make_unique_guid(layout, plan, &entries, primary.entry_size);
    let entry = &mut entries[entry_offset..entry_offset + primary.entry_size];
    entry.fill(0);
    entry[..16].copy_from_slice(&partition::GPT_TYPE_SHINU_JFS);
    entry[16..32].copy_from_slice(&unique_guid);
    write_u64(entry, 32, plan.start_lba);
    write_u64(entry, 40, end);
    let name = "SHINU JFS".encode_utf16().collect::<Vec<_>>();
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
    let verified_backup =
        read_provision_gpt_copy(device, layout.capacity, backup.header_lba, 1, false)?;
    if verified_backup.entries != entries {
        return Err(ProvisionError::VerificationFailed);
    }

    update_gpt_copy(device, primary, &primary_padded, entries_crc)?;
    flush_if_supported(device)?;
    let verified_primary = read_provision_gpt_copy(
        device,
        layout.capacity,
        primary.header_lba,
        layout.capacity - 1,
        true,
    )?;
    let verified_backup =
        read_provision_gpt_copy(device, layout.capacity, backup.header_lba, 1, false)?;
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
    if !occupied
        .iter()
        .any(|extent| extent.start == plan.start_lba && extent.end == end + 1)
    {
        return Err(ProvisionError::VerificationFailed);
    }
    Ok(Partition {
        start_lba: plan.start_lba,
        sector_count: plan.sector_count,
        kind: PartitionType::Gpt(partition::GPT_TYPE_SHINU_JFS),
    })
}

fn commit_mbr<B: BlockDevice>(
    device: &mut B,
    layout: &Layout,
    plan: ProvisioningPlan,
) -> Result<Partition, ProvisionError> {
    let mut sector = layout.mbr_sector.ok_or(ProvisionError::InvalidTable)?;
    let offset = MBR_TABLE_OFFSET
        .checked_add(plan.entry_index * MBR_ENTRY_SIZE)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if offset + MBR_ENTRY_SIZE > MBR_SIGNATURE_OFFSET
        || sector[offset + 4] != 0
        || plan.start_lba > u64::from(u32::MAX)
        || plan.sector_count > u64::from(u32::MAX)
    {
        return Err(ProvisionError::StalePlan);
    }
    let end = plan
        .start_lba
        .checked_add(plan.sector_count)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    if end > layout.capacity {
        return Err(ProvisionError::StalePlan);
    }
    sector[offset..offset + MBR_ENTRY_SIZE].fill(0);
    sector[offset + 4] = partition::MBR_TYPE_SHINU_JFS;
    sector[offset + 8..offset + 12].copy_from_slice(&(plan.start_lba as u32).to_le_bytes());
    sector[offset + 12..offset + 16].copy_from_slice(&(plan.sector_count as u32).to_le_bytes());
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_MBR_WRITE_BEGIN\r\n");
    device
        .write_sectors(0, &sector)
        .map_err(ProvisionError::Block)?;
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_MBR_WRITE_OK\r\n");
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_MBR_FLUSH_BEGIN\r\n");
    flush_if_supported(device)?;
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_MBR_FLUSH_OK\r\n");
    let mut readback = [0u8; SECTOR_SIZE];
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_MBR_READ_BEGIN\r\n");
    device
        .read_sectors(0, &mut readback)
        .map_err(ProvisionError::Block)?;
    #[cfg(feature = "smp-test-hooks")]
    crate::serial_write_raw(b"SHINU_PROVISION_MBR_READ_OK\r\n");
    if readback != sector
        || readback[MBR_SIGNATURE_OFFSET] != 0x55
        || readback[MBR_SIGNATURE_OFFSET + 1] != 0xAA
    {
        return Err(ProvisionError::VerificationFailed);
    }
    Ok(Partition {
        start_lba: plan.start_lba,
        sector_count: plan.sector_count,
        kind: PartitionType::Mbr(partition::MBR_TYPE_SHINU_JFS),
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
    let plan_end = plan
        .start_lba
        .checked_add(plan.sector_count)
        .ok_or(ProvisionError::ArithmeticOverflow)?;
    let contained = layout.free.iter().any(|gap| {
        aligned_candidate(*gap)
            .is_some_and(|candidate| plan.start_lba >= candidate.start && plan_end <= candidate.end)
    });
    if !contained
        || plan.sector_count < JFS_MIN_SECTORS
        || plan.sector_count > u64::from(u32::MAX)
        || plan.start_lba % ALIGNMENT_SECTORS != 0
    {
        return Err(ProvisionError::StalePlan);
    }
    match layout.table {
        PartitionTable::Mbr => commit_mbr(device, &layout, plan),
        PartitionTable::Gpt => commit_gpt(device, &layout, plan),
    }
}
