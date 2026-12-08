use crate::{
    block::{BlockDevice, BlockError, SECTOR_SIZE},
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
}

impl File {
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

#[derive(Clone, Copy)]
struct DirectoryEntry {
    attributes: u8,
    first_cluster: u32,
    size: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Volume {
    partition: Partition,
    fat_start_lba: u64,
    data_start_lba: u64,
    fat_size_sectors: u32,
    total_sectors: u32,
    sectors_per_cluster: u8,
    cluster_count: u32,
    root_cluster: u32,
}

impl Volume {
    pub fn mount<B: BlockDevice>(
        device: &mut B,
        partition: Partition,
    ) -> Result<Self, Fat32Error> {
        if !matches!(partition.partition_type, 0x0B | 0x0C) {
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

        let fat_offset = u64::from(reserved_sectors)
            .checked_add(u64::from(active_fat) * u64::from(fat_size_sectors))
            .ok_or(Fat32Error::CorruptVolume)?;
        let fat_start_lba = partition
            .start_lba
            .checked_add(fat_offset)
            .ok_or(Fat32Error::CorruptVolume)?;
        let data_start_lba = partition
            .start_lba
            .checked_add(u64::from(first_data_sector))
            .ok_or(Fat32Error::CorruptVolume)?;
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

        let lba = self
            .fat_start_lba
            .checked_add(fat_sector_offset)
            .ok_or(Fat32Error::CorruptVolume)?;
        let mut sector = [0u8; SECTOR_SIZE];
        device
            .read_sectors(lba, &mut sector)
            .map_err(Fat32Error::Block)?;

        let offset = (byte_offset % SECTOR_SIZE as u64) as usize;
        Ok(read_u32(&sector, offset)? & 0x0FFF_FFFF)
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

    fn find_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        directory_cluster: u32,
        wanted_name: &[u8; 11],
    ) -> Result<Option<DirectoryEntry>, Fat32Error> {
        let mut cluster = directory_cluster;
        let mut traversed_clusters = 0u32;

        loop {
            let cluster_lba = self.cluster_lba(cluster)?;
            for sector_index in 0..u64::from(self.sectors_per_cluster) {
                let lba = cluster_lba
                    .checked_add(sector_index)
                    .ok_or(Fat32Error::CorruptVolume)?;
                let mut sector = [0u8; SECTOR_SIZE];
                device
                    .read_sectors(lba, &mut sector)
                    .map_err(Fat32Error::Block)?;

                for entry in sector.chunks_exact(32) {
                    if entry[0] == 0 {
                        return Ok(None);
                    }
                    if entry[0] == 0xE5 {
                        continue;
                    }

                    let attributes = entry[11];
                    if attributes == LONG_NAME_ATTRIBUTE
                        || attributes & VOLUME_LABEL_ATTRIBUTE != 0
                    {
                        continue;
                    }
                    if &entry[..11] != wanted_name {
                        continue;
                    }

                    let high_cluster = u32::from(read_u16(entry, 20)?);
                    let low_cluster = u32::from(read_u16(entry, 26)?);
                    let first_cluster = ((high_cluster << 16) | low_cluster) & 0x0FFF_FFFF;
                    let size = read_u32(entry, 28)?;

                    return Ok(Some(DirectoryEntry {
                        attributes,
                        first_cluster,
                        size,
                    }));
                }
            }

            let Some(next) = self.next_cluster(device, cluster)? else {
                return Ok(None);
            };
            cluster = next;
            traversed_clusters = traversed_clusters.saturating_add(1);
            if traversed_clusters >= self.cluster_count {
                return Err(Fat32Error::CorruptVolume);
            }
        }
    }

    pub fn open<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<File, Fat32Error> {
        let mut components = path
            .split(|byte| *byte == b'/')
            .filter(|component| !component.is_empty())
            .peekable();

        let mut directory_cluster = self.root_cluster;
        loop {
            let component = components.next().ok_or(Fat32Error::IsDirectory)?;
            let wanted_name = parse_short_name(component)?;
            let entry = self
                .find_directory_entry(device, directory_cluster, &wanted_name)?
                .ok_or(Fat32Error::NotFound)?;

            if components.peek().is_some() {
                if entry.attributes & DIRECTORY_ATTRIBUTE == 0 {
                    return Err(Fat32Error::NotDirectory);
                }
                if !self.is_valid_cluster(entry.first_cluster) {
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
            });
        }
    }

    pub fn read<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        output: &mut [u8],
    ) -> Result<usize, Fat32Error> {
        if output.is_empty() || file.offset >= u64::from(file.size) {
            return Ok(0);
        }

        let remaining = (u64::from(file.size) - file.offset) as usize;
        let requested = output.len().min(remaining);
        let cluster_size = u64::from(self.sectors_per_cluster) * SECTOR_SIZE as u64;
        let mut copied = 0usize;

        while copied < requested {
            let target_cluster_index_u64 = file.offset / cluster_size;
            let target_cluster_index = u32::try_from(target_cluster_index_u64)
                .map_err(|_| Fat32Error::CorruptVolume)?;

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
                b'"' | b'*' | b'+' | b',' | b'/' | b':' | b';' | b'<' | b'='
                    | b'>' | b'?' | b'[' | b'\\' | b']' | b'|'
            )
        {
            return Err(Fat32Error::InvalidPath);
        }
    }

    let base_end = extension_separator.unwrap_or(component.len());
    let extension_start = extension_separator.map(|index| index + 1).unwrap_or(component.len());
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
