extern crate alloc;

#[path = "../../../src/block.rs"]
mod block;
#[path = "../../../abi/directory.rs"]
mod directory_abi;
#[path = "../../../src/fat32.rs"]
mod fat32;
#[path = "../../../src/fat32_lfn.rs"]
mod fat32_lfn;
#[path = "../../../src/jfs.rs"]
mod jfs;
#[path = "../../../src/partition.rs"]
mod partition;
#[path = "../../../src/partition_provision.rs"]
mod partition_provision;
#[cfg(test)]
#[path = "../../../src/storage_sync_policy.rs"]
mod storage_sync_policy;

use std::collections::BTreeMap;

use block::{BlockDevice, BlockDeviceInfo, BlockError, SECTOR_SIZE};
#[cfg(test)]
use partition_provision::{PartitionTable, ProvisionError};

#[derive(Clone)]
struct MemoryDisk {
    capacity: u64,
    sectors: BTreeMap<u64, [u8; SECTOR_SIZE]>,
    writes: Vec<u64>,
    flushes: usize,
    flush_attempts: usize,
    write_attempts: usize,
    read_only: bool,
    fail_write_lba: Option<u64>,
    fail_write_at: Option<usize>,
    fail_flush_at: Option<usize>,
}

impl MemoryDisk {
    fn new(capacity: u64) -> Self {
        Self {
            capacity,
            sectors: BTreeMap::new(),
            writes: Vec::new(),
            flushes: 0,
            flush_attempts: 0,
            write_attempts: 0,
            read_only: false,
            fail_write_lba: None,
            fail_write_at: None,
            fail_flush_at: None,
        }
    }

    fn set_sector(&mut self, lba: u64, sector: [u8; SECTOR_SIZE]) {
        self.sectors.insert(lba, sector);
    }

    fn sector(&self, lba: u64) -> [u8; SECTOR_SIZE] {
        self.sectors.get(&lba).copied().unwrap_or([0; SECTOR_SIZE])
    }

    fn mbr_with_partition(capacity: u64) -> Self {
        let mut disk = Self::new(capacity);
        let mut mbr = [0u8; SECTOR_SIZE];
        let offset = 446;
        mbr[offset + 4] = 0x07;
        mbr[offset + 8..offset + 12].copy_from_slice(&2048u32.to_le_bytes());
        mbr[offset + 12..offset + 16].copy_from_slice(&2048u32.to_le_bytes());
        mbr[510] = 0x55;
        mbr[511] = 0xAA;
        disk.set_sector(0, mbr);
        disk
    }

    fn gpt_with_partition(capacity: u64) -> Self {
        let mut disk = Self::new(capacity);
        let mut protective_mbr = [0u8; SECTOR_SIZE];
        protective_mbr[446 + 4] = 0xEE;
        protective_mbr[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        protective_mbr[446 + 12..446 + 16]
            .copy_from_slice(&u32::try_from(capacity - 1).unwrap().to_le_bytes());
        protective_mbr[510] = 0x55;
        protective_mbr[511] = 0xAA;
        disk.set_sector(0, protective_mbr);

        let entry_count = 128u32;
        let entry_size = 128usize;
        let entries_sectors = 32u64;
        let primary_entries_lba = 2u64;
        let backup_header_lba = capacity - 1;
        let backup_entries_lba = backup_header_lba - entries_sectors;
        let first_usable = 34u64;
        let last_usable = backup_entries_lba - 1;

        let mut entries = vec![0u8; entry_count as usize * entry_size];
        entries[0..16].copy_from_slice(&[0xA5; 16]);
        entries[16..32].copy_from_slice(&[0x5A; 16]);
        entries[32..40].copy_from_slice(&2048u64.to_le_bytes());
        entries[40..48].copy_from_slice(&4095u64.to_le_bytes());
        let entries_crc = crc32(&entries);

        for (index, lba) in (primary_entries_lba..primary_entries_lba + entries_sectors)
            .chain(backup_entries_lba..backup_entries_lba + entries_sectors)
            .enumerate()
        {
            let source_offset = (index % entries_sectors as usize) * SECTOR_SIZE;
            let mut sector = [0u8; SECTOR_SIZE];
            sector.copy_from_slice(&entries[source_offset..source_offset + SECTOR_SIZE]);
            disk.set_sector(lba, sector);
        }

        let primary = make_gpt_header(
            1,
            backup_header_lba,
            first_usable,
            last_usable,
            primary_entries_lba,
            entry_count,
            entry_size as u32,
            entries_crc,
        );
        let backup = make_gpt_header(
            backup_header_lba,
            1,
            first_usable,
            last_usable,
            backup_entries_lba,
            entry_count,
            entry_size as u32,
            entries_crc,
        );
        disk.set_sector(1, primary);
        disk.set_sector(backup_header_lba, backup);
        disk
    }

    fn read_entry_array(&mut self, first_lba: u64, sectors: usize) -> Vec<u8> {
        let mut bytes = vec![0u8; sectors * SECTOR_SIZE];
        self.read_sectors(first_lba, &mut bytes).unwrap();
        bytes
    }
}

impl BlockDevice for MemoryDisk {
    fn info(&self) -> Result<BlockDeviceInfo, BlockError> {
        Ok(BlockDeviceInfo {
            capacity_sectors: self.capacity,
            device_read_only: self.read_only,
            flush_supported: true,
        })
    }

