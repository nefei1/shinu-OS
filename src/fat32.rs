use alloc::{string::String, vec::Vec};

use crate::{
    block::{BlockDevice, BlockError, SECTOR_SIZE},
    fat32_lfn::{self, DirectorySlot, LongNameState},
    partition::Partition,
};

const FAT32_EOC_MIN: u32 = 0x0FFF_FFF8;
const FAT32_RESERVED_MIN: u32 = 0x0FFF_FFF0;
const FAT32_BAD_CLUSTER: u32 = 0x0FFF_FFF7;
const FAT32_MIN_CLUSTER_COUNT: u32 = 65_525;

const DIRECTORY_ATTRIBUTE: u8 = 0x10;
const VOLUME_LABEL_ATTRIBUTE: u8 = 0x08;
const LONG_NAME_ATTRIBUTE: u8 = 0x0F;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fat32Error {
    Block(BlockError),
    InvalidBootSector,
    UnsupportedFormat,
    CorruptVolume,
    InvalidPath,
    NotFound,
    AlreadyExists,
    NoSpace,
    FileTooLarge,
    DirectoryNotEmpty,
    IsDirectory,
    NotDirectory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolumeInfo {
    pub partition_start_lba: u64,
    pub total_sectors: u32,
    pub cluster_count: u32,
    pub sectors_per_cluster: u8,
    pub root_cluster: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct File {
    first_cluster: u32,
    cached_cluster: u32,
    cached_cluster_index: u32,
    size: u32,
    offset: u64,
    directory_sector: u64,
    directory_offset: usize,
    short_name: [u8; 11],
}

impl File {
    pub(crate) const fn directory_identity(&self) -> (u64, usize) {
        (self.directory_sector, self.directory_offset)
    }

    pub const fn size(&self) -> u64 {
        self.size as u64
    }

    pub const fn position(&self) -> u64 {
        self.offset
    }

    pub fn rewind(&mut self) {
        self.offset = 0;
        self.cached_cluster = self.first_cluster;
        self.cached_cluster_index = 0;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryEntryInfo {
    pub name: String,
    pub short_name: [u8; 11],
    pub attributes: u8,
    pub size: u32,
}

impl DirectoryEntryInfo {
    #[allow(dead_code)] // Kept as part of the shared directory-entry API.
    pub const fn is_directory(&self) -> bool {
        self.attributes & DIRECTORY_ATTRIBUTE != 0
    }
}

#[derive(Clone, Debug)]
struct DirectoryEntry {
    name: String,
    short_name: [u8; 11],
    attributes: u8,
    first_cluster: u32,
    size: u32,
    directory_sector: u64,
    directory_offset: usize,
    lfn_slots: [DirectorySlot; fat32_lfn::MAX_LFN_ENTRIES],
    lfn_count: u8,
}

#[derive(Clone)]
pub struct DirectoryCursor {
    directory_cluster: u32,
    cluster: u32,
    sector_index: usize,
    slot_index: usize,
    traversed_clusters: u32,
    long_name_state: LongNameState,
    sector: [u8; SECTOR_SIZE],
    sector_loaded: bool,
    ended: bool,
}

impl DirectoryCursor {
    fn new(directory_cluster: u32) -> Self {
        Self {
            directory_cluster,
            cluster: directory_cluster,
            sector_index: 0,
            slot_index: 0,
            traversed_clusters: 0,
            long_name_state: LongNameState::new(),
            sector: [0; SECTOR_SIZE],
            sector_loaded: false,
            ended: false,
        }
    }

    fn next_entry<B: BlockDevice>(
        &mut self,
        volume: &Volume,
        device: &mut B,
    ) -> Result<Option<DirectoryEntry>, Fat32Error> {
        if self.ended {
            return Ok(None);
        }
        loop {
            if self.sector_index >= usize::from(volume.sectors_per_cluster) {
                let Some(next) = volume.next_cluster(device, self.cluster)? else {
                    self.ended = true;
                    return Ok(None);
                };
                self.cluster = next;
                self.sector_index = 0;
                self.slot_index = 0;
                self.sector_loaded = false;
                self.traversed_clusters = self.traversed_clusters.saturating_add(1);
                if self.traversed_clusters >= volume.cluster_count {
                    return Err(Fat32Error::CorruptVolume);
                }
            }

            if self.slot_index >= SECTOR_SIZE / 32 {
                self.sector_index += 1;
                self.slot_index = 0;
                self.sector_loaded = false;
                continue;
            }

            if !self.sector_loaded {
                let lba = volume
                    .cluster_lba(self.cluster)?
                    .checked_add(self.sector_index as u64)
                    .ok_or(Fat32Error::CorruptVolume)?;
                device
                    .read_sectors(lba, &mut self.sector)
                    .map_err(Fat32Error::Block)?;
                self.sector_loaded = true;
            }

            let slot_index = self.slot_index;
            self.slot_index += 1;
            let offset = slot_index * 32;
            let raw_entry = &self.sector[offset..offset + 32];
            if raw_entry[0] == 0 {
                self.long_name_state.reset();
                self.ended = true;
                return Ok(None);
            }
            if raw_entry[0] == 0xE5 {
                self.long_name_state.reset();
                continue;
            }

            let lba = volume
                .cluster_lba(self.cluster)?
                .checked_add(self.sector_index as u64)
                .ok_or(Fat32Error::CorruptVolume)?;
            let slot = DirectorySlot {
                sector_lba: lba,
                offset,
            };
            let attributes = raw_entry[11];
            if attributes == LONG_NAME_ATTRIBUTE {
                let _ = self.long_name_state.push(slot, raw_entry);
                continue;
            }

            let mut short_name = [0u8; 11];
            short_name.copy_from_slice(&raw_entry[..11]);
            let decoded_name = self.long_name_state.decode(&short_name);
            let (lfn_slots, lfn_count) = self.long_name_state.slots();
            self.long_name_state.reset();
            if attributes & VOLUME_LABEL_ATTRIBUTE != 0
                || short_name == *b".          "
                || short_name == *b"..         "
            {
                continue;
            }

            let name = decoded_name
                .unwrap_or_else(|| fat32_lfn::format_short_name(&short_name, raw_entry[12]));
            let high_cluster = u32::from(read_u16(raw_entry, 20)?);
            let low_cluster = u32::from(read_u16(raw_entry, 26)?);
            let first_cluster = ((high_cluster << 16) | low_cluster) & 0x0FFF_FFFF;
            let size = read_u32(raw_entry, 28)?;
            return Ok(Some(DirectoryEntry {
                name,
                short_name,
                attributes,
                first_cluster,
                size,
                directory_sector: lba,
                directory_offset: offset,
                lfn_slots,
                lfn_count,
            }));
        }
    }

    pub const fn directory_cluster(&self) -> u32 {
        self.directory_cluster
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Volume {
    partition: Partition,
    fat_start_lba: u64,
    data_start_lba: u64,
    fat_size_sectors: u32,
    fat_count: u8,
    active_fat: u8,
    mirrored_fats: bool,
    fs_info_lba: Option<u64>,
    backup_fs_info_lba: Option<u64>,
    total_sectors: u32,
    sectors_per_cluster: u8,
    cluster_count: u32,
    root_cluster: u32,
}

impl Volume {
    pub fn mount<B: BlockDevice>(device: &mut B, partition: Partition) -> Result<Self, Fat32Error> {
        if !partition.kind.supports_fat32() {
            return Err(Fat32Error::UnsupportedFormat);
        }

        let device_info = device.info().map_err(Fat32Error::Block)?;
        let partition_end = partition
            .start_lba
            .checked_add(partition.sector_count)
            .ok_or(Fat32Error::CorruptVolume)?;
        if partition.start_lba == 0
            || partition.sector_count == 0
            || partition_end > device_info.capacity_sectors
        {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut boot_sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(partition.start_lba, &mut boot_sector)
            .map_err(Fat32Error::Block)?;

        if boot_sector[510] != 0x55 || boot_sector[511] != 0xAA {
            return Err(Fat32Error::InvalidBootSector);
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
        let ext_flags = read_u16(&boot_sector, 40)?;
        let fs_version = read_u16(&boot_sector, 42)?;
        let root_cluster = read_u32(&boot_sector, 44)? & 0x0FFF_FFFF;
        let fs_info_sector = read_u16(&boot_sector, 48)?;
        let backup_boot_sector = read_u16(&boot_sector, 50)?;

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
            || fat_size_sectors == 0
            || fs_version != 0
        {
            return Err(Fat32Error::UnsupportedFormat);
        }

        if u64::from(total_sectors) > partition.sector_count {
            return Err(Fat32Error::CorruptVolume);
        }

        let fat_area_sectors = fat_count
            .checked_mul(fat_size_sectors)
            .ok_or(Fat32Error::CorruptVolume)?;
        let first_data_sector = reserved_sectors
            .checked_add(fat_area_sectors)
            .ok_or(Fat32Error::CorruptVolume)?;
        if first_data_sector >= total_sectors {
            return Err(Fat32Error::CorruptVolume);
        }

        let data_sectors = total_sectors - first_data_sector;
        let cluster_count = data_sectors / u32::from(sectors_per_cluster);
        if cluster_count < FAT32_MIN_CLUSTER_COUNT || cluster_count > 0x0FFF_FFEE {
            return Err(Fat32Error::UnsupportedFormat);
        }

        let fat_entry_capacity = u64::from(fat_size_sectors)
            .checked_mul((SECTOR_SIZE / size_of_u32()) as u64)
            .ok_or(Fat32Error::CorruptVolume)?;
        if fat_entry_capacity < u64::from(cluster_count) + 2 {
            return Err(Fat32Error::CorruptVolume);
        }

        let active_fat = if ext_flags & 0x0080 != 0 {
            u32::from(ext_flags & 0x000F)
        } else {
            0
        };
        if active_fat >= fat_count {
            return Err(Fat32Error::CorruptVolume);
        }

        let fat_start_lba = partition
            .start_lba
            .checked_add(u64::from(reserved_sectors))
            .ok_or(Fat32Error::CorruptVolume)?;
        let data_start_lba = partition
            .start_lba
            .checked_add(u64::from(first_data_sector))
            .ok_or(Fat32Error::CorruptVolume)?;
        let fs_info_lba = if fs_info_sector != 0
            && fs_info_sector != u16::MAX
            && u32::from(fs_info_sector) < reserved_sectors
        {
            Some(
                partition
                    .start_lba
                    .checked_add(u64::from(fs_info_sector))
                    .ok_or(Fat32Error::CorruptVolume)?,
            )
        } else {
            None
        };
        let backup_fs_info_lba = if fs_info_lba.is_some()
            && backup_boot_sector != 0
            && backup_boot_sector != u16::MAX
            && u32::from(backup_boot_sector)
                .checked_add(u32::from(fs_info_sector))
                .is_some_and(|offset| offset < reserved_sectors)
        {
            Some(
                partition
                    .start_lba
                    .checked_add(u64::from(backup_boot_sector))
                    .and_then(|lba| lba.checked_add(u64::from(fs_info_sector)))
                    .ok_or(Fat32Error::CorruptVolume)?,
            )
        } else {
            None
        };
        let root_last_cluster = cluster_count
            .checked_add(1)
            .ok_or(Fat32Error::CorruptVolume)?;

        if root_cluster < 2 || root_cluster > root_last_cluster {
            return Err(Fat32Error::CorruptVolume);
        }

        let volume = Self {
            partition,
            fat_start_lba,
            data_start_lba,
            fat_size_sectors,
            fat_count: fat_count as u8,
            active_fat: active_fat as u8,
            mirrored_fats: ext_flags & 0x0080 == 0,
            fs_info_lba,
            backup_fs_info_lba,
            total_sectors,
            sectors_per_cluster,
            cluster_count,
            root_cluster,
        };

        // Validate that the root cluster is allocated and not marked bad.
        let root_entry = volume.read_fat_entry(device, root_cluster)?;
        if root_entry <= 1
            || root_entry == FAT32_BAD_CLUSTER
            || (root_entry >= FAT32_RESERVED_MIN && root_entry < FAT32_EOC_MIN)
            || (root_entry < FAT32_EOC_MIN && !volume.is_valid_cluster(root_entry))
        {
            return Err(Fat32Error::CorruptVolume);
        }

        Ok(volume)
    }

    pub const fn info(&self) -> VolumeInfo {
        VolumeInfo {
            partition_start_lba: self.partition.start_lba,
            total_sectors: self.total_sectors,
            cluster_count: self.cluster_count,
            sectors_per_cluster: self.sectors_per_cluster,
            root_cluster: self.root_cluster,
        }
    }

    /// Returns free data capacity by counting unallocated entries in the active FAT.
    pub fn free_bytes<B: BlockDevice>(&self, device: &mut B) -> Result<u64, Fat32Error> {
        let fat_index = if self.mirrored_fats {
            0
        } else {
            u64::from(self.active_fat)
        };
        let fat_offset = fat_index
            .checked_mul(u64::from(self.fat_size_sectors))
            .ok_or(Fat32Error::CorruptVolume)?;
        let entries_per_sector = SECTOR_SIZE / size_of_u32();
        let last_cluster = u64::from(self.cluster_count)
            .checked_add(1)
            .ok_or(Fat32Error::CorruptVolume)?;
        let mut free_clusters = 0u64;

        for sector_offset in 0..self.fat_size_sectors {
            let lba = self
                .fat_start_lba
                .checked_add(fat_offset)
                .and_then(|base| base.checked_add(u64::from(sector_offset)))
                .ok_or(Fat32Error::CorruptVolume)?;
            let mut sector = [0u8; SECTOR_SIZE];
            device
                .read_sectors(lba, &mut sector)
                .map_err(Fat32Error::Block)?;
            let first_cluster = u64::from(sector_offset) * entries_per_sector as u64;

            for entry_index in 0..entries_per_sector {
                let cluster = first_cluster + entry_index as u64;
                if cluster < 2 {
                    continue;
                }
                if cluster > last_cluster {
                    break;
                }
                if read_u32(&sector, entry_index * size_of_u32())? & 0x0FFF_FFFF == 0 {
                    free_clusters = free_clusters
                        .checked_add(1)
                        .ok_or(Fat32Error::CorruptVolume)?;
                }
            }
        }

        free_clusters
            .checked_mul(u64::from(self.sectors_per_cluster))
            .and_then(|sectors| sectors.checked_mul(SECTOR_SIZE as u64))
            .ok_or(Fat32Error::CorruptVolume)
    }

    fn is_valid_cluster(&self, cluster: u32) -> bool {
        cluster >= 2 && cluster <= self.cluster_count.saturating_add(1)
    }

    fn cluster_lba(&self, cluster: u32) -> Result<u64, Fat32Error> {
        if !self.is_valid_cluster(cluster) {
            return Err(Fat32Error::CorruptVolume);
        }
        let cluster_offset = u64::from(cluster - 2)
            .checked_mul(u64::from(self.sectors_per_cluster))
            .ok_or(Fat32Error::CorruptVolume)?;
        self.data_start_lba
            .checked_add(cluster_offset)
            .ok_or(Fat32Error::CorruptVolume)
    }

    fn read_fat_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        cluster: u32,
    ) -> Result<u32, Fat32Error> {
        if !self.is_valid_cluster(cluster) {
            return Err(Fat32Error::CorruptVolume);
        }

        let byte_offset = u64::from(cluster)
            .checked_mul(4)
            .ok_or(Fat32Error::CorruptVolume)?;
        let fat_sector_offset = byte_offset / SECTOR_SIZE as u64;
        if fat_sector_offset >= u64::from(self.fat_size_sectors) {
            return Err(Fat32Error::CorruptVolume);
        }

        let fat_index = if self.mirrored_fats {
            0
        } else {
            u64::from(self.active_fat)
        };
        let fat_offset = fat_index
            .checked_mul(u64::from(self.fat_size_sectors))
            .ok_or(Fat32Error::CorruptVolume)?;
        let lba = self
            .fat_start_lba
            .checked_add(fat_offset)
            .and_then(|base| base.checked_add(fat_sector_offset))
            .ok_or(Fat32Error::CorruptVolume)?;
        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(lba, &mut sector)
            .map_err(Fat32Error::Block)?;

        let offset = (byte_offset % SECTOR_SIZE as u64) as usize;
        Ok(read_u32(&sector, offset)? & 0x0FFF_FFFF)
    }

    fn write_fat_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        cluster: u32,
        value: u32,
    ) -> Result<(), Fat32Error> {
        if !self.is_valid_cluster(cluster) || value > 0x0FFF_FFFF {
            return Err(Fat32Error::CorruptVolume);
        }

        let byte_offset = u64::from(cluster)
            .checked_mul(4)
            .ok_or(Fat32Error::CorruptVolume)?;
        let fat_sector_offset = byte_offset / SECTOR_SIZE as u64;
        if fat_sector_offset >= u64::from(self.fat_size_sectors) {
            return Err(Fat32Error::CorruptVolume);
        }
        let entry_offset = (byte_offset % SECTOR_SIZE as u64) as usize;

        let first_fat = if self.mirrored_fats {
            0
        } else {
            u32::from(self.active_fat)
        };
        let fat_copies = if self.mirrored_fats {
            u32::from(self.fat_count)
        } else {
            1
        };

        for copy in 0..fat_copies {
            let fat_index = first_fat + copy;
            let fat_offset = u64::from(fat_index)
                .checked_mul(u64::from(self.fat_size_sectors))
                .ok_or(Fat32Error::CorruptVolume)?;
            let lba = self
                .fat_start_lba
                .checked_add(fat_offset)
                .and_then(|base| base.checked_add(fat_sector_offset))
                .ok_or(Fat32Error::CorruptVolume)?;
            let mut sector = [0u8; SECTOR_SIZE];
            device
                .read_sectors(lba, &mut sector)
                .map_err(Fat32Error::Block)?;
            let previous = read_u32(&sector, entry_offset)?;
            let updated = (previous & 0xF000_0000) | value;
            sector[entry_offset..entry_offset + 4].copy_from_slice(&updated.to_le_bytes());
            device
                .write_sectors(lba, &sector)
                .map_err(Fat32Error::Block)?;
        }

        Ok(())
    }

    fn allocate_cluster<B: BlockDevice>(&self, device: &mut B) -> Result<u32, Fat32Error> {
        let zero_sector = [0u8; SECTOR_SIZE];
        let last_cluster = self.cluster_count.saturating_add(1);

        for candidate in 2..=last_cluster {
            if self.read_fat_entry(device, candidate)? != 0 {
                continue;
            }

            // Clear the cluster before marking it allocated so stale contents
            // cannot be exposed through a newly-created file.
            let first_sector = self.cluster_lba(candidate)?;
            for sector_index in 0..u64::from(self.sectors_per_cluster) {
                let lba = first_sector
                    .checked_add(sector_index)
                    .ok_or(Fat32Error::CorruptVolume)?;
                device
                    .write_sectors(lba, &zero_sector)
                    .map_err(Fat32Error::Block)?;
            }

            self.invalidate_fs_info(device)?;
            self.write_fat_entry(device, candidate, FAT32_EOC_MIN)?;
            return Ok(candidate);
        }

        Err(Fat32Error::NoSpace)
    }

    fn flush_if_supported<B: BlockDevice>(&self, device: &mut B) -> Result<(), Fat32Error> {
        let info = device.info().map_err(Fat32Error::Block)?;
        if info.flush_supported {
            device.flush().map_err(Fat32Error::Block)?;
        }
        Ok(())
    }

    fn invalidate_fs_info<B: BlockDevice>(&self, device: &mut B) -> Result<(), Fat32Error> {
        for lba in [self.fs_info_lba, self.backup_fs_info_lba]
            .into_iter()
            .flatten()
        {
            let mut sector = [0u8; SECTOR_SIZE];
            device
                .read_sectors(lba, &mut sector)
                .map_err(Fat32Error::Block)?;

            // Unknown hints force subsequent drivers to rescan the FAT. Do not
            // modify a sector that does not contain a valid FSInfo structure.
            if read_u32(&sector, 0)? != 0x4161_5252
                || read_u32(&sector, 484)? != 0x6141_7272
                || read_u32(&sector, 508)? != 0xAA55_0000
            {
                continue;
            }

            sector[488..492].copy_from_slice(&u32::MAX.to_le_bytes());
            sector[492..496].copy_from_slice(&u32::MAX.to_le_bytes());
            device
                .write_sectors(lba, &sector)
                .map_err(Fat32Error::Block)?;
        }

        Ok(())
    }

    fn write_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        sector_lba: u64,
        offset: usize,
        entry: &[u8; 32],
    ) -> Result<(), Fat32Error> {
        let end = offset
            .checked_add(entry.len())
            .ok_or(Fat32Error::CorruptVolume)?;
        if end > SECTOR_SIZE || offset % 32 != 0 {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(sector_lba, &mut sector)
            .map_err(Fat32Error::Block)?;
        sector[offset..end].copy_from_slice(entry);
        device
            .write_sectors(sector_lba, &sector)
            .map_err(Fat32Error::Block)
    }

    fn find_free_directory_slots<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        required: usize,
    ) -> Result<Vec<DirectorySlot>, Fat32Error> {
        if required == 0 || required > fat32_lfn::MAX_LFN_ENTRIES + 1 {
            return Err(Fat32Error::InvalidPath);
        }

        let mut slots = Vec::with_capacity(required);
        let mut cluster = directory_cluster;
        let mut traversed_clusters = 0u32;
        let mut directory_ended = false;

        loop {
            let first_sector = self.cluster_lba(cluster)?;
            for sector_index in 0..u64::from(self.sectors_per_cluster) {
                let lba = first_sector
                    .checked_add(sector_index)
                    .ok_or(Fat32Error::CorruptVolume)?;
                let mut sector = [0u8; SECTOR_SIZE];
                device
                    .read_sectors(lba, &mut sector)
                    .map_err(Fat32Error::Block)?;

                for (index, entry) in sector.chunks_exact(32).enumerate() {
                    if directory_ended || entry[0] == 0 {
                        directory_ended = true;
                        slots.push(DirectorySlot {
                            sector_lba: lba,
                            offset: index * 32,
                        });
                        if slots.len() == required {
                            return Ok(slots);
                        }
                    }
                }
            }

            match self.next_cluster(device, cluster)? {
                Some(next) => cluster = next,
                None => {
                    let new_cluster = self.allocate_cluster(device)?;
                    if let Err(error) = self.write_fat_entry(device, cluster, new_cluster) {
                        let _ = self.write_fat_entry(device, new_cluster, 0);
                        return Err(error);
                    }
                    cluster = new_cluster;
                    let first_sector = self.cluster_lba(cluster)?;
                    for sector_index in 0..u64::from(self.sectors_per_cluster) {
                        let lba = first_sector
                            .checked_add(sector_index)
                            .ok_or(Fat32Error::CorruptVolume)?;
                        for index in 0..(SECTOR_SIZE / 32) {
                            slots.push(DirectorySlot {
                                sector_lba: lba,
                                offset: index * 32,
                            });
                            if slots.len() == required {
                                return Ok(slots);
                            }
                        }
                    }
                }
            }

            traversed_clusters = traversed_clusters.saturating_add(1);
            if traversed_clusters >= self.cluster_count {
                return Err(Fat32Error::CorruptVolume);
            }
        }
    }

    fn short_name_exists<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        short_name: &[u8; 11],
    ) -> Result<bool, Fat32Error> {
        let mut found = false;
        let candidate_name = fat32_lfn::format_short_name(short_name, 0);
        self.visit_directory_entries(device, directory_cluster, |entry| {
            if entry.short_name == *short_name || entry.name.eq_ignore_ascii_case(&candidate_name) {
                found = true;
                false
            } else {
                true
            }
        })?;
        Ok(found)
    }

    fn choose_short_name<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        name: &str,
    ) -> Result<[u8; 11], Fat32Error> {
        if let Ok(candidate) = parse_short_name(name.as_bytes()) {
            if !self.short_name_exists(device, directory_cluster, &candidate)? {
                return Ok(candidate);
            }
        }

        for serial in 1..=999_999 {
            let candidate = fat32_lfn::alias_candidate(name, serial);
            if !self.short_name_exists(device, directory_cluster, &candidate)? {
                return Ok(candidate);
            }
        }

        Err(Fat32Error::NoSpace)
    }

    fn short_or_long_name_exists_except<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        short_name: &[u8; 11],
        excluded_slot: (u64, usize),
    ) -> Result<bool, Fat32Error> {
        let candidate_name = fat32_lfn::format_short_name(short_name, 0);
        let mut found = false;
        self.visit_directory_entries(device, directory_cluster, |entry| {
            if (entry.directory_sector, entry.directory_offset) == excluded_slot {
                return true;
            }
            if entry.short_name == *short_name || entry.name.eq_ignore_ascii_case(&candidate_name) {
                found = true;
                false
            } else {
                true
            }
        })?;
        Ok(found)
    }

    fn choose_short_name_except<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        name: &str,
        excluded_slot: (u64, usize),
        excluded_short_name: &[u8; 11],
    ) -> Result<[u8; 11], Fat32Error> {
        if let Ok(candidate) = parse_short_name(name.as_bytes()) {
            if candidate == *excluded_short_name
                || !self.short_or_long_name_exists_except(
                    device,
                    directory_cluster,
                    &candidate,
                    excluded_slot,
                )?
            {
                return Ok(candidate);
            }
        }

        for serial in 1..=999_999 {
            let candidate = fat32_lfn::alias_candidate(name, serial);
            if candidate == *excluded_short_name
                || !self.short_or_long_name_exists_except(
                    device,
                    directory_cluster,
                    &candidate,
                    excluded_slot,
                )?
            {
                return Ok(candidate);
            }
        }

        Err(Fat32Error::NoSpace)
    }

    fn create_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        name: &str,
        attributes: u8,
        first_cluster: u32,
    ) -> Result<(u64, usize, [u8; 11]), Fat32Error> {
        if !fat32_lfn::is_valid_name(name) {
            return Err(Fat32Error::InvalidPath);
        }

        let short_name = self.choose_short_name(device, directory_cluster, name)?;
        let needs_long_name = fat32_lfn::format_short_name(&short_name, 0) != name;
        let long_entries = if needs_long_name {
            fat32_lfn::encode(name, &short_name).ok_or(Fat32Error::InvalidPath)?
        } else {
            Vec::new()
        };

        let slots =
            self.find_free_directory_slots(device, directory_cluster, long_entries.len() + 1)?;
        for (entry, slot) in long_entries.iter().zip(slots.iter()) {
            let mut raw = [0u8; 32];
            raw.copy_from_slice(entry);
            self.write_directory_entry(device, slot.sector_lba, slot.offset, &raw)?;
        }

        let short_slot = slots.last().copied().ok_or(Fat32Error::CorruptVolume)?;
        let mut raw_entry = [0u8; 32];
        raw_entry[..11].copy_from_slice(&short_name);
        raw_entry[11] = attributes;
        raw_entry[12] = 0;
        raw_entry[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        raw_entry[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
        self.write_directory_entry(device, short_slot.sector_lba, short_slot.offset, &raw_entry)?;
        self.flush_if_supported(device)?;
        Ok((short_slot.sector_lba, short_slot.offset, short_name))
    }

    fn delete_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        entry: &DirectoryEntry,
    ) -> Result<(), Fat32Error> {
        for slot in entry.lfn_slots.iter().take(entry.lfn_count as usize) {
            self.mark_directory_entry_deleted(device, slot.sector_lba, slot.offset)?;
        }
        self.mark_directory_entry_deleted(device, entry.directory_sector, entry.directory_offset)?;
        self.flush_if_supported(device)
    }

    fn update_file_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &File,
    ) -> Result<(), Fat32Error> {
        let end = file
            .directory_offset
            .checked_add(32)
            .ok_or(Fat32Error::CorruptVolume)?;
        if end > SECTOR_SIZE || file.directory_offset % 32 != 0 {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(file.directory_sector, &mut sector)
            .map_err(Fat32Error::Block)?;
        let entry = &mut sector[file.directory_offset..end];
        if entry[0] == 0
            || entry[0] == 0xE5
            || entry[11] == LONG_NAME_ATTRIBUTE
            || entry[..11] != file.short_name
        {
            return Err(Fat32Error::NotFound);
        }
        let cluster = file.first_cluster;
        entry[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
        entry[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
        entry[28..32].copy_from_slice(&file.size.to_le_bytes());
        device
            .write_sectors(file.directory_sector, &sector)
            .map_err(Fat32Error::Block)
    }

    fn refresh_file_metadata<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
    ) -> Result<(), Fat32Error> {
        let end = file
            .directory_offset
            .checked_add(32)
            .ok_or(Fat32Error::CorruptVolume)?;
        if end > SECTOR_SIZE || file.directory_offset % 32 != 0 {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(file.directory_sector, &mut sector)
            .map_err(Fat32Error::Block)?;
        let entry = &sector[file.directory_offset..end];
        if entry[0] == 0
            || entry[0] == 0xE5
            || entry[11] == LONG_NAME_ATTRIBUTE
            || entry[..11] != file.short_name
        {
            return Err(Fat32Error::NotFound);
        }
        if entry[11] & DIRECTORY_ATTRIBUTE != 0 {
            return Err(Fat32Error::IsDirectory);
        }

        let high_cluster = u32::from(read_u16(entry, 20)?);
        let low_cluster = u32::from(read_u16(entry, 26)?);
        let first_cluster = ((high_cluster << 16) | low_cluster) & 0x0FFF_FFFF;
        let size = read_u32(entry, 28)?;
        let maximum_file_size = u64::from(self.cluster_count)
            .checked_mul(u64::from(self.sectors_per_cluster))
            .and_then(|sectors| sectors.checked_mul(SECTOR_SIZE as u64))
            .ok_or(Fat32Error::CorruptVolume)?;

        if u64::from(size) > maximum_file_size
            || (size > 0 && !self.is_valid_cluster(first_cluster))
            || (first_cluster != 0 && !self.is_valid_cluster(first_cluster))
        {
            return Err(Fat32Error::CorruptVolume);
        }

        if file.first_cluster != first_cluster {
            file.cached_cluster = first_cluster;
            file.cached_cluster_index = 0;
        }
        file.first_cluster = first_cluster;
        file.size = size;
        Ok(())
    }

    fn mark_directory_entry_deleted<B: BlockDevice>(
        &self,
        device: &mut B,
        sector_lba: u64,
        offset: usize,
    ) -> Result<(), Fat32Error> {
        if offset.checked_add(32).is_none_or(|end| end > SECTOR_SIZE) || offset % 32 != 0 {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(sector_lba, &mut sector)
            .map_err(Fat32Error::Block)?;
        sector[offset] = 0xE5;
        device
            .write_sectors(sector_lba, &sector)
            .map_err(Fat32Error::Block)
    }

    fn cluster_chain_info<B: BlockDevice>(
        &self,
        device: &mut B,
        first_cluster: u32,
    ) -> Result<(u32, u32), Fat32Error> {
        if first_cluster == 0 {
            return Ok((0, 0));
        }
        if !self.is_valid_cluster(first_cluster) || first_cluster == self.root_cluster {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut cluster = first_cluster;
        for count in 1..=self.cluster_count {
            match self.next_cluster(device, cluster)? {
                Some(next) => cluster = next,
                None => return Ok((count, cluster)),
            }
        }

        Err(Fat32Error::CorruptVolume)
    }

    fn zero_file_range<B: BlockDevice>(
        &self,
        device: &mut B,
        first_cluster: u32,
        start: u64,
        end: u64,
    ) -> Result<(), Fat32Error> {
        if start >= end {
            return Ok(());
        }
        if !self.is_valid_cluster(first_cluster) || first_cluster == self.root_cluster {
            return Err(Fat32Error::CorruptVolume);
        }

        let cluster_size = u64::from(self.sectors_per_cluster)
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(Fat32Error::CorruptVolume)?;
        let mut cluster = first_cluster;
        let mut cluster_index = 0u32;
        let mut position = start;
        let zero_sector = [0u8; SECTOR_SIZE];

        while position < end {
            let target_cluster_index =
                u32::try_from(position / cluster_size).map_err(|_| Fat32Error::FileTooLarge)?;
            while cluster_index < target_cluster_index {
                cluster = self
                    .next_cluster(device, cluster)?
                    .ok_or(Fat32Error::CorruptVolume)?;
                cluster_index += 1;
            }

            let cluster_offset = position % cluster_size;
            let sector_in_cluster = cluster_offset / SECTOR_SIZE as u64;
            let offset_in_sector = (cluster_offset % SECTOR_SIZE as u64) as usize;
            let bytes_to_zero = (SECTOR_SIZE - offset_in_sector)
                .min(usize::try_from(end - position).unwrap_or(usize::MAX));
            let lba = self
                .cluster_lba(cluster)?
                .checked_add(sector_in_cluster)
                .ok_or(Fat32Error::CorruptVolume)?;

            let mut sector = zero_sector;
            if offset_in_sector != 0 || bytes_to_zero != SECTOR_SIZE {
                device
                    .read_sectors(lba, &mut sector)
                    .map_err(Fat32Error::Block)?;
            }
            sector[offset_in_sector..offset_in_sector + bytes_to_zero].fill(0);
            device
                .write_sectors(lba, &sector)
                .map_err(Fat32Error::Block)?;

            position = position
                .checked_add(bytes_to_zero as u64)
                .ok_or(Fat32Error::CorruptVolume)?;
        }

        Ok(())
    }

    fn rollback_appended_clusters<B: BlockDevice>(
        &self,
        device: &mut B,
        original_last_cluster: u32,
        first_new_cluster: u32,
    ) {
        if first_new_cluster == 0 {
            return;
        }
        if original_last_cluster != 0 {
            let _ = self.write_fat_entry(device, original_last_cluster, FAT32_EOC_MIN);
        }
        let _ = self.release_cluster_chain(device, first_new_cluster);
    }

    fn validate_cluster_chain<B: BlockDevice>(
        &self,
        device: &mut B,
        first_cluster: u32,
    ) -> Result<(), Fat32Error> {
        if !self.is_valid_cluster(first_cluster) || first_cluster == self.root_cluster {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut cluster = first_cluster;
        for _ in 0..self.cluster_count {
            if cluster == self.root_cluster {
                return Err(Fat32Error::CorruptVolume);
            }
            match self.next_cluster(device, cluster)? {
                Some(next) => cluster = next,
                None => return Ok(()),
            }
        }

        Err(Fat32Error::CorruptVolume)
    }

    fn release_cluster_chain<B: BlockDevice>(
        &self,
        device: &mut B,
        first_cluster: u32,
    ) -> Result<(), Fat32Error> {
        if first_cluster == 0 {
            return Ok(());
        }

        // Validate the complete chain before changing any FAT entries. This
        // prevents a malformed/cyclic chain from being partially freed.
        self.validate_cluster_chain(device, first_cluster)?;
        self.invalidate_fs_info(device)?;

        let mut cluster = first_cluster;
        for _ in 0..self.cluster_count {
            let next = self.next_cluster(device, cluster)?;
            self.write_fat_entry(device, cluster, 0)?;

            match next {
                Some(next) => cluster = next,
                None => return Ok(()),
            }
        }

        Err(Fat32Error::CorruptVolume)
    }

    fn directory_is_empty<B: BlockDevice>(
        &self,
        device: &mut B,
        first_cluster: u32,
    ) -> Result<bool, Fat32Error> {
        if !self.is_valid_cluster(first_cluster) || first_cluster == self.root_cluster {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut cluster = first_cluster;
        let mut traversed_clusters = 0u32;

        loop {
            let first_sector = self.cluster_lba(cluster)?;
            for sector_index in 0..u64::from(self.sectors_per_cluster) {
                let lba = first_sector
                    .checked_add(sector_index)
                    .ok_or(Fat32Error::CorruptVolume)?;
                let mut sector = [0u8; SECTOR_SIZE];
                device
                    .read_sectors(lba, &mut sector)
                    .map_err(Fat32Error::Block)?;

                for entry in sector.chunks_exact(32) {
                    if entry[0] == 0 {
                        return Ok(true);
                    }
                    if entry[0] == 0xE5
                        || entry[11] == LONG_NAME_ATTRIBUTE
                        || entry[11] & VOLUME_LABEL_ATTRIBUTE != 0
                    {
                        continue;
                    }
                    if &entry[..11] == b".          " || &entry[..11] == b"..         " {
                        continue;
                    }

                    return Ok(false);
                }
            }

            let Some(next) = self.next_cluster(device, cluster)? else {
                return Ok(true);
            };
            cluster = next;
            traversed_clusters = traversed_clusters.saturating_add(1);
            if traversed_clusters >= self.cluster_count {
                return Err(Fat32Error::CorruptVolume);
            }
        }
    }

    fn next_cluster<B: BlockDevice>(
        &self,
        device: &mut B,
        cluster: u32,
    ) -> Result<Option<u32>, Fat32Error> {
        let next = self.read_fat_entry(device, cluster)?;
        if next >= FAT32_EOC_MIN {
            return Ok(None);
        }
        if next == 0
            || next == 1
            || next == FAT32_BAD_CLUSTER
            || (next >= FAT32_RESERVED_MIN && next < FAT32_EOC_MIN)
            || !self.is_valid_cluster(next)
        {
            return Err(Fat32Error::CorruptVolume);
        }

        Ok(Some(next))
    }

    fn resolve_parent_and_name<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(u32, String), Fat32Error> {
        let mut components = path
            .split(|byte| *byte == b'/')
            .filter(|component| !component.is_empty())
            .peekable();

        let mut directory_cluster = self.root_cluster;
        let mut component = components.next().ok_or(Fat32Error::InvalidPath)?;

        while components.peek().is_some() {
            let name = core::str::from_utf8(component).map_err(|_| Fat32Error::InvalidPath)?;
            let entry = self
                .find_directory_entry(device, directory_cluster, name)?
                .ok_or(Fat32Error::NotFound)?;
            if entry.attributes & DIRECTORY_ATTRIBUTE == 0 {
                return Err(Fat32Error::NotDirectory);
            }
            if !self.is_valid_cluster(entry.first_cluster)
                || entry.first_cluster == self.root_cluster
            {
                return Err(Fat32Error::CorruptVolume);
            }
            directory_cluster = entry.first_cluster;
            component = components.next().ok_or(Fat32Error::InvalidPath)?;
        }

        let name = core::str::from_utf8(component).map_err(|_| Fat32Error::InvalidPath)?;
        if !fat32_lfn::is_valid_name(name) {
            return Err(Fat32Error::InvalidPath);
        }
        Ok((directory_cluster, String::from(name)))
    }

    fn visit_directory_entries<B, F>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        mut visitor: F,
    ) -> Result<(), Fat32Error>
    where
        B: BlockDevice,
        F: FnMut(DirectoryEntry) -> bool,
    {
        let mut cursor = DirectoryCursor::new(directory_cluster);
        while let Some(entry) = cursor.next_entry(self, device)? {
            if !visitor(entry) {
                break;
            }
        }
        Ok(())
    }

    fn find_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        wanted_name: &str,
    ) -> Result<Option<DirectoryEntry>, Fat32Error> {
        let wanted_short_name = parse_short_name(wanted_name.as_bytes()).ok();
        let mut found = None;
        self.visit_directory_entries(device, directory_cluster, |entry| {
            let matches_long_name = entry.name.eq_ignore_ascii_case(wanted_name);
            let matches_short_name =
                wanted_short_name.is_some_and(|short_name| short_name == entry.short_name);
            if matches_long_name || matches_short_name {
                found = Some(entry);
                false
            } else {
                true
            }
        })?;
        Ok(found)
    }

    pub fn open<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<File, Fat32Error> {
        let mut components = path
            .split(|byte| *byte == b'/')
            .filter(|component| !component.is_empty())
            .peekable();
        let mut directory_cluster = self.root_cluster;

        loop {
            let component = components.next().ok_or(Fat32Error::IsDirectory)?;
            let name = core::str::from_utf8(component).map_err(|_| Fat32Error::InvalidPath)?;
            let entry = self
                .find_directory_entry(device, directory_cluster, name)?
                .ok_or(Fat32Error::NotFound)?;

            if components.peek().is_some() {
                if entry.attributes & DIRECTORY_ATTRIBUTE == 0 {
                    return Err(Fat32Error::NotDirectory);
                }
                if !self.is_valid_cluster(entry.first_cluster)
                    || entry.first_cluster == self.root_cluster
                {
                    return Err(Fat32Error::CorruptVolume);
                }
                directory_cluster = entry.first_cluster;
                continue;
            }

            if entry.attributes & DIRECTORY_ATTRIBUTE != 0 {
                return Err(Fat32Error::IsDirectory);
            }
            let maximum_file_size = u64::from(self.cluster_count)
                .checked_mul(u64::from(self.sectors_per_cluster))
                .and_then(|sectors| sectors.checked_mul(SECTOR_SIZE as u64))
                .ok_or(Fat32Error::CorruptVolume)?;
            if u64::from(entry.size) > maximum_file_size
                || (entry.size > 0 && !self.is_valid_cluster(entry.first_cluster))
            {
                return Err(Fat32Error::CorruptVolume);
            }

            return Ok(File {
                first_cluster: entry.first_cluster,
                cached_cluster: entry.first_cluster,
                cached_cluster_index: 0,
                size: entry.size,
                offset: 0,
                directory_sector: entry.directory_sector,
                directory_offset: entry.directory_offset,
                short_name: entry.short_name,
            });
        }
    }

    pub fn create<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<File, Fat32Error> {
        let (directory_cluster, name) = self.resolve_parent_and_name(device, path)?;
        if self
            .find_directory_entry(device, directory_cluster, &name)?
            .is_some()
        {
            return Err(Fat32Error::AlreadyExists);
        }

        let (directory_sector, directory_offset, short_name) =
            self.create_directory_entry(device, directory_cluster, &name, 0x20, 0)?;

        Ok(File {
            first_cluster: 0,
            cached_cluster: 0,
            cached_cluster_index: 0,
            size: 0,
            offset: 0,
            directory_sector,
            directory_offset,
            short_name,
        })
    }

    fn resolve_directory_cluster<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<u32, Fat32Error> {
        let mut directory_cluster = self.root_cluster;

        for component in path
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
        {
            let name = core::str::from_utf8(component).map_err(|_| Fat32Error::InvalidPath)?;
            let entry = self
                .find_directory_entry(device, directory_cluster, name)?
                .ok_or(Fat32Error::NotFound)?;
            if entry.attributes & DIRECTORY_ATTRIBUTE == 0 {
                return Err(Fat32Error::NotDirectory);
            }
            if !self.is_valid_cluster(entry.first_cluster)
                || entry.first_cluster == self.root_cluster
            {
                return Err(Fat32Error::CorruptVolume);
            }
            directory_cluster = entry.first_cluster;
        }

        Ok(directory_cluster)
    }

    /// Opens an incremental cursor for a root-relative or absolute directory path.
    pub fn open_directory_cursor<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<DirectoryCursor, Fat32Error> {
        let cluster = self.resolve_directory_cluster(device, path)?;
        let first = self.read_fat_entry(device, cluster)?;
        if first <= 1
            || first == FAT32_BAD_CLUSTER
            || (first >= FAT32_RESERVED_MIN && first < FAT32_EOC_MIN)
            || (first < FAT32_EOC_MIN && !self.is_valid_cluster(first))
        {
            return Err(Fat32Error::CorruptVolume);
        }
        Ok(DirectoryCursor::new(cluster))
    }

    /// Advances one directory cursor and returns an owned visible entry.
    pub fn next_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        cursor: &mut DirectoryCursor,
    ) -> Result<Option<DirectoryEntryInfo>, Fat32Error> {
        cursor.next_entry(self, device).map(|entry| {
            entry.map(|entry| DirectoryEntryInfo {
                name: entry.name,
                short_name: entry.short_name,
                attributes: entry.attributes,
                size: entry.size,
            })
        })
    }

    pub fn create_directory<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), Fat32Error> {
        let (parent_cluster, name) = self.resolve_parent_and_name(device, path)?;
        if self
            .find_directory_entry(device, parent_cluster, &name)?
            .is_some()
        {
            return Err(Fat32Error::AlreadyExists);
        }

        let child_cluster = self.allocate_cluster(device)?;
        let child_lba = self.cluster_lba(child_cluster)?;
        let mut sector = [0u8; SECTOR_SIZE];

        let mut dot_entry = [0u8; 32];
        dot_entry[..11].copy_from_slice(b".          ");
        dot_entry[11] = DIRECTORY_ATTRIBUTE;
        dot_entry[20..22].copy_from_slice(&((child_cluster >> 16) as u16).to_le_bytes());
        dot_entry[26..28].copy_from_slice(&(child_cluster as u16).to_le_bytes());

        let mut dotdot_entry = [0u8; 32];
        dotdot_entry[..11].copy_from_slice(b"..         ");
        dotdot_entry[11] = DIRECTORY_ATTRIBUTE;
        let parent_cluster_number = if parent_cluster == self.root_cluster {
            0
        } else {
            parent_cluster
        };
        dotdot_entry[20..22].copy_from_slice(&((parent_cluster_number >> 16) as u16).to_le_bytes());
        dotdot_entry[26..28].copy_from_slice(&(parent_cluster_number as u16).to_le_bytes());

        sector[..32].copy_from_slice(&dot_entry);
        sector[32..64].copy_from_slice(&dotdot_entry);
        if let Err(error) = device.write_sectors(child_lba, &sector) {
            let _ = self.release_cluster_chain(device, child_cluster);
            return Err(Fat32Error::Block(error));
        }

        if let Err(error) = self.create_directory_entry(
            device,
            parent_cluster,
            &name,
            DIRECTORY_ATTRIBUTE,
            child_cluster,
        ) {
            let _ = self.release_cluster_chain(device, child_cluster);
            return Err(error);
        }

        self.flush_if_supported(device)
    }

    /// Reads and validates the FAT32 ".." entry of a non-root directory.
    /// The on-disk value zero represents the root directory cluster.
    fn directory_parent_cluster<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
    ) -> Result<u32, Fat32Error> {
        if directory_cluster == self.root_cluster || !self.is_valid_cluster(directory_cluster) {
            return Err(Fat32Error::CorruptVolume);
        }

        let first_sector = self.cluster_lba(directory_cluster)?;
        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(first_sector, &mut sector)
            .map_err(Fat32Error::Block)?;

        let dot = &sector[..32];
        let dotdot = &sector[32..64];
        if dot[..11] != *b".          "
            || dot[11] & DIRECTORY_ATTRIBUTE == 0
            || dotdot[..11] != *b"..         "
            || dotdot[11] & DIRECTORY_ATTRIBUTE == 0
        {
            return Err(Fat32Error::CorruptVolume);
        }

        let dot_cluster =
            ((u32::from(read_u16(dot, 20)?) << 16) | u32::from(read_u16(dot, 26)?)) & 0x0FFF_FFFF;
        if dot_cluster != directory_cluster {
            return Err(Fat32Error::CorruptVolume);
        }

        let parent_cluster = ((u32::from(read_u16(dotdot, 20)?) << 16)
            | u32::from(read_u16(dotdot, 26)?))
            & 0x0FFF_FFFF;
        if parent_cluster == 0 {
            return Ok(self.root_cluster);
        }
        if !self.is_valid_cluster(parent_cluster) || parent_cluster == directory_cluster {
            return Err(Fat32Error::CorruptVolume);
        }

        Ok(parent_cluster)
    }

    /// Updates a directory's ".." entry after verifying its current parent.
    fn update_directory_parent<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        expected_parent: u32,
        new_parent: u32,
    ) -> Result<(), Fat32Error> {
        if new_parent != self.root_cluster && !self.is_valid_cluster(new_parent) {
            return Err(Fat32Error::CorruptVolume);
        }
        if self.directory_parent_cluster(device, directory_cluster)? != expected_parent {
            return Err(Fat32Error::CorruptVolume);
        }

        let first_sector = self.cluster_lba(directory_cluster)?;
        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(first_sector, &mut sector)
            .map_err(Fat32Error::Block)?;

        let stored_parent = if new_parent == self.root_cluster {
            0
        } else {
            new_parent
        };
        sector[52..54].copy_from_slice(&((stored_parent >> 16) as u16).to_le_bytes());
        sector[58..60].copy_from_slice(&(stored_parent as u16).to_le_bytes());
        device
            .write_sectors(first_sector, &sector)
            .map_err(Fat32Error::Block)?;
        self.flush_if_supported(device)
    }

    /// Rejects moving a directory into itself or any of its descendants.
    fn ensure_directory_move_is_acyclic<B: BlockDevice>(
        &self,
        device: &mut B,
        moving_cluster: u32,
        destination_parent: u32,
    ) -> Result<(), Fat32Error> {
        let mut current = destination_parent;
        let mut traversed = 0u32;

        loop {
            if current == moving_cluster {
                return Err(Fat32Error::InvalidPath);
            }
            if current == self.root_cluster {
                return Ok(());
            }

            current = self.directory_parent_cluster(device, current)?;
            traversed = traversed.saturating_add(1);
            if traversed > self.cluster_count {
                return Err(Fat32Error::CorruptVolume);
            }
        }
    }

    /// Checks whether the short-name slot is already marked deleted.
    ///
    /// This read-back resolves block devices that report a write error after
    /// the sector has actually reached the device.
    fn directory_slot_is_deleted<B: BlockDevice>(
        &self,
        device: &mut B,
        slot: DirectorySlot,
    ) -> Result<bool, Fat32Error> {
        if slot
            .offset
            .checked_add(32)
            .is_none_or(|end| end > SECTOR_SIZE)
            || slot.offset % 32 != 0
        {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(slot.sector_lba, &mut sector)
            .map_err(Fat32Error::Block)?;
        Ok(sector[slot.offset] == 0xE5)
    }

    /// Removes a moved entry from its old parent without exposing a duplicate.
    ///
    /// The SFN is the namespace commit point and is deleted before any LFN
    /// records. Once the SFN is gone, leftover LFN records are unreachable
    /// metadata, not a second directory entry. Cleanup of those records is
    /// best-effort so a partial LFN cleanup cannot turn a completed move into
    /// an apparent failure.
    fn delete_moved_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        entry: &DirectoryEntry,
    ) -> Result<(), Fat32Error> {
        let short_slot = DirectorySlot {
            sector_lba: entry.directory_sector,
            offset: entry.directory_offset,
        };

        if let Err(error) =
            self.mark_directory_entry_deleted(device, short_slot.sector_lba, short_slot.offset)
        {
            if !self.directory_slot_is_deleted(device, short_slot)? {
                return Err(error);
            }
        }

        if let Err(error) = self.flush_if_supported(device) {
            // Do not roll the move back if the SFN is already gone: doing so
            // could make the old parent visible again after the commit point.
            if !self.directory_slot_is_deleted(device, short_slot)? {
                return Err(error);
            }
        }

        for slot in entry.lfn_slots.iter().take(entry.lfn_count as usize) {
            let _ = self.mark_directory_entry_deleted(device, slot.sector_lba, slot.offset);
        }
        let _ = self.flush_if_supported(device);
        Ok(())
    }

    /// Removes a newly-published entry during move rollback, SFN first.
    ///
    /// The caller restores the moved directory's ".." entry only after this
    /// method confirms that the destination SFN is no longer visible.
    fn delete_directory_slots_short_first<B: BlockDevice>(
        &self,
        device: &mut B,
        slots: &[DirectorySlot],
    ) -> Result<(), Fat32Error> {
        let short_slot = slots.last().copied().ok_or(Fat32Error::CorruptVolume)?;
        if let Err(error) =
            self.mark_directory_entry_deleted(device, short_slot.sector_lba, short_slot.offset)
        {
            if !self.directory_slot_is_deleted(device, short_slot)? {
                return Err(error);
            }
        }

        for slot in &slots[..slots.len() - 1] {
            let _ = self.mark_directory_entry_deleted(device, slot.sector_lba, slot.offset);
        }
        if let Err(error) = self.flush_if_supported(device) {
            if !self.directory_slot_is_deleted(device, short_slot)? {
                return Err(error);
            }
        }
        Ok(())
    }

    /// Marks a partially-created or newly-published directory entry sequence as deleted.
    fn delete_directory_slots<B: BlockDevice>(
        &self,
        device: &mut B,
        slots: &[DirectorySlot],
    ) -> Result<(), Fat32Error> {
        for slot in slots {
            self.mark_directory_entry_deleted(device, slot.sector_lba, slot.offset)?;
        }
        self.flush_if_supported(device)
    }

    /// Renames or moves a file or directory without copying its cluster chain.
    ///
    /// The destination directory entry is made durable before the old entry is
    /// removed. For directory moves, the child's ".." record is updated before
    /// unlinking the old parent entry.
    pub fn rename<B: BlockDevice>(
        &self,
        device: &mut B,
        source: &[u8],
        destination: &[u8],
    ) -> Result<(), Fat32Error> {
        let (source_parent, source_name) = self.resolve_parent_and_name(device, source)?;
        let (destination_parent, destination_name) =
            self.resolve_parent_and_name(device, destination)?;

        let source_entry = self
            .find_directory_entry(device, source_parent, &source_name)?
            .ok_or(Fat32Error::NotFound)?;
        if source_parent == destination_parent && source_entry.name == destination_name {
            return Ok(());
        }

        if let Some(existing) =
            self.find_directory_entry(device, destination_parent, &destination_name)?
        {
            if existing.directory_sector != source_entry.directory_sector
                || existing.directory_offset != source_entry.directory_offset
            {
                return Err(Fat32Error::AlreadyExists);
            }
        }

        let is_directory = source_entry.attributes & DIRECTORY_ATTRIBUTE != 0;
        if is_directory {
            if !self.is_valid_cluster(source_entry.first_cluster)
                || source_entry.first_cluster == self.root_cluster
            {
                return Err(Fat32Error::CorruptVolume);
            }
            if source_parent != destination_parent
                && self.directory_parent_cluster(device, source_entry.first_cluster)?
                    != source_parent
            {
                return Err(Fat32Error::CorruptVolume);
            }
            self.ensure_directory_move_is_acyclic(
                device,
                source_entry.first_cluster,
                destination_parent,
            )?;
        }

        let new_short_name = if source_parent == destination_parent {
            self.choose_short_name_except(
                device,
                destination_parent,
                &destination_name,
                (source_entry.directory_sector, source_entry.directory_offset),
                &source_entry.short_name,
            )?
        } else {
            self.choose_short_name(device, destination_parent, &destination_name)?
        };
        let needs_long_name = fat32_lfn::format_short_name(&new_short_name, 0) != destination_name;
        let long_entries = if needs_long_name {
            fat32_lfn::encode(&destination_name, &new_short_name).ok_or(Fat32Error::InvalidPath)?
        } else {
            Vec::new()
        };

        let short_end = source_entry
            .directory_offset
            .checked_add(32)
            .ok_or(Fat32Error::CorruptVolume)?;
        if short_end > SECTOR_SIZE || source_entry.directory_offset % 32 != 0 {
            return Err(Fat32Error::CorruptVolume);
        }
        let mut source_sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(source_entry.directory_sector, &mut source_sector)
            .map_err(Fat32Error::Block)?;
        let source_raw = &source_sector[source_entry.directory_offset..short_end];
        if source_raw[0] == 0
            || source_raw[0] == 0xE5
            || source_raw[11] == LONG_NAME_ATTRIBUTE
            || source_raw[..11] != source_entry.short_name
        {
            return Err(Fat32Error::NotFound);
        }
        if source_raw[11] & VOLUME_LABEL_ATTRIBUTE != 0 {
            return Err(Fat32Error::InvalidPath);
        }

        let slots =
            self.find_free_directory_slots(device, destination_parent, long_entries.len() + 1)?;
        for (entry, slot) in long_entries.iter().zip(slots.iter()) {
            let mut raw = [0u8; 32];
            raw.copy_from_slice(entry);
            if let Err(error) =
                self.write_directory_entry(device, slot.sector_lba, slot.offset, &raw)
            {
                let _ = self.delete_directory_slots(device, &slots);
                return Err(error);
            }
        }

        let new_short_slot = slots.last().copied().ok_or(Fat32Error::CorruptVolume)?;
        let mut new_short_entry = [0u8; 32];
        new_short_entry.copy_from_slice(source_raw);
        new_short_entry[..11].copy_from_slice(&new_short_name);
        // NT case flags belong to the previous short name; LFN records carry
        // the exact spelling of the moved or renamed entry.
        new_short_entry[12] = 0;
        if let Err(error) = self.write_directory_entry(
            device,
            new_short_slot.sector_lba,
            new_short_slot.offset,
            &new_short_entry,
        ) {
            let _ = self.delete_directory_slots(device, &slots);
            return Err(error);
        }
        if let Err(error) = self.flush_if_supported(device) {
            let _ = self.delete_directory_slots(device, &slots);
            return Err(error);
        }

        if is_directory && source_parent != destination_parent {
            if let Err(error) = self.update_directory_parent(
                device,
                source_entry.first_cluster,
                source_parent,
                destination_parent,
            ) {
                let _ = self.delete_directory_slots(device, &slots);
                return Err(error);
            }
        }

        // The old SFN is removed first: that is the namespace commit point.
        // If it cannot be removed, unpublish the destination before restoring
        // ".." so the directory is never intentionally exposed in two parents.
        if let Err(error) = self.delete_moved_directory_entry(device, &source_entry) {
            if self
                .delete_directory_slots_short_first(device, &slots)
                .is_ok()
            {
                if is_directory && source_parent != destination_parent {
                    let _ = self.update_directory_parent(
                        device,
                        source_entry.first_cluster,
                        destination_parent,
                        source_parent,
                    );
                }
            }
            return Err(error);
        }

        // Do not reclaim or copy the entry's cluster chain: the new SFN points
        // to the same data. The old SFN is already gone; any LFN cleanup failure
        // leaves only unreachable LFN records and does not undo the move.
        Ok(())
    }

    /// Resolves a directory path to its stable first-cluster identity.
    pub fn directory_identity<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<u32, Fat32Error> {
        self.resolve_directory_cluster(device, path)
    }

    /// Checks directory ancestry using FAT32 directory-cluster identities.
    ///
    /// Both paths must be normalized absolute paths. Each candidate component
    /// is resolved through find_directory_entry, so long names, ASCII
    /// case-insensitive matches, and their 8.3 aliases identify the same object.
    pub fn directory_is_ancestor_or_equal<B: BlockDevice>(
        &self,
        device: &mut B,
        ancestor_path: &[u8],
        candidate_path: &[u8],
    ) -> Result<bool, Fat32Error> {
        let ancestor_cluster = self.resolve_directory_cluster(device, ancestor_path)?;
        if ancestor_cluster == self.root_cluster {
            return Ok(true);
        }

        let mut directory_cluster = self.root_cluster;
        let mut found_ancestor = false;
        for component in candidate_path
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
        {
            let name = core::str::from_utf8(component).map_err(|_| Fat32Error::InvalidPath)?;
            let entry = self
                .find_directory_entry(device, directory_cluster, name)?
                .ok_or(Fat32Error::NotFound)?;
            if entry.attributes & DIRECTORY_ATTRIBUTE == 0 {
                return Err(Fat32Error::NotDirectory);
            }
            if !self.is_valid_cluster(entry.first_cluster)
                || entry.first_cluster == self.root_cluster
            {
                return Err(Fat32Error::CorruptVolume);
            }
            directory_cluster = entry.first_cluster;
            found_ancestor |= directory_cluster == ancestor_cluster;
        }

        Ok(found_ancestor)
    }

    pub fn file_identity<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(u64, usize), Fat32Error> {
        let (parent_cluster, name) = self.resolve_parent_and_name(device, path)?;
        let entry = self
            .find_directory_entry(device, parent_cluster, &name)?
            .ok_or(Fat32Error::NotFound)?;
        if entry.attributes & DIRECTORY_ATTRIBUTE != 0 {
            return Err(Fat32Error::IsDirectory);
        }
        Ok((entry.directory_sector, entry.directory_offset))
    }

    pub fn remove_file<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), Fat32Error> {
        let (parent_cluster, name) = self.resolve_parent_and_name(device, path)?;
        let entry = self
            .find_directory_entry(device, parent_cluster, &name)?
            .ok_or(Fat32Error::NotFound)?;
        if entry.attributes & DIRECTORY_ATTRIBUTE != 0 {
            return Err(Fat32Error::IsDirectory);
        }
        if entry.first_cluster != 0 {
            self.validate_cluster_chain(device, entry.first_cluster)?;
        }

        self.delete_directory_entry(device, &entry)?;
        self.release_cluster_chain(device, entry.first_cluster)?;
        self.flush_if_supported(device)
    }

    pub fn remove_directory<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), Fat32Error> {
        let (parent_cluster, name) = self.resolve_parent_and_name(device, path)?;
        let entry = self
            .find_directory_entry(device, parent_cluster, &name)?
            .ok_or(Fat32Error::NotFound)?;
        if entry.attributes & DIRECTORY_ATTRIBUTE == 0 {
            return Err(Fat32Error::NotDirectory);
        }
        if !self.directory_is_empty(device, entry.first_cluster)? {
            return Err(Fat32Error::DirectoryNotEmpty);
        }
        self.validate_cluster_chain(device, entry.first_cluster)?;

        self.delete_directory_entry(device, &entry)?;
        self.release_cluster_chain(device, entry.first_cluster)?;
        self.flush_if_supported(device)
    }

    /// Refreshes the handle's cached size and cluster chain from its directory entry.
    pub fn refresh_file<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
    ) -> Result<(), Fat32Error> {
        self.refresh_file_metadata(device, file)
    }

    pub fn seek<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        position: u64,
    ) -> Result<(), Fat32Error> {
        self.refresh_file_metadata(device, file)?;
        if position > u64::from(file.size) {
            return Err(Fat32Error::InvalidPath);
        }
        if file.size == 0 {
            file.offset = 0;
            file.cached_cluster = 0;
            file.cached_cluster_index = 0;
            return Ok(());
        }

        let cluster_size = u64::from(self.sectors_per_cluster)
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(Fat32Error::CorruptVolume)?;

        // At an exact cluster boundary, keep the cursor on the previous
        // allocated cluster. A subsequent write can extend its FAT link first.
        let cluster_index = if position > 0 && position % cluster_size == 0 {
            u32::try_from(position / cluster_size - 1).map_err(|_| Fat32Error::CorruptVolume)?
        } else {
            u32::try_from(position / cluster_size).map_err(|_| Fat32Error::CorruptVolume)?
        };

        if file.first_cluster == 0 || !self.is_valid_cluster(file.first_cluster) {
            return Err(Fat32Error::CorruptVolume);
        }

        let mut cluster = file.first_cluster;
        for _ in 0..cluster_index {
            cluster = self
                .next_cluster(device, cluster)?
                .ok_or(Fat32Error::CorruptVolume)?;
        }

        file.offset = position;
        file.cached_cluster = cluster;
        file.cached_cluster_index = cluster_index;
        Ok(())
    }

    pub fn read<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        output: &mut [u8],
    ) -> Result<usize, Fat32Error> {
        self.refresh_file_metadata(device, file)?;
        if output.is_empty() || file.offset >= u64::from(file.size) {
            return Ok(0);
        }

        let remaining = (u64::from(file.size) - file.offset) as usize;
        let requested = output.len().min(remaining);
        let cluster_size = u64::from(self.sectors_per_cluster) * SECTOR_SIZE as u64;
        let mut copied = 0usize;

        while copied < requested {
            let target_cluster_index_u64 = file.offset / cluster_size;
            let target_cluster_index =
                u32::try_from(target_cluster_index_u64).map_err(|_| Fat32Error::CorruptVolume)?;

            if target_cluster_index < file.cached_cluster_index {
                file.cached_cluster = file.first_cluster;
                file.cached_cluster_index = 0;
            }

            while file.cached_cluster_index < target_cluster_index {
                let next = self
                    .next_cluster(device, file.cached_cluster)?
                    .ok_or(Fat32Error::CorruptVolume)?;
                file.cached_cluster = next;
                file.cached_cluster_index += 1;
            }

            let cluster_offset = file.offset % cluster_size;
            let sector_in_cluster = cluster_offset / SECTOR_SIZE as u64;
            let offset_in_sector = (cluster_offset % SECTOR_SIZE as u64) as usize;
            let lba = self
                .cluster_lba(file.cached_cluster)?
                .checked_add(sector_in_cluster)
                .ok_or(Fat32Error::CorruptVolume)?;

            let mut sector = [0u8; SECTOR_SIZE];
            device
                .read_sectors(lba, &mut sector)
                .map_err(Fat32Error::Block)?;

            let bytes_to_copy = (SECTOR_SIZE - offset_in_sector).min(requested - copied);
            output[copied..copied + bytes_to_copy]
                .copy_from_slice(&sector[offset_in_sector..offset_in_sector + bytes_to_copy]);
            copied += bytes_to_copy;
            file.offset = file
                .offset
                .checked_add(bytes_to_copy as u64)
                .ok_or(Fat32Error::CorruptVolume)?;
        }

        Ok(copied)
    }

    /// Changes the visible file length, allocating or releasing FAT clusters as required.
    /// Newly exposed bytes are zero-filled; bytes hidden by shrinking are cleared within
    /// the retained final cluster so a later extension cannot reveal stale file contents.
    pub fn set_len<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        new_size: u64,
    ) -> Result<(), Fat32Error> {
        if new_size > u64::from(u32::MAX) {
            return Err(Fat32Error::FileTooLarge);
        }
        self.refresh_file_metadata(device, file)?;

        let cluster_size = u64::from(self.sectors_per_cluster)
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(Fat32Error::CorruptVolume)?;
        let volume_capacity = u64::from(self.cluster_count)
            .checked_mul(cluster_size)
            .ok_or(Fat32Error::CorruptVolume)?;
        let maximum_size = volume_capacity.min(u64::from(u32::MAX));
        if new_size > maximum_size {
            return Err(Fat32Error::FileTooLarge);
        }

        let old_size = u64::from(file.size);
        let required_clusters = if new_size == 0 {
            0
        } else {
            u32::try_from(
                new_size
                    .checked_add(cluster_size - 1)
                    .ok_or(Fat32Error::FileTooLarge)?
                    / cluster_size,
            )
            .map_err(|_| Fat32Error::FileTooLarge)?
        };
        let old_required_clusters = if old_size == 0 {
            0
        } else {
            u32::try_from(
                old_size
                    .checked_add(cluster_size - 1)
                    .ok_or(Fat32Error::CorruptVolume)?
                    / cluster_size,
            )
            .map_err(|_| Fat32Error::CorruptVolume)?
        };

        let (mut chain_count, chain_last) = self.cluster_chain_info(device, file.first_cluster)?;
        if chain_count < old_required_clusters {
            return Err(Fat32Error::CorruptVolume);
        }
        if new_size == old_size && chain_count == required_clusters {
            return Ok(());
        }

        let original_first_cluster = file.first_cluster;
        let original_size = file.size;
        let original_offset = file.offset;
        let original_cached_cluster = file.cached_cluster;
        let original_cached_cluster_index = file.cached_cluster_index;
        let original_last_cluster = chain_last;
        let mut working_first_cluster = original_first_cluster;
        let mut working_last_cluster = chain_last;
        let mut first_new_cluster = 0u32;

        while chain_count < required_clusters {
            let new_cluster = match self.allocate_cluster(device) {
                Ok(cluster) => cluster,
                Err(error) => {
                    self.rollback_appended_clusters(
                        device,
                        original_last_cluster,
                        first_new_cluster,
                    );
                    return Err(error);
                }
            };

            if first_new_cluster == 0 {
                first_new_cluster = new_cluster;
            }
            if working_last_cluster == 0 {
                working_first_cluster = new_cluster;
            } else if let Err(error) =
                self.write_fat_entry(device, working_last_cluster, new_cluster)
            {
                self.rollback_appended_clusters(device, original_last_cluster, first_new_cluster);
                return Err(error);
            }
            working_last_cluster = new_cluster;
            chain_count = chain_count
                .checked_add(1)
                .ok_or(Fat32Error::CorruptVolume)?;
        }

        // Extending a file must clear the gap before publishing the larger size.
        if new_size > old_size {
            if let Err(error) =
                self.zero_file_range(device, working_first_cluster, old_size, new_size)
            {
                self.rollback_appended_clusters(device, original_last_cluster, first_new_cluster);
                return Err(error);
            }
        }

        let mut retained_last_cluster = 0u32;
        let mut first_removed_cluster = 0u32;
        if required_clusters > 0 {
            retained_last_cluster = working_first_cluster;
            for _ in 1..required_clusters {
                retained_last_cluster = self
                    .next_cluster(device, retained_last_cluster)?
                    .ok_or(Fat32Error::CorruptVolume)?;
            }
            first_removed_cluster = self
                .next_cluster(device, retained_last_cluster)?
                .unwrap_or(0);
        }

        // Publish the new first cluster and length before detaching/freeing a tail.
        file.first_cluster = if required_clusters == 0 {
            0
        } else {
            working_first_cluster
        };
        file.size = new_size as u32;
        file.offset = file.offset.min(new_size);
        file.cached_cluster = file.first_cluster;
        file.cached_cluster_index = 0;
        if let Err(error) = self.update_file_directory_entry(device, file) {
            file.first_cluster = original_first_cluster;
            file.size = original_size;
            file.offset = original_offset;
            file.cached_cluster = original_cached_cluster;
            file.cached_cluster_index = original_cached_cluster_index;
            self.rollback_appended_clusters(device, original_last_cluster, first_new_cluster);
            return Err(error);
        }
        self.flush_if_supported(device)?;

        // On shrink, clear the portion of the retained final cluster after EOF.
        if new_size < old_size && required_clusters > 0 {
            let retained_capacity = u64::from(required_clusters)
                .checked_mul(cluster_size)
                .ok_or(Fat32Error::CorruptVolume)?;
            self.zero_file_range(device, file.first_cluster, new_size, retained_capacity)?;
        }

        if first_removed_cluster != 0 {
            // Detach first, then reclaim. A failure during reclamation can leak
            // space, but cannot leave the visible file linked to freed clusters.
            self.write_fat_entry(device, retained_last_cluster, FAT32_EOC_MIN)?;
            self.release_cluster_chain(device, first_removed_cluster)?;
        } else if required_clusters == 0 && original_first_cluster != 0 {
            self.release_cluster_chain(device, original_first_cluster)?;
        }

        self.flush_if_supported(device)
    }

    /// Appends data at the current on-disk EOF as one filesystem operation.
    pub fn append<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        input: &[u8],
    ) -> Result<usize, Fat32Error> {
        if input.is_empty() {
            return Ok(0);
        }
        self.refresh_file_metadata(device, file)?;
        file.offset = u64::from(file.size);
        file.cached_cluster = file.first_cluster;
        file.cached_cluster_index = 0;
        self.write(device, file, input)
    }

    pub fn write<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        input: &[u8],
    ) -> Result<usize, Fat32Error> {
        if input.is_empty() {
            return Ok(0);
        }
        self.refresh_file_metadata(device, file)?;

        let end_offset = file
            .offset
            .checked_add(input.len() as u64)
            .ok_or(Fat32Error::FileTooLarge)?;
        if end_offset > u64::from(u32::MAX) {
            return Err(Fat32Error::FileTooLarge);
        }

        let cluster_size = u64::from(self.sectors_per_cluster)
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(Fat32Error::CorruptVolume)?;
        let required_clusters = u32::try_from(
            end_offset
                .checked_add(cluster_size - 1)
                .ok_or(Fat32Error::FileTooLarge)?
                / cluster_size,
        )
        .map_err(|_| Fat32Error::FileTooLarge)?;

        if file.first_cluster == 0 {
            file.first_cluster = self.allocate_cluster(device)?;
            file.cached_cluster = file.first_cluster;
            file.cached_cluster_index = 0;
            self.update_file_directory_entry(device, file)?;
        }

        let mut last_cluster = file.first_cluster;
        let mut chain_length = 1u32;
        while chain_length < required_clusters {
            match self.next_cluster(device, last_cluster)? {
                Some(next) => last_cluster = next,
                None => {
                    let new_cluster = self.allocate_cluster(device)?;
                    if let Err(error) = self.write_fat_entry(device, last_cluster, new_cluster) {
                        let _ = self.write_fat_entry(device, new_cluster, 0);
                        return Err(error);
                    }
                    last_cluster = new_cluster;
                }
            }
            chain_length = chain_length
                .checked_add(1)
                .ok_or(Fat32Error::CorruptVolume)?;
        }

        let mut copied = 0usize;
        while copied < input.len() {
            let target_cluster_index =
                u32::try_from(file.offset / cluster_size).map_err(|_| Fat32Error::FileTooLarge)?;

            if target_cluster_index < file.cached_cluster_index {
                file.cached_cluster = file.first_cluster;
                file.cached_cluster_index = 0;
            }
            while file.cached_cluster_index < target_cluster_index {
                file.cached_cluster = self
                    .next_cluster(device, file.cached_cluster)?
                    .ok_or(Fat32Error::CorruptVolume)?;
                file.cached_cluster_index += 1;
            }

            let cluster_offset = file.offset % cluster_size;
            let sector_in_cluster = cluster_offset / SECTOR_SIZE as u64;
            let offset_in_sector = (cluster_offset % SECTOR_SIZE as u64) as usize;
            let lba = self
                .cluster_lba(file.cached_cluster)?
                .checked_add(sector_in_cluster)
                .ok_or(Fat32Error::CorruptVolume)?;
            let bytes_to_copy = (SECTOR_SIZE - offset_in_sector).min(input.len() - copied);

            let mut sector = [0u8; SECTOR_SIZE];
            if offset_in_sector != 0 || bytes_to_copy != SECTOR_SIZE {
                device
                    .read_sectors(lba, &mut sector)
                    .map_err(Fat32Error::Block)?;
            }
            sector[offset_in_sector..offset_in_sector + bytes_to_copy]
                .copy_from_slice(&input[copied..copied + bytes_to_copy]);
            device
                .write_sectors(lba, &sector)
                .map_err(Fat32Error::Block)?;

            copied += bytes_to_copy;
            file.offset = file
                .offset
                .checked_add(bytes_to_copy as u64)
                .ok_or(Fat32Error::FileTooLarge)?;
        }

        file.size = file
            .size
            .max(u32::try_from(end_offset).map_err(|_| Fat32Error::FileTooLarge)?);
        self.update_file_directory_entry(device, file)?;
        self.flush_if_supported(device)?;
        Ok(copied)
    }
}

