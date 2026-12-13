use alloc::vec::Vec;

use crate::block::{BlockDevice, BlockError, SECTOR_SIZE};

pub(crate) const MBR_PARTITION_TABLE_OFFSET: usize = 446;
pub(crate) const MBR_PARTITION_ENTRY_SIZE: usize = 16;
pub(crate) const MBR_SIGNATURE_OFFSET: usize = 510;
const MBR_TYPE_FAT32_CHS: u8 = 0x0B;
const MBR_TYPE_FAT32_LBA: u8 = 0x0C;
pub const MBR_TYPE_SHINU_JFS: u8 = 0xDA;
pub(crate) const MBR_TYPE_PROTECTIVE_GPT: u8 = 0xEE;

const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const GPT_REVISION_1_0: u32 = 0x0001_0000;
const GPT_HEADER_MIN_SIZE: usize = 92;
const GPT_ENTRY_MIN_SIZE: usize = 128;
const GPT_ENTRY_MAX_SIZE: usize = 4096;
const GPT_MAX_ENTRY_COUNT: u32 = 8192;
const GPT_MIN_ARRAY_BYTES: usize = 16 * 1024;
const GPT_MAX_ARRAY_BYTES: usize = 1024 * 1024;

pub const GPT_TYPE_EFI_SYSTEM: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];
pub const GPT_TYPE_BASIC_DATA: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];
pub const GPT_TYPE_SHINU_JFS: [u8; 16] = [
    0x80, 0x53, 0x27, 0x9D, 0xAD, 0x40, 0x32, 0x4A, 0x9A, 0x2F, 0x53, 0x48, 0x4A, 0x46, 0x53, 0x31,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionType {
    Mbr(u8),
    Gpt([u8; 16]),
}

impl PartitionType {
    pub fn supports_jfs(self) -> bool {
        matches!(self, Self::Mbr(MBR_TYPE_SHINU_JFS))
            || matches!(self, Self::Gpt(guid) if guid == GPT_TYPE_SHINU_JFS)
    }

    pub fn supports_fat32(self) -> bool {
        match self {
            Self::Mbr(MBR_TYPE_FAT32_CHS | MBR_TYPE_FAT32_LBA) => true,
            Self::Gpt(guid) => guid == GPT_TYPE_EFI_SYSTEM || guid == GPT_TYPE_BASIC_DATA,
            Self::Mbr(_) => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Partition {
    pub start_lba: u64,
    pub sector_count: u64,
    pub kind: PartitionType,
}

pub(crate) struct GptCopy {
    pub(crate) header_lba: u64,
    pub(crate) entries_lba: u64,
    pub(crate) header_size: usize,
    pub(crate) first_usable: u64,
    pub(crate) last_usable: u64,
    pub(crate) disk_guid: [u8; 16],
    pub(crate) entry_count: u32,
    pub(crate) entry_size: usize,
    pub(crate) entries: Vec<u8>,
    pub(crate) padded_entries: Vec<u8>,
    pub(crate) header: [u8; SECTOR_SIZE],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionError {
    Block(BlockError),
    InvalidMbrSignature,
    InvalidPartitionEntry,
    InvalidGptHeader,
    InvalidGptPartitionArray,
}

pub(crate) fn read_mbr_sector<B: BlockDevice>(
    device: &mut B,
    capacity_sectors: u64,
) -> Result<[u8; SECTOR_SIZE], PartitionError> {
    if capacity_sectors < 2 {
        return Err(PartitionError::InvalidMbrSignature);
    }
    let mut sector = [0u8; SECTOR_SIZE];
    device
        .read_sectors(0, &mut sector)
        .map_err(PartitionError::Block)?;
    if sector[MBR_SIGNATURE_OFFSET] != 0x55 || sector[MBR_SIGNATURE_OFFSET + 1] != 0xAA {
        return Err(PartitionError::InvalidMbrSignature);
    }
    Ok(sector)
}

/// Finds the first FAT32-compatible partition in an MBR or GPT disk layout.
///
/// GPT is detected through the protective MBR. The primary table is preferred;
/// if its header or entry array is invalid, the backup copy is validated and
/// used instead. Every returned partition is checked against the device size.
pub fn find_first_fat32<B: BlockDevice>(
    device: &mut B,
) -> Result<Option<Partition>, PartitionError> {
    let info = device.info().map_err(PartitionError::Block)?;
    if info.capacity_sectors < 2 {
        return Err(PartitionError::InvalidMbrSignature);
    }

    let sector = read_mbr_sector(device, info.capacity_sectors)?;

    let has_protective_mbr = (0..4).any(|index| {
        let offset = MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        sector[offset + 4] == MBR_TYPE_PROTECTIVE_GPT
    });

    if has_protective_mbr {
        find_first_gpt_fat32(device, info.capacity_sectors)
    } else {
        find_first_mbr_fat32(&sector, info.capacity_sectors)
    }
}

/// Finds a partition carrying the Shinu JFS type hint. The returned partition is
/// not trusted until the JFS superblock and all filesystem geometry are validated.
pub fn find_first_jfs<B: BlockDevice>(device: &mut B) -> Result<Option<Partition>, PartitionError> {
    let info = device.info().map_err(PartitionError::Block)?;
    if info.capacity_sectors < 2 {
        return Err(PartitionError::InvalidMbrSignature);
    }
    let sector = read_mbr_sector(device, info.capacity_sectors)?;
    let protective = (0..4).any(|index| {
        let offset = MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        sector[offset + 4] == MBR_TYPE_PROTECTIVE_GPT
    });
    if protective {
        find_first_gpt_jfs(device, info.capacity_sectors)
    } else {
        find_first_mbr_jfs(&sector, info.capacity_sectors)
    }
}

fn find_first_mbr_jfs(
    sector: &[u8; SECTOR_SIZE],
    capacity_sectors: u64,
) -> Result<Option<Partition>, PartitionError> {
    for index in 0..4 {
        let offset = MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let entry = &sector[offset..offset + MBR_PARTITION_ENTRY_SIZE];
        if entry[4] != MBR_TYPE_SHINU_JFS {
            continue;
        }
        if entry[0] != 0 && entry[0] != 0x80 {
            return Err(PartitionError::InvalidPartitionEntry);
        }
        let start_lba = u64::from(u32::from_le_bytes(
            entry[8..12]
                .try_into()
                .map_err(|_| PartitionError::InvalidPartitionEntry)?,
        ));
        let sector_count = u64::from(u32::from_le_bytes(
            entry[12..16]
                .try_into()
                .map_err(|_| PartitionError::InvalidPartitionEntry)?,
        ));
        let end = start_lba
            .checked_add(sector_count)
            .ok_or(PartitionError::InvalidPartitionEntry)?;
        if start_lba == 0 || sector_count == 0 || end > capacity_sectors {
            return Err(PartitionError::InvalidPartitionEntry);
        }
        return Ok(Some(Partition {
            start_lba,
            sector_count,
            kind: PartitionType::Mbr(MBR_TYPE_SHINU_JFS),
        }));
    }
    Ok(None)
}

fn find_first_gpt_jfs<B: BlockDevice>(
    device: &mut B,
    capacity_sectors: u64,
) -> Result<Option<Partition>, PartitionError> {
    let backup_lba = capacity_sectors
        .checked_sub(1)
        .ok_or(PartitionError::InvalidGptHeader)?;
    let primary = read_gpt_copy(device, capacity_sectors, 1, backup_lba, true)
        .and_then(|copy| find_first_gpt_jfs_in_copy(&copy));
    match primary {
        Ok(partition) => Ok(partition),
        Err(PartitionError::Block(error)) => Err(PartitionError::Block(error)),
        Err(primary_error) => {
            let backup = read_gpt_copy(device, capacity_sectors, backup_lba, 1, false)
                .and_then(|copy| find_first_gpt_jfs_in_copy(&copy));
            match backup {
                Ok(partition) => Ok(partition),
                Err(PartitionError::Block(error)) => Err(PartitionError::Block(error)),
                Err(_) => Err(primary_error),
            }
        }
    }
}

fn find_first_gpt_jfs_in_copy(copy: &GptCopy) -> Result<Option<Partition>, PartitionError> {
    for entry in copy.entries.chunks_exact(copy.entry_size) {
        let guid: [u8; 16] = entry[..16]
            .try_into()
            .map_err(|_| PartitionError::InvalidGptPartitionArray)?;
        if guid != GPT_TYPE_SHINU_JFS {
            continue;
        }
        if entry[16..32].iter().all(|byte| *byte == 0) {
            return Err(PartitionError::InvalidGptPartitionArray);
        }
        let start_lba = read_u64(entry, 32)?;
        let last_lba = read_u64(entry, 40)?;
        if start_lba < copy.first_usable || last_lba > copy.last_usable || start_lba > last_lba {
            return Err(PartitionError::InvalidGptPartitionArray);
        }
        let sector_count = last_lba
            .checked_sub(start_lba)
            .and_then(|v| v.checked_add(1))
            .ok_or(PartitionError::InvalidGptPartitionArray)?;
        return Ok(Some(Partition {
            start_lba,
            sector_count,
            kind: PartitionType::Gpt(guid),
        }));
    }
    Ok(None)
}

fn find_first_mbr_fat32(
    sector: &[u8; SECTOR_SIZE],
    capacity_sectors: u64,
) -> Result<Option<Partition>, PartitionError> {
    for index in 0..4 {
        let start = MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let entry = &sector[start..start + MBR_PARTITION_ENTRY_SIZE];
        let partition_type = entry[4];

        if !matches!(partition_type, MBR_TYPE_FAT32_CHS | MBR_TYPE_FAT32_LBA) {
            continue;
        }

        let status = entry[0];
        if status != 0x00 && status != 0x80 {
            return Err(PartitionError::InvalidPartitionEntry);
        }

        let start_lba = u64::from(u32::from_le_bytes([
            entry[8], entry[9], entry[10], entry[11],
        ]));
        let sector_count = u64::from(u32::from_le_bytes([
            entry[12], entry[13], entry[14], entry[15],
        ]));
        let end_lba = start_lba
            .checked_add(sector_count)
            .ok_or(PartitionError::InvalidPartitionEntry)?;

        if start_lba == 0 || sector_count == 0 || end_lba > capacity_sectors {
            return Err(PartitionError::InvalidPartitionEntry);
        }

        return Ok(Some(Partition {
            start_lba,
            sector_count,
            kind: PartitionType::Mbr(partition_type),
        }));
    }

    Ok(None)
}

fn find_first_gpt_fat32<B: BlockDevice>(
    device: &mut B,
    capacity_sectors: u64,
) -> Result<Option<Partition>, PartitionError> {
    let backup_lba = capacity_sectors
        .checked_sub(1)
        .ok_or(PartitionError::InvalidGptHeader)?;

    let primary_result = read_gpt_copy(device, capacity_sectors, 1, backup_lba, true)
        .and_then(|copy| find_first_gpt_fat32_in_copy(device, &copy));
    match primary_result {
        Ok(partition) => Ok(partition),
        Err(PartitionError::Block(error)) => Err(PartitionError::Block(error)),
        Err(primary_error) => {
            let backup_result = read_gpt_copy(device, capacity_sectors, backup_lba, 1, false)
                .and_then(|copy| find_first_gpt_fat32_in_copy(device, &copy));
            match backup_result {
                Ok(partition) => Ok(partition),
                Err(PartitionError::Block(error)) => Err(PartitionError::Block(error)),
                Err(_) => Err(primary_error),
            }
        }
    }
}

fn find_first_gpt_fat32_in_copy<B: BlockDevice>(
    device: &mut B,
    copy: &GptCopy,
) -> Result<Option<Partition>, PartitionError> {
    let mut basic_data_fat32 = None;
    let mut efi_system_fat32 = None;
    for entry in copy.entries.chunks_exact(copy.entry_size) {
        let type_guid: [u8; 16] = entry[..16]
            .try_into()
            .map_err(|_| PartitionError::InvalidGptPartitionArray)?;
        if type_guid.iter().all(|byte| *byte == 0) {
            continue;
        }
        if entry[16..32].iter().all(|byte| *byte == 0) {
            return Err(PartitionError::InvalidGptPartitionArray);
        }
        let start_lba = read_u64(entry, 32)?;
        let last_partition_lba = read_u64(entry, 40)?;
        if start_lba < copy.first_usable
            || last_partition_lba > copy.last_usable
            || start_lba > last_partition_lba
        {
            return Err(PartitionError::InvalidGptPartitionArray);
        }
        let is_basic_data = type_guid == GPT_TYPE_BASIC_DATA;
        let is_efi_system = type_guid == GPT_TYPE_EFI_SYSTEM;
        if !is_basic_data && !is_efi_system {
            continue;
        }
        let sector_count = last_partition_lba
            .checked_sub(start_lba)
            .and_then(|length| length.checked_add(1))
            .ok_or(PartitionError::InvalidGptPartitionArray)?;
        if !looks_like_fat32(device, start_lba, sector_count)? {
            continue;
        }
        let candidate = Partition {
            start_lba,
            sector_count,
            kind: PartitionType::Gpt(type_guid),
        };
        if is_basic_data {
            if basic_data_fat32.is_none() {
                basic_data_fat32 = Some(candidate);
            }
        } else if efi_system_fat32.is_none() {
            efi_system_fat32 = Some(candidate);
        }
    }
    Ok(basic_data_fat32.or(efi_system_fat32))
}

pub(crate) fn read_gpt_copy<B: BlockDevice>(
    device: &mut B,
    capacity_sectors: u64,
    header_lba: u64,
    expected_alternate_lba: u64,
    primary: bool,
) -> Result<GptCopy, PartitionError> {
    let last_lba = capacity_sectors
        .checked_sub(1)
        .ok_or(PartitionError::InvalidGptHeader)?;
    let mut header_sector = [0u8; SECTOR_SIZE];
    device
        .read_sectors(header_lba, &mut header_sector)
        .map_err(PartitionError::Block)?;
    if &header_sector[..8] != GPT_SIGNATURE {
        return Err(PartitionError::InvalidGptHeader);
    }

    let revision = read_u32(&header_sector, 8)?;
    let header_size = read_u32(&header_sector, 12)? as usize;
    let stored_header_crc = read_u32(&header_sector, 16)?;
    let reserved = read_u32(&header_sector, 20)?;
    let current_lba = read_u64(&header_sector, 24)?;
    let alternate_lba = read_u64(&header_sector, 32)?;
    let first_usable_lba = read_u64(&header_sector, 40)?;
    let last_usable_lba = read_u64(&header_sector, 48)?;
    let disk_guid: [u8; 16] = header_sector[56..72]
        .try_into()
        .map_err(|_| PartitionError::InvalidGptHeader)?;
    let entries_lba = read_u64(&header_sector, 72)?;
    let entry_count = read_u32(&header_sector, 80)?;
    let entry_size = read_u32(&header_sector, 84)? as usize;
    let entries_crc = read_u32(&header_sector, 88)?;

    if revision != GPT_REVISION_1_0
        || !(GPT_HEADER_MIN_SIZE..=SECTOR_SIZE).contains(&header_size)
        || reserved != 0
        || header_sector[header_size..].iter().any(|byte| *byte != 0)
        || current_lba != header_lba
        || alternate_lba != expected_alternate_lba
        || first_usable_lba < 2
        || first_usable_lba > last_usable_lba
        || last_usable_lba >= last_lba
        || disk_guid.iter().all(|byte| *byte == 0)
    {
        return Err(PartitionError::InvalidGptHeader);
    }
    let mut header_for_crc = header_sector;
    header_for_crc[16..20].fill(0);
    if crc32(&header_for_crc[..header_size]) != stored_header_crc {
        return Err(PartitionError::InvalidGptHeader);
    }
    if entry_count == 0
        || entry_count > GPT_MAX_ENTRY_COUNT
        || !(GPT_ENTRY_MIN_SIZE..=GPT_ENTRY_MAX_SIZE).contains(&entry_size)
        || !entry_size.is_power_of_two()
    {
        return Err(PartitionError::InvalidGptHeader);
    }

    let entries_bytes = u64::from(entry_count)
        .checked_mul(entry_size as u64)
        .ok_or(PartitionError::InvalidGptHeader)?;
    let entries_len =
        usize::try_from(entries_bytes).map_err(|_| PartitionError::InvalidGptHeader)?;
    if !(GPT_MIN_ARRAY_BYTES..=GPT_MAX_ARRAY_BYTES).contains(&entries_len) {
        return Err(PartitionError::InvalidGptHeader);
    }
    let entries_sectors = entries_bytes
        .checked_add(SECTOR_SIZE as u64 - 1)
        .ok_or(PartitionError::InvalidGptHeader)?
        / SECTOR_SIZE as u64;
    let entries_end_lba = entries_lba
        .checked_add(entries_sectors)
        .ok_or(PartitionError::InvalidGptHeader)?;
    let entries_location_valid = if primary {
        entries_lba > header_lba && entries_end_lba <= first_usable_lba
    } else {
        entries_lba > last_usable_lba && entries_end_lba <= header_lba
    };
    if !entries_location_valid || entries_end_lba > capacity_sectors {
        return Err(PartitionError::InvalidGptHeader);
    }

    let padded_len = usize::try_from(entries_sectors)
        .ok()
        .and_then(|count| count.checked_mul(SECTOR_SIZE))
        .ok_or(PartitionError::InvalidGptHeader)?;
    let mut padded_entries = Vec::new();
    padded_entries
        .try_reserve_exact(padded_len)
        .map_err(|_| PartitionError::InvalidGptPartitionArray)?;
    padded_entries.resize(padded_len, 0);
    for (index, sector) in padded_entries.chunks_exact_mut(SECTOR_SIZE).enumerate() {
        let lba = entries_lba
            .checked_add(index as u64)
            .ok_or(PartitionError::InvalidGptPartitionArray)?;
        device
            .read_sectors(lba, sector)
            .map_err(PartitionError::Block)?;
    }
    let entries = padded_entries[..entries_len].to_vec();
    if crc32(&entries) != entries_crc {
        return Err(PartitionError::InvalidGptPartitionArray);
    }

    Ok(GptCopy {
        header_lba,
        entries_lba,
        header_size,
        first_usable: first_usable_lba,
        last_usable: last_usable_lba,
        disk_guid,
        entry_count,
        entry_size,
        entries,
        padded_entries,
        header: header_sector,
    })
}

fn looks_like_fat32<B: BlockDevice>(
    device: &mut B,
    start_lba: u64,
    partition_sectors: u64,
) -> Result<bool, PartitionError> {
    if partition_sectors == 0 {
        return Ok(false);
    }

    let mut boot_sector = [0u8; SECTOR_SIZE];
    device
        .read_sectors(start_lba, &mut boot_sector)
        .map_err(PartitionError::Block)?;

    if boot_sector[510] != 0x55 || boot_sector[511] != 0xAA {
        return Ok(false);
    }

    let bytes_per_sector = read_u16(&boot_sector, 11)?;
    let sectors_per_cluster = boot_sector[13];
    let reserved_sectors = u32::from(read_u16(&boot_sector, 14)?);
    let fat_count = u32::from(boot_sector[16]);
    let root_entry_count = read_u16(&boot_sector, 17)?;
    let total_sectors_16 = read_u16(&boot_sector, 19)?;
    let fat_size_16 = read_u16(&boot_sector, 22)?;
    let total_sectors = read_u32(&boot_sector, 32)?;
    let fat_size_sectors = read_u32(&boot_sector, 36)?;
    let root_cluster = read_u32(&boot_sector, 44)? & 0x0FFF_FFFF;

    if bytes_per_sector as usize != SECTOR_SIZE
        || sectors_per_cluster == 0
        || !sectors_per_cluster.is_power_of_two()
        || sectors_per_cluster > 128
        || reserved_sectors == 0
        || !(1..=2).contains(&fat_count)
        || root_entry_count != 0
        || total_sectors_16 != 0
        || fat_size_16 != 0
        || total_sectors == 0
        || u64::from(total_sectors) > partition_sectors
        || fat_size_sectors == 0
    {
        return Ok(false);
    }

    let fat_area_sectors = fat_count
        .checked_mul(fat_size_sectors)
        .ok_or(PartitionError::InvalidGptPartitionArray)?;
    let first_data_sector = reserved_sectors
        .checked_add(fat_area_sectors)
        .ok_or(PartitionError::InvalidGptPartitionArray)?;
    if first_data_sector >= total_sectors {
        return Ok(false);
    }

    let cluster_count = (total_sectors - first_data_sector) / u32::from(sectors_per_cluster);
    if !(65_525..=0x0FFF_FFEE).contains(&cluster_count)
        || root_cluster < 2
        || root_cluster >= cluster_count + 2
    {
        return Ok(false);
    }

    let fat_entry_capacity = u64::from(fat_size_sectors)
        .checked_mul((SECTOR_SIZE / 4) as u64)
        .ok_or(PartitionError::InvalidGptPartitionArray)?;
    Ok(fat_entry_capacity >= u64::from(cluster_count) + 2)
}

pub(crate) fn crc32(bytes: &[u8]) -> u32 {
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

pub(crate) fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, PartitionError> {
    let value = bytes
        .get(offset..offset + 2)
        .ok_or(PartitionError::InvalidGptHeader)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

pub(crate) fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, PartitionError> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or(PartitionError::InvalidGptHeader)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

pub(crate) fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, PartitionError> {
    let value = bytes
        .get(offset..offset + 8)
        .ok_or(PartitionError::InvalidGptHeader)?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}