    fn read_sectors(&mut self, first_sector: u64, output: &mut [u8]) -> Result<(), BlockError> {
        if output.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::InvalidBufferLength);
        }
        let count = (output.len() / SECTOR_SIZE) as u64;
        if first_sector
            .checked_add(count)
            .is_none_or(|end| end > self.capacity)
        {
            return Err(BlockError::OutOfRange);
        }
        for (index, target) in output.chunks_exact_mut(SECTOR_SIZE).enumerate() {
            let lba = first_sector + index as u64;
            target.copy_from_slice(&self.sector(lba));
        }
        Ok(())
    }

    fn write_sectors(&mut self, first_sector: u64, input: &[u8]) -> Result<(), BlockError> {
        self.write_attempts += 1;
        if self.fail_write_at == Some(self.write_attempts) {
            self.fail_write_at = None;
            return Err(BlockError::DeviceError);
        }
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        if input.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::InvalidBufferLength);
        }
        let count = (input.len() / SECTOR_SIZE) as u64;
        if first_sector
            .checked_add(count)
            .is_none_or(|end| end > self.capacity)
        {
            return Err(BlockError::OutOfRange);
        }
        for (index, source) in input.chunks_exact(SECTOR_SIZE).enumerate() {
            let lba = first_sector + index as u64;
            if self.fail_write_lba == Some(lba) {
                return Err(BlockError::DeviceError);
            }
            let mut sector = [0u8; SECTOR_SIZE];
            sector.copy_from_slice(source);
            self.sectors.insert(lba, sector);
            self.writes.push(lba);
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.flush_attempts += 1;
        if self.fail_flush_at == Some(self.flush_attempts) {
            self.fail_flush_at = None;
            return Err(BlockError::DeviceError);
        }
        self.flushes += 1;
        Ok(())
    }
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