#[allow(dead_code)] // Used by host-side storage tests; the kernel ESP is preformatted.
fn format_write_zero_run<B: BlockDevice>(
    device: &mut B,
    partition: Partition,
    first_lba: u64,
    sector_count: u64,
) -> Result<(), Fat32Error> {
    const BATCH_SECTORS: usize = 7;
    let zeroes = [0u8; SECTOR_SIZE * BATCH_SECTORS];
    let mut written = 0u64;
    while written < sector_count {
        let count = (sector_count - written).min(BATCH_SECTORS as u64) as usize;
        let lba = first_lba
            .checked_add(written)
            .ok_or(Fat32Error::CorruptVolume)?;
        let end = partition
            .start_lba
            .checked_add(partition.sector_count)
            .ok_or(Fat32Error::CorruptVolume)?;
        let batch_end = lba
            .checked_add(count as u64)
            .ok_or(Fat32Error::CorruptVolume)?;
        if lba < partition.start_lba || batch_end > end {
            return Err(Fat32Error::CorruptVolume);
        }
        device
            .write_sectors(lba, &zeroes[..count * SECTOR_SIZE])
            .map_err(Fat32Error::Block)?;
        written += count as u64;
    }
    Ok(())
}

#[allow(dead_code)] // Used by host-side storage tests; the kernel ESP is preformatted.
fn format_write_sector<B: BlockDevice>(
    device: &mut B,
    partition: Partition,
    lba: u64,
    sector: &[u8; SECTOR_SIZE],
) -> Result<(), Fat32Error> {
    let end = partition
        .start_lba
        .checked_add(partition.sector_count)
        .ok_or(Fat32Error::CorruptVolume)?;
    if lba < partition.start_lba || lba >= end {
        return Err(Fat32Error::CorruptVolume);
    }
    device.write_sectors(lba, sector).map_err(Fat32Error::Block)
}

