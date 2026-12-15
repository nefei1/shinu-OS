extern crate alloc;

pub mod block {
    pub const SECTOR_SIZE: usize = 512;
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum BlockError {
        InvalidBufferLength,
        OutOfRange,
        ReadOnly,
        UnsupportedOperation,
        Timeout,
        DeviceError,
        NotReady,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct BlockDeviceInfo {
        pub capacity_sectors: u64,
        pub device_read_only: bool,
        pub flush_supported: bool,
    }
    pub trait BlockDevice {
        fn info(&self) -> Result<BlockDeviceInfo, BlockError>;
        fn read_sectors(&mut self, first_sector: u64, output: &mut [u8]) -> Result<(), BlockError>;
        fn write_sectors(&mut self, first_sector: u64, input: &[u8]) -> Result<(), BlockError>;
        fn flush(&mut self) -> Result<(), BlockError>;
    }
}

#[path = "../../../src/jfs.rs"]
pub mod jfs;

#[cfg(test)]
mod tests {
    use super::{block::*, jfs::*};
    use std::vec;
    #[derive(Clone)]
    struct Disk {
        bytes: Vec<u8>,
        reads: usize,
        flushes: usize,
        writes: usize,
        fail_read_at: Option<usize>,
        fail_read_lba: Option<u64>,
        fail_write_at: Option<usize>,
        fail_flush_at: Option<usize>,
        flush_supported: bool,
        device_read_only: bool,
    }
    impl Disk {
        fn new(n: usize) -> Self {
            Self {
                bytes: vec![0; n * SECTOR_SIZE],
                reads: 0,
                flushes: 0,
                writes: 0,
                fail_read_at: None,
                fail_read_lba: None,
                fail_write_at: None,
                fail_flush_at: None,
                flush_supported: true,
                device_read_only: false,
            }
        }
    }
    impl BlockDevice for Disk {
        fn info(&self) -> Result<BlockDeviceInfo, BlockError> {
            Ok(BlockDeviceInfo {
                capacity_sectors: (self.bytes.len() / SECTOR_SIZE) as u64,
                device_read_only: self.device_read_only,
                flush_supported: self.flush_supported,
            })
        }
        fn read_sectors(&mut self, lba: u64, out: &mut [u8]) -> Result<(), BlockError> {
            if out.len() % SECTOR_SIZE != 0 {
                return Err(BlockError::InvalidBufferLength);
            }
            self.reads += 1;
            if self.fail_read_at == Some(self.reads) || self.fail_read_lba == Some(lba) {
                self.fail_read_at = None;
                self.fail_read_lba = None;
                return Err(BlockError::DeviceError);
            }
            let s = (lba as usize)
                .checked_mul(SECTOR_SIZE)
                .ok_or(BlockError::OutOfRange)?;
            let e = s.checked_add(out.len()).ok_or(BlockError::OutOfRange)?;
            out.copy_from_slice(self.bytes.get(s..e).ok_or(BlockError::OutOfRange)?);
            Ok(())
        }
        fn write_sectors(&mut self, lba: u64, input: &[u8]) -> Result<(), BlockError> {
            if input.len() % SECTOR_SIZE != 0 {
                return Err(BlockError::InvalidBufferLength);
            }
            if self.device_read_only {
                return Err(BlockError::ReadOnly);
            }
            self.writes += 1;
            if self.fail_write_at == Some(self.writes) {
                self.fail_write_at = None;
                return Err(BlockError::DeviceError);
            }
            let s = (lba as usize)
                .checked_mul(SECTOR_SIZE)
                .ok_or(BlockError::OutOfRange)?;
            let e = s.checked_add(input.len()).ok_or(BlockError::OutOfRange)?;
            self.bytes
                .get_mut(s..e)
                .ok_or(BlockError::OutOfRange)?
                .copy_from_slice(input);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), BlockError> {
            self.flushes += 1;
            if self.fail_flush_at == Some(self.flushes) {
                self.fail_flush_at = None;
                return Err(BlockError::DeviceError);
            }
            if !self.flush_supported {
                return Err(BlockError::UnsupportedOperation);
            }
            Ok(())
        }
    }

    #[test]
    fn geometry_is_checked_and_non_overlapping() {
        for sectors in [66_600, 131_072, 262_144, 2_097_152, 16_777_216] {
            let g = Geometry::calculate(sectors).unwrap();
            g.validate().unwrap();
            assert_eq!(g.data_start + g.data_blocks, g.backup_superblock);
            assert!(g.journal_blocks <= MAX_JOURNAL_BLOCKS);
        }
        assert_eq!(Geometry::calculate(66_601), Err(Error::InvalidPartition));
        assert_eq!(Geometry::calculate(512), Err(Error::TooSmall));
    }