#[allow(clippy::too_many_arguments)]
fn make_gpt_header(
    current: u64,
    alternate: u64,
    first_usable: u64,
    last_usable: u64,
    entries_lba: u64,
    entry_count: u32,
    entry_size: u32,
    entries_crc: u32,
) -> [u8; SECTOR_SIZE] {
    let mut header = [0u8; SECTOR_SIZE];
    header[..8].copy_from_slice(b"EFI PART");
    header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    header[12..16].copy_from_slice(&92u32.to_le_bytes());
    header[24..32].copy_from_slice(&current.to_le_bytes());
    header[32..40].copy_from_slice(&alternate.to_le_bytes());
    header[40..48].copy_from_slice(&first_usable.to_le_bytes());
    header[48..56].copy_from_slice(&last_usable.to_le_bytes());
    header[56..72].copy_from_slice(&[0x11; 16]);
    header[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    header[80..84].copy_from_slice(&entry_count.to_le_bytes());
    header[84..88].copy_from_slice(&entry_size.to_le_bytes());
    header[88..92].copy_from_slice(&entries_crc.to_le_bytes());
    let crc = crc32(&header[..92]);
    header[16..20].copy_from_slice(&crc.to_le_bytes());
    header
}

#[test]
fn mbr_inventory_aligns_free_extent_and_custom_size() {
    let mut disk = MemoryDisk::mbr_with_partition(3_000_000);
    let info = partition_provision::inspect(&mut disk).unwrap();
    assert_eq!(info.table, PartitionTable::Mbr);
    assert!(info.maximum_sectors > 2_097_152);

    let plan = partition_provision::plan_custom_gib(&mut disk, 1).unwrap();
    assert_eq!(plan.start_lba % 2048, 0);
    assert_eq!(plan.sector_count, 2_097_152);
    assert_eq!(plan.start_lba, 4096);
}

#[test]
fn mbr_rejects_overlaps_and_uninitialized_whole_disk() {
    let mut overlapping = MemoryDisk::mbr_with_partition(100_000);
    let mut mbr = overlapping.sector(0);
    let second = 446 + 16;
    mbr[second + 4] = 0x83;
    mbr[second + 8..second + 12].copy_from_slice(&3000u32.to_le_bytes());
    mbr[second + 12..second + 16].copy_from_slice(&2048u32.to_le_bytes());
    overlapping.set_sector(0, mbr);
    assert_eq!(
        partition_provision::inspect(&mut overlapping),
        Err(ProvisionError::InvalidTable)
    );

    let mut blank = MemoryDisk::new(100_000);
    let mut mbr = [0u8; SECTOR_SIZE];
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    blank.set_sector(0, mbr);
    assert_eq!(
        partition_provision::inspect(&mut blank),
        Err(ProvisionError::WholeDiskRequiresInitialization)
    );
    assert!(blank.writes.is_empty());
}

#[test]
fn mbr_unused_entry_with_nonzero_bytes_is_rejected_without_writes() {
    let mut disk = MemoryDisk::mbr_with_partition(100_000);
    let mut mbr = disk.sector(0);
    mbr[446 + 16 + 1] = 0xFE;
    disk.set_sector(0, mbr);

    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::InvalidTable)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn stale_gpt_headers_on_mbr_disks_are_rejected_without_writes() {
    for lba in [1, 99_999] {
        let mut disk = MemoryDisk::mbr_with_partition(100_000);
        let mut stale_header = [0u8; SECTOR_SIZE];
        stale_header[..8].copy_from_slice(b"EFI PART");
        disk.set_sector(lba, stale_header);

        assert_eq!(
            partition_provision::inspect(&mut disk),
            Err(ProvisionError::DegradedGpt)
        );
        assert!(disk.writes.is_empty());
    }
}

#[test]
fn read_only_device_is_never_written() {
    let mut disk = MemoryDisk::mbr_with_partition(100_000);
    disk.read_only = true;
    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::ReadOnly)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn gpt_commit_updates_both_copies_and_preserves_existing_entry() {
    let mut disk = MemoryDisk::gpt_with_partition(100_000);
    let original_primary = disk.read_entry_array(2, 32);
    let original_entry = original_primary[..128].to_vec();

    let plan = partition_provision::plan_maximum(&mut disk).unwrap();
    assert_eq!(plan.table, PartitionTable::Gpt);
    assert_eq!(plan.start_lba % 2048, 0);
    let partition = partition_provision::commit(&mut disk, plan).unwrap();
    assert_eq!(partition.start_lba, plan.start_lba);

    let backup_entries_lba = disk.capacity - 1 - 32;
    let primary = disk.read_entry_array(2, 32);
    let backup = disk.read_entry_array(backup_entries_lba, 32);
    assert_eq!(primary, backup);
    assert_eq!(&primary[..128], original_entry.as_slice());
    assert_ne!(&primary[128..144], &[0u8; 16]);
    assert_eq!(disk.flushes, 2);
    assert_eq!(
        partition.kind,
        partition::PartitionType::Gpt(partition::GPT_TYPE_SHINU_JFS)
    );
    assert_eq!(
        partition::find_first_jfs(&mut disk).unwrap(),
        Some(partition)
    );
    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::NoFreeExtent)
    );
    let mut formatted = jfs::Volume::format(
        &mut disk,
        partition.start_lba,
        partition.sector_count,
        [0x5A; 16],
    )
    .unwrap();
    assert_eq!(formatted.superblock().uuid, [0x5A; 16]);
    let mut file = formatted.create(&mut disk, b"/etc/provision.txt").unwrap();
    assert_eq!(formatted.write(&mut disk, &mut file, b"native JFS"), Ok(10));
    drop(file);
    let mounted =
        jfs::Volume::mount(&mut disk, partition.start_lba, partition.sector_count).unwrap();
    assert_eq!(mounted.superblock().uuid, [0x5A; 16]);
    let mut reopened = mounted.open(&mut disk, b"/etc/provision.txt").unwrap();
    let mut contents = [0u8; 10];
    assert_eq!(
        mounted.read(&mut disk, &mut reopened, &mut contents),
        Ok(10)
    );
    assert_eq!(&contents, b"native JFS");
    assert_eq!(
        partition_provision::plan_maximum(&mut disk),
        Err(ProvisionError::NoFreeExtent)
    );
}

