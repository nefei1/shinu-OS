use crate::block::{BlockDevice, BlockError, SECTOR_SIZE};

const MBR_PARTITION_TABLE_OFFSET: usize = 446;
const MBR_PARTITION_ENTRY_SIZE: usize = 16;
const MBR_SIGNATURE_OFFSET: usize = 510;

const PARTITION_TYPE_FAT32_CHS: u8 = 0x0B;
const PARTITION_TYPE_FAT32_LBA: u8 = 0x0C;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Partition {
    pub start_lba: u64,
    pub sector_count: u64,
    pub partition_type: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PartitionError {
    Block(BlockError),
    InvalidMbrSignature,
    InvalidPartitionEntry,
}

/// Finds the first primary MBR partition using a standard FAT32 partition type.
///
/// Extended/logical partitions and GPT are intentionally not interpreted yet.
/// The parser validates the candidate range against the block device capacity
/// before returning it to a filesystem driver.
pub fn find_first_fat32<B: BlockDevice>(
    device: &mut B,
) -> Result<Option<Partition>, PartitionError> {
    let info = device.info().map_err(PartitionError::Block)?;
    let mut sector = [0u8; SECTOR_SIZE];
    device
        .read_sectors(0, &mut sector)
        .map_err(PartitionError::Block)?;

    if sector[MBR_SIGNATURE_OFFSET] != 0x55
        || sector[MBR_SIGNATURE_OFFSET + 1] != 0xAA
    {
        return Err(PartitionError::InvalidMbrSignature);
    }

    for index in 0..4 {
        let start = MBR_PARTITION_TABLE_OFFSET + index * MBR_PARTITION_ENTRY_SIZE;
        let entry = &sector[start..start + MBR_PARTITION_ENTRY_SIZE];
        let partition_type = entry[4];

        if !matches!(
            partition_type,
            PARTITION_TYPE_FAT32_CHS | PARTITION_TYPE_FAT32_LBA
        ) {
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

        if start_lba == 0
            || sector_count == 0
            || end_lba > info.capacity_sectors
        {
            return Err(PartitionError::InvalidPartitionEntry);
        }

        return Ok(Some(Partition {
            start_lba,
            sector_count,
            partition_type,
        }));
    }

    Ok(None)
}