#[allow(dead_code)] // Used by host-side storage tests; the kernel ESP is preformatted.
fn format_read_sector<B: BlockDevice>(
    device: &mut B,
    partition: Partition,
    lba: u64,
) -> Result<[u8; SECTOR_SIZE], Fat32Error> {
    let end = partition
        .start_lba
        .checked_add(partition.sector_count)
        .ok_or(Fat32Error::CorruptVolume)?;
    if lba < partition.start_lba || lba >= end {
        return Err(Fat32Error::CorruptVolume);
    }
    let mut sector = [0u8; SECTOR_SIZE];
    device
        .read_sectors(lba, &mut sector)
        .map_err(Fat32Error::Block)?;
    Ok(sector)
}

#[allow(dead_code)] // Used by host-side storage tests; the kernel ESP is preformatted.
fn calculate_fat32_layout(total_sectors: u32) -> Result<(u8, u32, u32), Fat32Error> {
    for sectors_per_cluster in [1u8, 2, 4, 8, 16, 32, 64] {
        let mut fat_size = 1u32;
        let mut converged = false;
        let mut cluster_count = 0u32;
        for _ in 0..16 {
            let fat_area = fat_size.checked_mul(2).ok_or(Fat32Error::CorruptVolume)?;
            let first_data = 32u32
                .checked_add(fat_area)
                .ok_or(Fat32Error::CorruptVolume)?;
            if first_data >= total_sectors {
                break;
            }
            cluster_count = (total_sectors - first_data) / u32::from(sectors_per_cluster);
            let entries = u64::from(cluster_count)
                .checked_add(2)
                .ok_or(Fat32Error::CorruptVolume)?;
            let fat_bytes = entries.checked_mul(4).ok_or(Fat32Error::CorruptVolume)?;
            let required = fat_bytes
                .checked_add(SECTOR_SIZE as u64 - 1)
                .ok_or(Fat32Error::CorruptVolume)?
                / SECTOR_SIZE as u64;
            let required = u32::try_from(required).map_err(|_| Fat32Error::CorruptVolume)?;
            if required == fat_size {
                converged = true;
                break;
            }
            fat_size = required;
        }
        if converged && (FAT32_MIN_CLUSTER_COUNT..=0x0FFF_FFEE).contains(&cluster_count) {
            return Ok((sectors_per_cluster, fat_size, cluster_count));
        }
    }
    Err(Fat32Error::UnsupportedFormat)
}