#[test]
fn degraded_gpt_is_rejected_without_writes() {
    let mut disk = MemoryDisk::gpt_with_partition(100_000);
    let mut backup = disk.sector(disk.capacity - 1);
    backup[16] ^= 0xFF;
    disk.set_sector(disk.capacity - 1, backup);
    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::DegradedGpt)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn gpt_header_reserved_padding_must_be_zero() {
    let mut disk = MemoryDisk::gpt_with_partition(100_000);
    let mut primary = disk.sector(1);
    primary[92] = 0xA5;
    disk.set_sector(1, primary);

    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::DegradedGpt)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn gpt_unused_entry_with_nonzero_tail_is_rejected_without_writes() {
    let mut disk = MemoryDisk::gpt_with_partition(100_000);
    let backup_header_lba = disk.capacity - 1;
    let backup_entries_lba = backup_header_lba - 32;

    let mut primary_first = disk.sector(2);
    primary_first[128 + 16] = 0x5A;
    disk.set_sector(2, primary_first);
    let mut backup_first = disk.sector(backup_entries_lba);
    backup_first[128 + 16] = 0x5A;
    disk.set_sector(backup_entries_lba, backup_first);

    let entries = disk.read_entry_array(2, 32);
    let entries_crc = crc32(&entries);
    disk.set_sector(
        1,
        make_gpt_header(
            1,
            backup_header_lba,
            34,
            backup_entries_lba - 1,
            2,
            128,
            128,
            entries_crc,
        ),
    );
    disk.set_sector(
        backup_header_lba,
        make_gpt_header(
            backup_header_lba,
            1,
            34,
            backup_entries_lba - 1,
            backup_entries_lba,
            128,
            128,
            entries_crc,
        ),
    );

    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::InvalidTable)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn gpt_entry_array_smaller_than_uefi_minimum_is_rejected_without_writes() {
    let mut disk = MemoryDisk::gpt_with_partition(100_000);
    let backup_header_lba = disk.capacity - 1;
    let backup_entries_lba = backup_header_lba - 32;
    let entries = disk.read_entry_array(2, 32);
    let entries_crc = crc32(&entries[..128]);

    disk.set_sector(
        1,
        make_gpt_header(
            1,
            backup_header_lba,
            34,
            backup_entries_lba - 1,
            2,
            1,
            128,
            entries_crc,
        ),
    );
    disk.set_sector(
        backup_header_lba,
        make_gpt_header(
            backup_header_lba,
            1,
            34,
            backup_entries_lba - 1,
            backup_entries_lba,
            1,
            128,
            entries_crc,
        ),
    );

    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::DegradedGpt)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn protective_mbr_requires_other_partition_records_to_be_zero() {
    let mut disk = MemoryDisk::gpt_with_partition(100_000);
    let mut mbr = disk.sector(0);
    mbr[446 + 16 + 1] = 0xFE;
    disk.set_sector(0, mbr);

    assert_eq!(
        partition_provision::inspect(&mut disk),
        Err(ProvisionError::DegradedGpt)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn format_writes_only_inside_new_partition_and_preserves_existing_data() {
    let mut disk = MemoryDisk::mbr_with_partition(80_000);
    let mut first_sentinel = [0u8; SECTOR_SIZE];
    first_sentinel.fill(0xA5);
    let mut last_sentinel = [0u8; SECTOR_SIZE];
    last_sentinel.fill(0x5A);
    disk.set_sector(2048, first_sentinel);
    disk.set_sector(4095, last_sentinel);

    let plan = partition_provision::plan_maximum(&mut disk).unwrap();
    let partition = partition_provision::commit(&mut disk, plan).unwrap();
    let mut volume = jfs::Volume::format(
        &mut disk,
        partition.start_lba,
        partition.sector_count,
        [0x5A; 16],
    )
    .unwrap();
    assert_eq!(disk.sector(2048), first_sentinel);
    assert_eq!(disk.sector(4095), last_sentinel);
    assert!(disk.writes.iter().all(|lba| {
        *lba == 0
            || (*lba >= partition.start_lba && *lba < partition.start_lba + partition.sector_count)
    }));
    assert!(disk.flushes >= 2);

    let mut file = volume.create(&mut disk, b"/etc/PROVISION.TXT").unwrap();
    assert_eq!(
        volume.write(&mut disk, &mut file, b"partition-safe"),
        Ok(14)
    );
    drop(file);
    let mounted =
        jfs::Volume::mount(&mut disk, partition.start_lba, partition.sector_count).unwrap();
    let mut reopened = mounted.open(&mut disk, b"/etc/PROVISION.TXT").unwrap();
    let mut contents = [0u8; 14];
    assert_eq!(
        mounted.read(&mut disk, &mut reopened, &mut contents),
        Ok(14)
    );
    assert_eq!(&contents, b"partition-safe");
}

#[test]
fn failed_partition_metadata_write_does_not_format_data_extent() {
    let mut disk = MemoryDisk::mbr_with_partition(80_000);
    let plan = partition_provision::plan_maximum(&mut disk).unwrap();
    disk.fail_write_lba = Some(0);
    assert!(partition_provision::commit(&mut disk, plan).is_err());
    assert!(disk.writes.is_empty());
    assert_eq!(disk.sector(plan.start_lba), [0; SECTOR_SIZE]);
}

#[test]
fn failed_gpt_backup_write_never_touches_primary_or_data() {
    let mut disk = MemoryDisk::gpt_with_partition(100_000);
    let plan = partition_provision::plan_maximum(&mut disk).unwrap();
    let backup_entries_lba = disk.capacity - 1 - 32;
    disk.fail_write_lba = Some(backup_entries_lba);
    assert!(partition_provision::commit(&mut disk, plan).is_err());
    assert!(disk.writes.is_empty());
    assert_eq!(disk.sector(plan.start_lba), [0; SECTOR_SIZE]);
    assert_eq!(
        disk.sector(1),
        make_gpt_header(
            1,
            disk.capacity - 1,
            34,
            backup_entries_lba - 1,
            2,
            128,
            128,
            crc32(&disk.read_entry_array(2, 32)[..128 * 128]),
        )
    );
}

#[test]
fn failed_gpt_primary_write_leaves_degraded_table_without_formatting() {
    for fail_lba in [2, 1] {
        let mut disk = MemoryDisk::gpt_with_partition(100_000);
        let plan = partition_provision::plan_maximum(&mut disk).unwrap();
        let backup_entries_lba = disk.capacity - 1 - 32;
        disk.fail_write_lba = Some(fail_lba);

        assert!(partition_provision::commit(&mut disk, plan).is_err());
        assert!(disk.writes.iter().any(|lba| *lba == backup_entries_lba));
        assert!(disk.writes.iter().any(|lba| *lba == disk.capacity - 1));
        assert!(!disk.writes.contains(&1));
        assert!(
            disk.writes
                .iter()
                .all(|lba| { *lba >= backup_entries_lba || (2..34).contains(lba) })
        );
        assert_eq!(disk.sector(plan.start_lba), [0; SECTOR_SIZE]);
        assert_eq!(
            partition_provision::inspect(&mut disk),
            Err(ProvisionError::DegradedGpt)
        );
    }
}

#[test]
fn failed_mbr_partition_flush_does_not_format_the_data_extent() {
    let mut disk = MemoryDisk::mbr_with_partition(80_000);
    let plan = partition_provision::plan_maximum(&mut disk).unwrap();
    disk.fail_flush_at = Some(disk.flush_attempts + 1);

    assert!(partition_provision::commit(&mut disk, plan).is_err());
    assert_eq!(disk.sector(plan.start_lba), [0; SECTOR_SIZE]);
    assert!(disk.writes.iter().all(|lba| *lba == 0));
}

#[test]
fn gpt_flush_failures_never_format_the_proposed_extent() {
    let mut probe = MemoryDisk::gpt_with_partition(100_000);
    let plan = partition_provision::plan_maximum(&mut probe).unwrap();
    partition_provision::commit(&mut probe, plan).unwrap();
    let flush_steps = probe.flush_attempts;
    assert!(flush_steps > 0);

    for offset in 1..=flush_steps {
        let mut disk = MemoryDisk::gpt_with_partition(100_000);
        let plan = partition_provision::plan_maximum(&mut disk).unwrap();
        let end = plan.start_lba + plan.sector_count;
        disk.fail_flush_at = Some(disk.flush_attempts + offset);

        assert!(
            partition_provision::commit(&mut disk, plan).is_err(),
            "GPT flush boundary {offset} unexpectedly succeeded"
        );
        assert_eq!(disk.sector(plan.start_lba), [0; SECTOR_SIZE]);
        assert!(
            disk.writes
                .iter()
                .all(|lba| *lba < plan.start_lba || *lba >= end),
            "GPT commit wrote into the proposed filesystem extent at flush boundary {offset}"
        );
    }
}

#[test]
fn failed_jfs_format_is_not_reused_after_partition_commit() {
    let mut base = MemoryDisk::mbr_with_partition(80_000);
    let plan = partition_provision::plan_maximum(&mut base).unwrap();
    let partition = partition_provision::commit(&mut base, plan).unwrap();
    let partition_end = partition.start_lba + partition.sector_count;

    let mut probe = base.clone();
    jfs::Volume::format(
        &mut probe,
        partition.start_lba,
        partition.sector_count,
        [0x5A; 16],
    )
    .unwrap();
    let write_steps = probe.write_attempts - base.write_attempts;
    let flush_steps = probe.flush_attempts - base.flush_attempts;
    assert!(write_steps > 0);
    assert!(flush_steps > 0);

    for offset in 1..=write_steps {
        let mut disk = base.clone();
        let first_new_write = disk.writes.len();
        disk.fail_write_at = Some(disk.write_attempts + offset);
        assert!(
            jfs::Volume::format(
                &mut disk,
                partition.start_lba,
                partition.sector_count,
                [0x5A; 16],
            )
            .is_err(),
            "JFS format write boundary {offset} unexpectedly succeeded"
        );
        assert!(
            disk.writes[first_new_write..]
                .iter()
                .all(|lba| *lba >= partition.start_lba && *lba < partition_end),
            "JFS format wrote outside its selected partition"
        );
        if let Ok(replanned) = partition_provision::plan_maximum(&mut disk) {
            assert_ne!(
                replanned.start_lba, partition.start_lba,
                "an incompletely formatted JFS extent was offered for reuse"
            );
        }
    }

    for offset in 1..=flush_steps {
        let mut disk = base.clone();
        let first_new_write = disk.writes.len();
        disk.fail_flush_at = Some(disk.flush_attempts + offset);
        assert!(
            jfs::Volume::format(
                &mut disk,
                partition.start_lba,
                partition.sector_count,
                [0x5A; 16],
            )
            .is_err(),
            "JFS format flush boundary {offset} unexpectedly succeeded"
        );
        assert!(
            disk.writes[first_new_write..]
                .iter()
                .all(|lba| *lba >= partition.start_lba && *lba < partition_end),
            "JFS format wrote outside its selected partition"
        );
        if let Ok(replanned) = partition_provision::plan_maximum(&mut disk) {
            assert_ne!(
                replanned.start_lba, partition.start_lba,
                "an incompletely formatted JFS extent was offered for reuse"
            );
        }
    }
}

#[test]
fn existing_fat32_mount_does_not_write_to_disk() {
    let mut disk = MemoryDisk::new(80_000);
    let mut mbr = [0u8; SECTOR_SIZE];
    let offset = 446;
    mbr[offset + 4] = 0x0C;
    mbr[offset + 8..offset + 12].copy_from_slice(&2048u32.to_le_bytes());
    mbr[offset + 12..offset + 16].copy_from_slice(&70_000u32.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    disk.set_sector(0, mbr);
    let partition = partition::Partition {
        start_lba: 2048,
        sector_count: 70_000,
        kind: partition::PartitionType::Mbr(0x0C),
    };
    let _volume = fat32::format(&mut disk, partition).unwrap();
    disk.writes.clear();

    let discovered = partition::find_first_fat32(&mut disk).unwrap().unwrap();
    let _mounted = fat32::Volume::mount(&mut disk, discovered).unwrap();
    assert!(disk.writes.is_empty());
}

#[test]
fn fat32_free_space_is_counted_from_the_active_fat() {
    let mut disk = MemoryDisk::new(80_000);
    let mut mbr = [0u8; SECTOR_SIZE];
    let offset = 446;
    mbr[offset + 4] = 0x0C;
    mbr[offset + 8..offset + 12].copy_from_slice(&2048u32.to_le_bytes());
    mbr[offset + 12..offset + 16].copy_from_slice(&70_000u32.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    disk.set_sector(0, mbr);
    let partition = partition::Partition {
        start_lba: 2048,
        sector_count: 70_000,
        kind: partition::PartitionType::Mbr(0x0C),
    };

    let mut volume = fat32::format(&mut disk, partition).unwrap();
    let free_before = volume.free_bytes(&mut disk).unwrap();
    assert!(free_before > 0);
    let mut file = volume.create(&mut disk, b"/space.bin").unwrap();
    volume.write(&mut disk, &mut file, &[0xA5; 512]).unwrap();
    let free_after = volume.free_bytes(&mut disk).unwrap();
    assert!(free_after < free_before);
}

fn gpt_with_fat32_partition(type_guid: [u8; 16]) -> MemoryDisk {
    let mut disk = MemoryDisk::gpt_with_partition(80_000);
    let backup_header_lba = disk.capacity - 1;
    let backup_entries_lba = backup_header_lba - 32;
    let mut entries = disk.read_entry_array(2, 32);
    entries[..16].copy_from_slice(&type_guid);
    entries[16..32].copy_from_slice(&[0x5A; 16]);
    entries[32..40].copy_from_slice(&2048u64.to_le_bytes());
    entries[40..48].copy_from_slice(&72_047u64.to_le_bytes());
    let entries_crc = crc32(&entries);

    for index in 0..32 {
        let mut sector = [0u8; SECTOR_SIZE];
        sector.copy_from_slice(&entries[index * SECTOR_SIZE..(index + 1) * SECTOR_SIZE]);
        disk.set_sector(2 + index as u64, sector);
        disk.set_sector(backup_entries_lba + index as u64, sector);
    }
    disk.set_sector(
        1,
        make_gpt_header(
            1,
            backup_header_lba,
            34,
            backup_entries_lba - 1,
            2,
            128,
            128,
            entries_crc,
        ),
    );
    disk.set_sector(
        backup_header_lba,
        make_gpt_header(
            backup_header_lba,
            1,
            34,
            backup_entries_lba - 1,
            backup_entries_lba,
            128,
            128,
            entries_crc,
        ),
    );

    let partition = partition::Partition {
        start_lba: 2048,
        sector_count: 70_000,
        kind: partition::PartitionType::Gpt(type_guid),
    };
    let _volume = fat32::format(&mut disk, partition).unwrap();
    disk.writes.clear();
    disk
}

fn update_gpt_entry_array(disk: &mut MemoryDisk, entries: &[u8]) {
    let backup_header_lba = disk.capacity - 1;
    let backup_entries_lba = backup_header_lba - 32;
    let entries_crc = crc32(entries);

    for (index, lba) in (2..34)
        .chain(backup_entries_lba..backup_entries_lba + 32)
        .enumerate()
    {
        let source_offset = (index % 32) * SECTOR_SIZE;
        let mut sector = [0u8; SECTOR_SIZE];
        sector.copy_from_slice(&entries[source_offset..source_offset + SECTOR_SIZE]);
        disk.set_sector(lba, sector);
    }

    for header_lba in [1, backup_header_lba] {
        let mut header = disk.sector(header_lba);
        header[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        header[16..20].fill(0);
        let header_crc = crc32(&header[..92]);
        header[16..20].copy_from_slice(&header_crc.to_le_bytes());
        disk.set_sector(header_lba, header);
    }
}

#[test]
fn gpt_fat32_discovery_rejects_malformed_later_entry() {
    let mut disk = gpt_with_fat32_partition(partition::GPT_TYPE_BASIC_DATA);
    let mut entries = disk.read_entry_array(2, 32);
    let second_entry = 128;
    entries[second_entry..second_entry + 16].copy_from_slice(&[0x42; 16]);
    entries[second_entry + 16..second_entry + 32].fill(0);
    entries[second_entry + 32..second_entry + 40].copy_from_slice(&4096u64.to_le_bytes());
    entries[second_entry + 40..second_entry + 48].copy_from_slice(&8191u64.to_le_bytes());
    update_gpt_entry_array(&mut disk, &entries);

    assert_eq!(
        partition::find_first_fat32(&mut disk),
        Err(partition::PartitionError::InvalidGptPartitionArray)
    );
    assert!(disk.writes.is_empty());
}

#[test]
fn gpt_efi_system_fat32_is_not_selected_as_vfs_root() {
    let mut esp = gpt_with_fat32_partition(partition::GPT_TYPE_EFI_SYSTEM);
    assert_eq!(partition::find_first_fat32(&mut esp).unwrap(), None);
    assert!(esp.writes.is_empty());
    let inventory = partition_provision::inspect(&mut esp).unwrap();
    assert_eq!(inventory.table, PartitionTable::Gpt);
    let plan = partition_provision::plan_maximum(&mut esp).unwrap();
    assert!(plan.start_lba > 72_047);
    assert!(plan.end_lba_inclusive() < 79_967);

    let mut basic_data = gpt_with_fat32_partition(partition::GPT_TYPE_BASIC_DATA);
    assert_eq!(
        partition::find_first_fat32(&mut basic_data).unwrap(),
        Some(partition::Partition {
            start_lba: 2048,
            sector_count: 70_000,
            kind: partition::PartitionType::Gpt(partition::GPT_TYPE_BASIC_DATA),
        })
    );
    assert!(basic_data.writes.is_empty());
}

#[cfg(test)]
#[path = "publication.rs"]
mod publication;

#[cfg(test)]
#[path = "../../../src/vfs_publication.rs"]
mod vfs_publication;

#[cfg(test)]
#[path = "../../../src/vfs_temporary.rs"]
mod vfs_temporary;


#[cfg(test)]
#[test]
fn writable_root_requires_flush_even_when_no_writes_are_dirty() {
    assert!(storage_sync_policy::must_flush(true, false, false));
    assert!(storage_sync_policy::must_flush(true, false, true));
}

#[cfg(test)]
#[test]
fn read_only_or_absent_root_skips_flush_only_when_no_writes_are_dirty() {
    assert!(!storage_sync_policy::must_flush(true, true, false));
    assert!(!storage_sync_policy::must_flush(false, false, false));
    assert!(storage_sync_policy::must_flush(true, true, true));
    assert!(storage_sync_policy::must_flush(false, false, true));
}