    #[test]
    fn superblock_round_trip_and_checksum() {
        let g = Geometry::calculate(262_144).unwrap();
        let sb = Superblock {
            uuid: [0x42; 16],
            clean: true,
            total_blocks: g.total_blocks,
            geometry: g,
            journal_head: 0,
            journal_tail: 0,
            transaction_sequence: 7,
            generation: 3,
            compatible_features: 0,
            read_only_features: 0,
            incompatible_features: 0,
        };
        let bytes = sb.encode().unwrap();
        assert_eq!(Superblock::decode(&bytes), Ok(sb));
        let mut bad = bytes;
        bad[80] ^= 1;
        assert_eq!(Superblock::decode(&bad), Err(Error::InvalidSuperblock));
    }

    #[test]
    fn inode_extent_bounds_are_validated() {
        let inode = Inode {
            number: 2,
            generation: 9,
            kind: 1,
            flags: 0,
            size: 4096,
            allocated_blocks: 1,
            parent: 1,
            extent_count: 1,
            extent_tree_root: 0,
            extent_tree_height: 0,
            extent_tree_nodes: 0,
            extents: [
                Extent {
                    logical_start: 0,
                    physical_start: 100,
                    block_count: 1,
                },
                Extent::default(),
                Extent::default(),
                Extent::default(),
            ],
        };
        let bytes = inode.encode().unwrap();
        assert_eq!(Inode::decode(&bytes, 90, 200), Ok(inode));
        assert_eq!(Inode::decode(&bytes, 101, 200), Err(Error::CorruptMetadata));
    }

    #[test]
    fn directory_records_validate_utf8_and_boundaries() {
        let mut b = [0u8; BLOCK_SIZE];
        b[0..8].copy_from_slice(&2u64.to_le_bytes());
        b[8..12].copy_from_slice(&1u32.to_le_bytes());
        b[12] = 1;
        b[13..15].copy_from_slice(&24u16.to_le_bytes());
        b[15] = 3;
        b[16..19].copy_from_slice(b"abc");
        assert_eq!(parse_directory_record(&b, 0).unwrap().unwrap().name, "abc");
        b[16] = 0xff;
        assert_eq!(parse_directory_record(&b, 0), Err(Error::CorruptMetadata));
        assert_eq!(
            parse_directory_record(&b, BLOCK_SIZE - 8),
            Err(Error::CorruptMetadata)
        );
    }

    #[test]
    fn format_mount_and_backup_superblock_recovery() {
        let mut d = Disk::new(66_600 + 64);
        let v = Volume::format(&mut d, 8, 66_600, [7; 16]).unwrap();
        assert_eq!(v.info().partition_start_lba, 8);
        assert_eq!(v.superblock().uuid, [7; 16]);
        // Damage only the primary superblock; the independently checked backup remains usable.
        d.bytes[8 * SECTOR_SIZE] ^= 0x40;
        let recovered = Volume::mount(&mut d, 8, 66_600).unwrap();
        assert_eq!(recovered.superblock().uuid, [7; 16]);
    }

    #[test]
    fn formatter_requires_flush_before_any_write() {
        let mut d = Disk::new(66_600 + 32);
        d.flush_supported = false;
        assert_eq!(
            Volume::format(&mut d, 8, 66_600, [1; 16]),
            Err(Error::FlushUnsupported)
        );
        assert!(d.bytes.iter().all(|b| *b == 0));
    }
    fn leave_committed_metadata_transaction(
        disk: &mut Disk,
    ) -> (u64, [u8; BLOCK_SIZE], u64, u64) {
        let mut volume = Volume::format(disk, 8, 66_600, [0x3A; 16]).unwrap();
        let target = volume.superblock().geometry.inode_table_start + 1;
        let mut image = [0u8; BLOCK_SIZE];
        image[0] = 0xA5;
        let next_write = disk.writes + 4;
        disk.fail_write_at = Some(next_write);
        assert_eq!(
            volume.commit_metadata(
                disk,
                &[MetadataImage {
                    target_block: target,
                    bytes: &image,
                }],
            ),
            Err(Error::Block(BlockError::DeviceError))
        );

        let superblock = volume.superblock();
        let geometry = superblock.geometry;
        let slot_blocks = MAX_TRANSACTION_BLOCKS as u64 + 2;
        let slot_start = geometry.journal_start + 2 + superblock.journal_head * slot_blocks;
        let commit_block = slot_start + slot_blocks - 1;
        let commit_lba = 8 + commit_block * SECTORS_PER_BLOCK;
        let image_lba = 8 + (slot_start + 1) * SECTORS_PER_BLOCK;
        (target, image, commit_lba, image_lba)
    }