/// Formats only the supplied, already partitioned FAT32 extent and mounts it.
/// Every write is range-checked against the partition, never against disk LBA 0.
#[allow(dead_code)] // Used by host-side storage tests; the kernel ESP is preformatted.
pub fn format<B: BlockDevice>(device: &mut B, partition: Partition) -> Result<Volume, Fat32Error> {
    if !partition.kind.supports_fat32() {
        return Err(Fat32Error::UnsupportedFormat);
    }
    let info = device.info().map_err(Fat32Error::Block)?;
    if info.device_read_only {
        return Err(Fat32Error::Block(BlockError::ReadOnly));
    }
    let partition_end = partition
        .start_lba
        .checked_add(partition.sector_count)
        .ok_or(Fat32Error::CorruptVolume)?;
    if partition.start_lba == 0
        || partition.sector_count == 0
        || partition_end > info.capacity_sectors
    {
        return Err(Fat32Error::CorruptVolume);
    }
    let total_sectors = u32::try_from(partition.sector_count.min(u64::from(u32::MAX)))
        .map_err(|_| Fat32Error::UnsupportedFormat)?;
    let (sectors_per_cluster, fat_size, cluster_count) = calculate_fat32_layout(total_sectors)?;
    let fat_start = partition
        .start_lba
        .checked_add(32)
        .ok_or(Fat32Error::CorruptVolume)?;
    let second_fat = fat_start
        .checked_add(u64::from(fat_size))
        .ok_or(Fat32Error::CorruptVolume)?;
    let data_start = second_fat
        .checked_add(u64::from(fat_size))
        .ok_or(Fat32Error::CorruptVolume)?;
    let root_cluster_lba = data_start;

    let mut boot = [0u8; SECTOR_SIZE];
    boot[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    boot[3..11].copy_from_slice(b"SHINUOS ");
    boot[11..13].copy_from_slice(&(SECTOR_SIZE as u16).to_le_bytes());
    boot[13] = sectors_per_cluster;
    boot[14..16].copy_from_slice(&32u16.to_le_bytes());
    boot[16] = 2;
    boot[21] = 0xF8;
    boot[24..26].copy_from_slice(&63u16.to_le_bytes());
    boot[26..28].copy_from_slice(&255u16.to_le_bytes());
    let hidden = u32::try_from(partition.start_lba).unwrap_or(0);
    boot[28..32].copy_from_slice(&hidden.to_le_bytes());
    boot[32..36].copy_from_slice(&total_sectors.to_le_bytes());
    boot[36..40].copy_from_slice(&fat_size.to_le_bytes());
    boot[40..42].copy_from_slice(&0u16.to_le_bytes());
    boot[42..44].copy_from_slice(&0u16.to_le_bytes());
    boot[44..48].copy_from_slice(&2u32.to_le_bytes());
    boot[48..50].copy_from_slice(&1u16.to_le_bytes());
    boot[50..52].copy_from_slice(&6u16.to_le_bytes());
    boot[64] = 0x80;
    boot[66] = 0x29;
    let volume_id = (partition.start_lba as u32).rotate_left(7) ^ total_sectors ^ 0x5348_494E;
    boot[67..71].copy_from_slice(&volume_id.to_le_bytes());
    boot[71..82].copy_from_slice(b"SHINU ROOT ");
    boot[82..90].copy_from_slice(b"FAT32   ");
    boot[510] = 0x55;
    boot[511] = 0xAA;

    let mut fs_info = [0u8; SECTOR_SIZE];
    fs_info[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    fs_info[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    fs_info[488..492].copy_from_slice(&u32::MAX.to_le_bytes());
    fs_info[492..496].copy_from_slice(&u32::MAX.to_le_bytes());
    fs_info[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());

    format_write_sector(device, partition, partition.start_lba, &boot)?;
    format_write_sector(device, partition, partition.start_lba + 6, &boot)?;
    format_write_sector(device, partition, partition.start_lba + 1, &fs_info)?;
    format_write_sector(device, partition, partition.start_lba + 7, &fs_info)?;

    let zero = [0u8; SECTOR_SIZE];
    for fat_index in 0..2u64 {
        let fat_base = fat_start
            .checked_add(
                fat_index
                    .checked_mul(u64::from(fat_size))
                    .ok_or(Fat32Error::CorruptVolume)?,
            )
            .ok_or(Fat32Error::CorruptVolume)?;
        format_write_zero_run(device, partition, fat_base, u64::from(fat_size))?;
        let mut first_fat_sector = [0u8; SECTOR_SIZE];
        first_fat_sector[0..4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes());
        first_fat_sector[4..8].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
        first_fat_sector[8..12].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
        format_write_sector(device, partition, fat_base, &first_fat_sector)?;
    }

    for sector_index in 0..u64::from(sectors_per_cluster) {
        format_write_sector(
            device,
            partition,
            root_cluster_lba
                .checked_add(sector_index)
                .ok_or(Fat32Error::CorruptVolume)?,
            &zero,
        )?;
    }

    if info.flush_supported {
        device.flush().map_err(Fat32Error::Block)?;
    }

    for (offset, expected) in [
        (0u64, &boot),
        (6u64, &boot),
        (1u64, &fs_info),
        (7u64, &fs_info),
    ] {
        let actual = format_read_sector(
            device,
            partition,
            partition
                .start_lba
                .checked_add(offset)
                .ok_or(Fat32Error::CorruptVolume)?,
        )?;
        if actual != *expected {
            return Err(Fat32Error::CorruptVolume);
        }
    }
    for fat_index in 0..2u64 {
        let fat_lba = fat_start
            .checked_add(
                fat_index
                    .checked_mul(u64::from(fat_size))
                    .ok_or(Fat32Error::CorruptVolume)?,
            )
            .ok_or(Fat32Error::CorruptVolume)?;
        let sector = format_read_sector(device, partition, fat_lba)?;
        if read_u32(&sector, 0)? != 0x0FFF_FFF8
            || read_u32(&sector, 4)? != 0x0FFF_FFFF
            || read_u32(&sector, 8)? != 0x0FFF_FFFF
        {
            return Err(Fat32Error::CorruptVolume);
        }
    }
    for sector_index in 0..u64::from(sectors_per_cluster) {
        let sector = format_read_sector(
            device,
            partition,
            root_cluster_lba
                .checked_add(sector_index)
                .ok_or(Fat32Error::CorruptVolume)?,
        )?;
        if sector.iter().any(|byte| *byte != 0) {
            return Err(Fat32Error::CorruptVolume);
        }
    }

    let volume = Volume::mount(device, partition)?;
    if volume.info().cluster_count != cluster_count {
        return Err(Fat32Error::CorruptVolume);
    }
    Ok(volume)
}

fn parse_short_name(component: &[u8]) -> Result<[u8; 11], Fat32Error> {
    if component.is_empty() || component == b"." || component == b".." {
        return Err(Fat32Error::InvalidPath);
    }

    let mut name = [b' '; 11];
    let mut extension_separator = None;
    for (index, &byte) in component.iter().enumerate() {
        if byte == b'.' {
            if extension_separator.is_some() {
                return Err(Fat32Error::InvalidPath);
            }
            extension_separator = Some(index);
            continue;
        }

        if !byte.is_ascii()
            || byte <= b' '
            || matches!(
                byte,
                b'"' | b'*'
                    | b'+'
                    | b','
                    | b'/'
                    | b':'
                    | b';'
                    | b'<'
                    | b'='
                    | b'>'
                    | b'?'
                    | b'['
                    | b'\\'
                    | b']'
                    | b'|'
            )
        {
            return Err(Fat32Error::InvalidPath);
        }
    }

    let base_end = extension_separator.unwrap_or(component.len());
    let extension_start = extension_separator
        .map(|index| index + 1)
        .unwrap_or(component.len());
    let base = &component[..base_end];
    let extension = &component[extension_start..];

    if base.is_empty() || base.len() > 8 || extension.len() > 3 {
        return Err(Fat32Error::InvalidPath);
    }

    for (index, byte) in base.iter().enumerate() {
        name[index] = byte.to_ascii_uppercase();
    }
    for (index, byte) in extension.iter().enumerate() {
        name[8 + index] = byte.to_ascii_uppercase();
    }

    Ok(name)
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, Fat32Error> {
    let value = bytes
        .get(offset..offset + 2)
        .ok_or(Fat32Error::CorruptVolume)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, Fat32Error> {
    let value = bytes
        .get(offset..offset + 4)
        .ok_or(Fat32Error::CorruptVolume)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

const fn size_of_u32() -> usize {
    core::mem::size_of::<u32>()
}