    #[test]
    fn mount_fails_closed_at_every_read_boundary_without_writes() {
        let mut base = Disk::new(66_600 + 64);
        Volume::format(&mut base, 8, 66_600, [0x61; 16]).unwrap();

        let mut probe = base.clone();
        let reads_before = probe.reads;
        Volume::mount(&mut probe, 8, 66_600).unwrap();
        let read_steps = probe.reads - reads_before;
        assert!(read_steps > 0);

        for offset in 1..=read_steps {
            let mut disk = base.clone();
            let writes_before = disk.writes;
            disk.fail_read_at = Some(disk.reads + offset);
            assert!(
                Volume::mount(&mut disk, 8, 66_600).is_err(),
                "mount read boundary {offset} unexpectedly succeeded"
            );
            assert_eq!(
                disk.writes, writes_before,
                "mount wrote to the volume after read boundary {offset} failed"
            );
        }
    }

    #[test]
    fn corrupt_journal_commit_fails_closed_without_writes() {
        let mut disk = Disk::new(66_600 + 64);
        let (_, _, commit_lba, _) = leave_committed_metadata_transaction(&mut disk);
        disk.bytes[commit_lba as usize * SECTOR_SIZE] ^= 0x01;
        let writes_before = disk.writes;

        assert!(matches!(
            Volume::mount(&mut disk, 8, 66_600),
            Err(Error::JournalCorrupt)
        ));
        assert_eq!(disk.writes, writes_before);
    }

    #[test]
    fn journal_replay_read_failure_fails_closed_without_writes() {
        let mut disk = Disk::new(66_600 + 64);
        let (_, _, _, image_lba) = leave_committed_metadata_transaction(&mut disk);
        let writes_before = disk.writes;
        disk.fail_read_lba = Some(image_lba);

        assert!(matches!(
            Volume::mount(&mut disk, 8, 66_600),
            Err(Error::Block(BlockError::DeviceError))
        ));
        assert_eq!(disk.writes, writes_before);
    }

    #[test]
    fn journal_replay_flush_failure_keeps_committed_record_retryable() {
        let mut disk = Disk::new(66_600 + 64);
        let (target, image, _, _) = leave_committed_metadata_transaction(&mut disk);
        disk.fail_flush_at = Some(disk.flushes + 1);

        assert!(matches!(
            Volume::mount(&mut disk, 8, 66_600),
            Err(Error::Block(BlockError::DeviceError))
        ));

        let recovered = Volume::mount(&mut disk, 8, 66_600).unwrap();
        assert_eq!(recovered.superblock().uuid, [0x3A; 16]);
        let mut actual = [0u8; BLOCK_SIZE];
        disk.read_sectors(8 + target * SECTORS_PER_BLOCK, &mut actual)
            .unwrap();
        assert_eq!(actual, image);
    }

    #[test]
    fn committed_metadata_is_replayed_after_home_write_failure() {
        let mut d = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut d, 8, 66_600, [3; 16]).unwrap();
        let target = volume.superblock().geometry.inode_table_start + 1;
        let mut image = [0u8; BLOCK_SIZE];
        image[0] = 0xA5;
        let next_write = d.writes + 4; // descriptor, image, commit, then the home write.
        d.fail_write_at = Some(next_write);
        let result = volume.commit_metadata(
            &mut d,
            &[MetadataImage {
                target_block: target,
                bytes: &image,
            }],
        );
        assert_eq!(result, Err(Error::Block(BlockError::DeviceError)));
        let recovered = Volume::mount(&mut d, 8, 66_600).unwrap();
        assert_eq!(recovered.superblock().uuid, [3; 16]);
        let mut actual = [0u8; BLOCK_SIZE];
        d.read_sectors(8 + target * SECTORS_PER_BLOCK, &mut actual)
            .unwrap();
        assert_eq!(actual, image);
    }

    #[test]
    fn clean_volume_mounts_read_only_without_flush_or_write_access() {
        for (device_read_only, flush_supported) in [(true, true), (false, false)] {
            let mut d = Disk::new(66_600 + 64);
            Volume::format(&mut d, 8, 66_600, [0x51; 16]).unwrap();
            d.device_read_only = device_read_only;
            d.flush_supported = flush_supported;
            let mut volume = Volume::mount(&mut d, 8, 66_600).unwrap();
            assert!(volume.info().read_only);
            assert!(matches!(
                volume.create(&mut d, b"/tmp/read-only-rejected"),
                Err(Error::ReadOnly)
            ));
        }
    }

    #[test]
    fn committed_metadata_is_not_replayed_on_a_read_only_device() {
        let mut d = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut d, 8, 66_600, [0x39; 16]).unwrap();
        let target = volume.superblock().geometry.inode_table_start + 1;
        let mut image = [0u8; BLOCK_SIZE];
        image[0] = 0xC7;
        let next_write = d.writes + 4; // descriptor, image, commit, then the home write.
        d.fail_write_at = Some(next_write);
        assert_eq!(
            volume.commit_metadata(
                &mut d,
                &[MetadataImage {
                    target_block: target,
                    bytes: &image,
                }],
            ),
            Err(Error::Block(BlockError::DeviceError))
        );

        d.device_read_only = true;
        assert_eq!(Volume::mount(&mut d, 8, 66_600), Err(Error::ReadOnly));
    }

    fn assert_file_after_failed_write(
        disk: &mut Disk,
        base_free_blocks: u64,
        expected: &[u8; BLOCK_SIZE],
    ) {
        let mut mounted = Volume::mount(disk, 8, 66_600).unwrap();
        let mut file = mounted.open(disk, b"/etc/fault-boundary.bin").unwrap();
        let size = file.size();
        let mut actual = [0u8; BLOCK_SIZE];
        let read = mounted.read(disk, &mut file, &mut actual).unwrap();
        match size {
            0 => {
                assert_eq!(read, 0);
                assert_eq!(mounted.info().free_blocks_hint, base_free_blocks);
            }
            size if size == BLOCK_SIZE as u64 => {
                assert_eq!(read, BLOCK_SIZE);
                assert_eq!(&actual, expected);
                assert_eq!(mounted.info().free_blocks_hint, base_free_blocks - 1);
            }
            other => panic!("recovered file has an invalid size: {other}"),
        }
    }

    #[test]
    fn file_write_recovers_at_every_data_journal_home_and_checkpoint_boundary() {
        let mut base = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut base, 8, 66_600, [0xA7; 16]).unwrap();
        let file = volume
            .create(&mut base, b"/etc/fault-boundary.bin")
            .unwrap();
        drop(file);
        let base_free_blocks = volume.info().free_blocks_hint;

        let payload = [0xD3; BLOCK_SIZE];
        let mut probe = base.clone();
        let mut probe_volume = Volume::mount(&mut probe, 8, 66_600).unwrap();
        let mut probe_file = probe_volume
            .open(&mut probe, b"/etc/fault-boundary.bin")
            .unwrap();
        let write_start = probe.writes;
        let flush_start = probe.flushes;
        assert_eq!(
            probe_volume
                .write(&mut probe, &mut probe_file, &payload)
                .unwrap(),
            BLOCK_SIZE
        );
        let write_steps = probe.writes - write_start;
        let flush_steps = probe.flushes - flush_start;
        assert!(write_steps >= 8);
        assert!(flush_steps >= 7);

        for offset in 1..=write_steps {
            let mut disk = base.clone();
            let mut volume = Volume::mount(&mut disk, 8, 66_600).unwrap();
            let mut file = volume.open(&mut disk, b"/etc/fault-boundary.bin").unwrap();
            disk.fail_write_at = Some(disk.writes + offset);
            assert!(
                volume.write(&mut disk, &mut file, &payload).is_err(),
                "write boundary {offset} unexpectedly succeeded"
            );
            drop(file);
            assert_file_after_failed_write(&mut disk, base_free_blocks, &payload);
        }

        for offset in 1..=flush_steps {
            let mut disk = base.clone();
            let mut volume = Volume::mount(&mut disk, 8, 66_600).unwrap();
            let mut file = volume.open(&mut disk, b"/etc/fault-boundary.bin").unwrap();
            disk.fail_flush_at = Some(disk.flushes + offset);
            assert!(
                volume.write(&mut disk, &mut file, &payload).is_err(),
                "flush boundary {offset} unexpectedly succeeded"
            );
            drop(file);
            assert_file_after_failed_write(&mut disk, base_free_blocks, &payload);
        }
    }

    #[test]
    fn metadata_transactions_reject_duplicate_and_reserved_targets() {
        let mut d = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut d, 8, 66_600, [4; 16]).unwrap();
        let image = [0u8; BLOCK_SIZE];
        assert_eq!(
            volume.commit_metadata(
                &mut d,
                &[
                    MetadataImage {
                        target_block: volume.superblock().geometry.data_start,
                        bytes: &image
                    },
                    MetadataImage {
                        target_block: volume.superblock().geometry.data_start,
                        bytes: &image
                    },
                ]
            ),
            Err(Error::CorruptMetadata)
        );
        assert_eq!(
            volume.commit_metadata(
                &mut d,
                &[MetadataImage {
                    target_block: 0,
                    bytes: &image
                },]
            ),
            Err(Error::CorruptMetadata)
        );
    }

    #[test]
    fn formatter_creates_the_expected_unix_directory_tree() {
        let mut d = Disk::new(66_600 + 64);
        Volume::format(&mut d, 8, 66_600, [5; 16]).unwrap();
        let geometry = Geometry::calculate(66_600).unwrap();
        let mut root = [0u8; BLOCK_SIZE];
        d.read_sectors(8 + geometry.data_start * SECTORS_PER_BLOCK, &mut root)
            .unwrap();
        let mut offset = 0usize;
        let mut names = std::vec::Vec::new();
        while let Some(record) = parse_directory_record(&root, offset).unwrap() {
            names.push(record.name);
            offset += record.record_length as usize;
        }
        assert_eq!(
            names,
            [
                "bin", "boot", "dev", "etc", "home", "lib", "mnt", "proc", "sys", "tmp", "usr",
                "var"
            ]
        );
    }

    #[test]
    fn incomplete_uncommitted_metadata_is_discarded() {
        let mut d = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut d, 8, 66_600, [6; 16]).unwrap();
        let target = volume.superblock().geometry.inode_bitmap_start;
        let mut image = [0u8; BLOCK_SIZE];
        image[0] = 0xEE;
        d.fail_write_at = Some(d.writes + 3); // descriptor and image persist; commit marker does not.
        assert_eq!(
            volume.commit_metadata(
                &mut d,
                &[MetadataImage {
                    target_block: target,
                    bytes: &image
                }]
            ),
            Err(Error::Block(BlockError::DeviceError))
        );
        Volume::mount(&mut d, 8, 66_600).unwrap();
        let mut actual = [0u8; BLOCK_SIZE];
        d.read_sectors(8 + target * SECTORS_PER_BLOCK, &mut actual)
            .unwrap();
        assert_ne!(actual, image);
    }

    #[test]
    fn jfs_path_lookup_and_directory_enumeration_use_inode_generations() {
        let mut disk = Disk::new(66_600 + 64);
        let volume = Volume::format(&mut disk, 8, 66_600, [0x33; 16]).unwrap();
        assert_eq!(
            volume.open(&mut disk, b"/usr/bin").err(),
            Some(Error::IsDirectory)
        );
        let identity = volume.directory_identity(&mut disk, b"/usr/bin").unwrap();
        assert_eq!(identity.filesystem_uuid, [0x33; 16]);
        assert_eq!(identity.inode, 14);
        assert!(
            volume
                .directory_is_ancestor_or_equal(&mut disk, b"/usr", b"/usr/bin")
                .unwrap()
        );
        assert!(
            !volume
                .directory_is_ancestor_or_equal(&mut disk, b"/bin", b"/usr/bin")
                .unwrap()
        );

        let mut cursor = volume.open_directory_cursor(&mut disk, b"/").unwrap();
        let mut names = std::vec::Vec::new();
        while let Some(entry) = volume.next_directory_entry(&mut disk, &mut cursor).unwrap() {
            names.push(entry.name);
        }
        assert_eq!(names.len(), 12);
        assert_eq!(names[0], "bin");
        assert_eq!(names[10], "usr");
        assert_eq!(names[11], "var");

        let mut usr = volume.open_directory_cursor(&mut disk, b"/usr").unwrap();
        let first = volume
            .next_directory_entry(&mut disk, &mut usr)
            .unwrap()
            .unwrap();
        let second = volume
            .next_directory_entry(&mut disk, &mut usr)
            .unwrap()
            .unwrap();
        assert_eq!(first.name, "bin");
        assert_eq!(second.name, "lib");
        assert!(first.is_directory());
        assert!(
            volume
                .next_directory_entry(&mut disk, &mut usr)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn jfs_opens_and_reads_a_file_through_its_inode_extent() {
        let mut disk = Disk::new(66_600 + 64);
        let volume = Volume::format(&mut disk, 8, 66_600, [0x44; 16]).unwrap();
        let geometry = volume.superblock().geometry;

        let mut inode_bitmap = [0u8; BLOCK_SIZE];
        disk.read_sectors(
            8 + geometry.inode_bitmap_start * SECTORS_PER_BLOCK,
            &mut inode_bitmap,
        )
        .unwrap();
        inode_bitmap[2] |= 1;
        disk.write_sectors(
            8 + geometry.inode_bitmap_start * SECTORS_PER_BLOCK,
            &inode_bitmap,
        )
        .unwrap();

        let mut block_bitmap = [0u8; BLOCK_SIZE];
        disk.read_sectors(
            8 + geometry.block_bitmap_start * SECTORS_PER_BLOCK,
            &mut block_bitmap,
        )
        .unwrap();
        block_bitmap[1] |= 0x80;
        disk.write_sectors(
            8 + geometry.block_bitmap_start * SECTORS_PER_BLOCK,
            &block_bitmap,
        )
        .unwrap();

        let data_block = geometry.data_start + 15;
        let mut data = [0u8; BLOCK_SIZE];
        data[..5].copy_from_slice(b"hello");
        disk.write_sectors(8 + data_block * SECTORS_PER_BLOCK, &data)
            .unwrap();

        let inode = Inode {
            number: 16,
            generation: 1,
            kind: 1,
            flags: 0,
            size: 5,
            allocated_blocks: 1,
            parent: 5,
            extent_count: 1,
            extent_tree_root: 0,
            extent_tree_height: 0,
            extent_tree_nodes: 0,
            extents: [
                Extent {
                    logical_start: 0,
                    physical_start: data_block,
                    block_count: 1,
                },
                Extent::default(),
                Extent::default(),
                Extent::default(),
            ],
        }
        .encode()
        .unwrap();
        let mut inode_table = [0u8; BLOCK_SIZE];
        inode_table[..INODE_SIZE].copy_from_slice(&inode);
        disk.write_sectors(
            8 + (geometry.inode_table_start + 1) * SECTORS_PER_BLOCK,
            &inode_table,
        )
        .unwrap();

        let parent_block = geometry.data_start + 4; // /etc is inode 5.
        let mut directory = [0u8; BLOCK_SIZE];
        directory[..8].copy_from_slice(&16u64.to_le_bytes());
        directory[8..12].copy_from_slice(&1u32.to_le_bytes());
        directory[12] = 1;
        directory[13..15].copy_from_slice(&32u16.to_le_bytes());
        directory[15] = 9;
        directory[16..25].copy_from_slice(b"hello.txt");
        disk.write_sectors(8 + parent_block * SECTORS_PER_BLOCK, &directory)
            .unwrap();

        let mut file = volume.open(&mut disk, b"/etc/hello.txt").unwrap();
        assert_eq!(file.size(), 5);
        let mut output = [0u8; 8];
        assert_eq!(volume.read(&mut disk, &mut file, &mut output).unwrap(), 5);
        assert_eq!(&output[..5], b"hello");
        assert_eq!(
            volume.seek(&mut disk, &mut file, 6),
            Err(Error::InvalidSeek)
        );
    }

    #[test]
    fn jfs_creates_files_and_directories_transactionally() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0x55; 16]).unwrap();
        let file = volume.create(&mut disk, b"/etc/config.txt").unwrap();
        assert_eq!(file.size(), 0);
        assert_eq!(
            volume.create(&mut disk, b"/etc/config.txt").err(),
            Some(Error::AlreadyExists)
        );
        volume.create_directory(&mut disk, b"/home/guest").unwrap();
        assert_eq!(
            volume.create_directory(&mut disk, b"/home/guest"),
            Err(Error::AlreadyExists)
        );
        let mut home = volume.open_directory_cursor(&mut disk, b"/home").unwrap();
        let entry = volume
            .next_directory_entry(&mut disk, &mut home)
            .unwrap()
            .unwrap();
        assert_eq!(entry.name, "guest");
        assert!(entry.is_directory());
        assert_eq!(
            volume.open(&mut disk, b"/home/guest").err(),
            Some(Error::IsDirectory)
        );
        assert_eq!(
            volume.open(&mut disk, b"/etc/config.txt").unwrap().size(),
            0
        );
    }

    #[test]
    fn jfs_write_allocates_blocks_and_persists_file_contents() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0x66; 16]).unwrap();
        let mut file = volume.create(&mut disk, b"/etc/config.txt").unwrap();
        assert_eq!(
            volume.write(&mut disk, &mut file, b"durable jfs").unwrap(),
            11
        );
        assert_eq!(file.size(), 11);
        volume.seek(&mut disk, &mut file, 0).unwrap();
        let mut output = [0u8; 16];
        assert_eq!(volume.read(&mut disk, &mut file, &mut output).unwrap(), 11);
        assert_eq!(&output[..11], b"durable jfs");

        let mounted = Volume::mount(&mut disk, 8, 66_600).unwrap();
        let mut reopened = mounted.open(&mut disk, b"/etc/config.txt").unwrap();
        assert_eq!(reopened.size(), 11);
        let mut persisted = [0u8; 16];
        assert_eq!(
            mounted
                .read(&mut disk, &mut reopened, &mut persisted)
                .unwrap(),
            11
        );
        assert_eq!(&persisted[..11], b"durable jfs");
    }

    #[test]
    fn jfs_file_resize_zero_fills_growth_and_reclaims_truncated_blocks() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0x77; 16]).unwrap();
        let initial_free = volume.info().free_blocks_hint;
        let mut file = volume.create(&mut disk, b"/etc/data.bin").unwrap();
        volume.write(&mut disk, &mut file, b"hello").unwrap();
        assert_eq!(volume.info().free_blocks_hint, initial_free - 1);
        volume.set_len(&mut disk, &mut file, 10).unwrap();
        assert_eq!(file.size(), 10);
        volume.seek(&mut disk, &mut file, 0).unwrap();
        let mut data = [0xFF; 10];
        assert_eq!(volume.read(&mut disk, &mut file, &mut data).unwrap(), 10);
        assert_eq!(&data, b"hello\0\0\0\0\0");

        volume.set_len(&mut disk, &mut file, 2).unwrap();
        assert_eq!(file.size(), 2);
        volume.set_len(&mut disk, &mut file, 5).unwrap();
        volume.seek(&mut disk, &mut file, 0).unwrap();
        let mut regrown = [0xFF; 5];
        assert_eq!(volume.read(&mut disk, &mut file, &mut regrown).unwrap(), 5);
        assert_eq!(&regrown, b"he\0\0\0");

        volume.set_len(&mut disk, &mut file, 0).unwrap();
        assert_eq!(file.size(), 0);
        assert_eq!(volume.info().free_blocks_hint, initial_free);
        let mounted = Volume::mount(&mut disk, 8, 66_600).unwrap();
        let reopened = mounted.open(&mut disk, b"/etc/data.bin").unwrap();
        assert_eq!(reopened.size(), 0);
    }

    #[test]
    fn jfs_rename_remove_and_inode_generation_reuse_are_consistent() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0x88; 16]).unwrap();

        let mut old = volume.create(&mut disk, b"/etc/old.txt").unwrap();
        volume.write(&mut disk, &mut old, b"data").unwrap();
        let old_identity = volume.file_identity(&mut disk, b"/etc/old.txt").unwrap();
        volume
            .rename(&mut disk, b"/etc/old.txt", b"/var/new.txt")
            .unwrap();
        let new_identity = volume.file_identity(&mut disk, b"/var/new.txt").unwrap();
        assert_eq!(old_identity, new_identity);
        assert_eq!(
            volume.open(&mut disk, b"/etc/old.txt").err(),
            Some(Error::NotFound)
        );
        drop(old);
        volume.remove_file(&mut disk, b"/var/new.txt").unwrap();
        assert_eq!(
            volume.open(&mut disk, b"/var/new.txt").err(),
            Some(Error::NotFound)
        );

        volume.create_directory(&mut disk, b"/home/parent").unwrap();
        volume.create(&mut disk, b"/home/parent/child.txt").unwrap();
        assert_eq!(
            volume.remove_directory(&mut disk, b"/home/parent"),
            Err(Error::DirectoryNotEmpty)
        );
        volume
            .remove_file(&mut disk, b"/home/parent/child.txt")
            .unwrap();
        volume
            .rename(&mut disk, b"/home/parent", b"/var/parent")
            .unwrap();
        assert!(
            volume
                .directory_is_ancestor_or_equal(&mut disk, b"/var/parent", b"/var/parent")
                .unwrap()
        );
        volume.remove_directory(&mut disk, b"/var/parent").unwrap();

        let _reused = volume.create(&mut disk, b"/etc/reused.txt").unwrap();
        let reused_identity = volume.file_identity(&mut disk, b"/etc/reused.txt").unwrap();
        assert_eq!(reused_identity.inode, old_identity.inode);
        assert!(reused_identity.generation > old_identity.generation);
    }

    #[test]
    fn jfs_external_extent_tree_maps_fragmented_file_data() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0x99; 16]).unwrap();
        let initial_free = volume.info().free_blocks_hint;
        let filler_block = alloc::vec![0xCC; BLOCK_SIZE];
        for index in 0..12 {
            let path = alloc::format!("/etc/f{index:02}.tmp");
            let mut filler = volume.create(&mut disk, path.as_bytes()).unwrap();
            volume.write(&mut disk, &mut filler, &filler_block).unwrap();
        }
        for index in (1..12).step_by(2) {
            let path = alloc::format!("/etc/f{index:02}.tmp");
            volume.remove_file(&mut disk, path.as_bytes()).unwrap();
        }
        assert_eq!(volume.info().free_blocks_hint, initial_free - 6);

        let mut file = volume.create(&mut disk, b"/etc/fragmented.bin").unwrap();
        let contents = alloc::vec![0xA5; 6 * BLOCK_SIZE];
        volume.write(&mut disk, &mut file, &contents).unwrap();
        assert_eq!(file.size(), (6 * BLOCK_SIZE) as u64);
        assert_eq!(volume.info().free_blocks_hint, initial_free - 13);
        volume.seek(&mut disk, &mut file, 0).unwrap();
        let mut read_back = alloc::vec![0u8; 6 * BLOCK_SIZE];
        assert_eq!(
            volume.read(&mut disk, &mut file, &mut read_back).unwrap(),
            read_back.len()
        );
        assert_eq!(read_back, contents);

        volume
            .set_len(&mut disk, &mut file, (4 * BLOCK_SIZE) as u64)
            .unwrap();
        assert_eq!(volume.info().free_blocks_hint, initial_free - 10);
        drop(file);

        let mut mounted = Volume::mount(&mut disk, 8, 66_600).unwrap();
        let mut reopened = mounted.open(&mut disk, b"/etc/fragmented.bin").unwrap();
        assert_eq!(reopened.size(), (4 * BLOCK_SIZE) as u64);
        let mut truncated = alloc::vec![0u8; 4 * BLOCK_SIZE];
        assert_eq!(
            mounted
                .read(&mut disk, &mut reopened, &mut truncated)
                .unwrap(),
            truncated.len()
        );
        assert!(truncated.iter().all(|byte| *byte == 0xA5));
        drop(reopened);
        mounted
            .remove_file(&mut disk, b"/etc/fragmented.bin")
            .unwrap();
        for index in (0..12).step_by(2) {
            let path = alloc::format!("/etc/f{index:02}.tmp");
            mounted.remove_file(&mut disk, path.as_bytes()).unwrap();
        }
        assert_eq!(mounted.info().free_blocks_hint, initial_free);
    }

    #[test]
    fn jfs_directories_grow_and_iterate_across_multiple_blocks() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0xAA; 16]).unwrap();
        let initial_free = volume.info().free_blocks_hint;
        for index in 0..190 {
            let path = alloc::format!("/tmp/f{index:03}.txt");
            let _file = volume.create(&mut disk, path.as_bytes()).unwrap();
        }
        assert_eq!(volume.info().free_blocks_hint, initial_free - 1);
        let mut cursor = volume.open_directory_cursor(&mut disk, b"/tmp").unwrap();
        let mut count = 0usize;
        while volume
            .next_directory_entry(&mut disk, &mut cursor)
            .unwrap()
            .is_some()
        {
            count += 1;
        }
        assert_eq!(count, 190);
        let last = volume.open(&mut disk, b"/tmp/f189.txt").unwrap();
        assert_eq!(last.size(), 0);

        let mounted = Volume::mount(&mut disk, 8, 66_600).unwrap();
        let mut cursor = mounted.open_directory_cursor(&mut disk, b"/tmp").unwrap();
        let mut remounted_count = 0usize;
        while mounted
            .next_directory_entry(&mut disk, &mut cursor)
            .unwrap()
            .is_some()
        {
            remounted_count += 1;
        }
        assert_eq!(remounted_count, 190);
    }

    #[test]
    fn jfs_rejects_file_extents_with_cleared_allocation_bits() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0xB1; 16]).unwrap();
        let mut file = volume.create(&mut disk, b"/etc/corrupt.bin").unwrap();
        volume
            .write(&mut disk, &mut file, b"allocated data")
            .unwrap();

        let geometry = volume.superblock().geometry;
        let inode_number = 16u64;
        let inode_offset = inode_number * INODE_SIZE as u64;
        let inode_table_block = geometry.inode_table_start + inode_offset / BLOCK_SIZE as u64;
        let inode_offset_in_block = (inode_offset % BLOCK_SIZE as u64) as usize;
        let mut inode_table = [0u8; BLOCK_SIZE];
        disk.read_sectors(8 + inode_table_block * SECTORS_PER_BLOCK, &mut inode_table)
            .unwrap();
        let mut encoded_inode = [0u8; INODE_SIZE];
        encoded_inode.copy_from_slice(
            &inode_table[inode_offset_in_block..inode_offset_in_block + INODE_SIZE],
        );
        let inode = Inode::decode(
            &encoded_inode,
            geometry.data_start,
            geometry.backup_superblock,
        )
        .unwrap();
        let relative = inode.extents[0].physical_start - geometry.data_start;
        let bits_per_block = (BLOCK_SIZE * 8) as u64;
        let bitmap_index = relative / bits_per_block;
        let bit = (relative % bits_per_block) as usize;
        let bitmap_block = geometry.block_bitmap_start + bitmap_index;
        let bitmap_lba = 8 + bitmap_block * SECTORS_PER_BLOCK;
        let mut bitmap = [0u8; BLOCK_SIZE];
        disk.read_sectors(bitmap_lba, &mut bitmap).unwrap();
        bitmap[bit / 8] &= !(1 << (bit % 8));
        disk.write_sectors(bitmap_lba, &bitmap).unwrap();

        drop(file);
        drop(volume);
        assert_eq!(
            Volume::mount(&mut disk, 8, 66_600),
            Err(Error::CorruptMetadata)
        );
    }

    #[test]
    fn jfs_lookup_rejects_duplicate_directory_names() {
        let mut disk = Disk::new(66_600 + 64);
        let mut volume = Volume::format(&mut disk, 8, 66_600, [0xB2; 16]).unwrap();
        let _file = volume.create(&mut disk, b"/etc/duplicate.txt").unwrap();

        let geometry = volume.superblock().geometry;
        let directory_block = geometry.data_start + 4;
        let mut block = [0u8; BLOCK_SIZE];
        disk.read_sectors(8 + directory_block * SECTORS_PER_BLOCK, &mut block)
            .unwrap();

        let mut offset = 0usize;
        let mut source = None;
        while offset < BLOCK_SIZE {
            match parse_directory_record(&block, offset).unwrap() {
                Some(record) => {
                    if record.name == "duplicate.txt" {
                        source = Some((offset, record.record_length as usize));
                    }
                    offset += record.record_length as usize;
                }
                None => break,
            }
        }
        let (source_offset, record_length) = source.unwrap();
        assert!(offset + record_length <= BLOCK_SIZE);
        block.copy_within(source_offset..source_offset + record_length, offset);
        disk.write_sectors(8 + directory_block * SECTORS_PER_BLOCK, &block)
            .unwrap();

        assert_eq!(
            volume.open(&mut disk, b"/etc/duplicate.txt").err(),
            Some(Error::CorruptMetadata)
        );
    }
}
