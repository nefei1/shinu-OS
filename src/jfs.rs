//! JFS (Jidaifs) v1 on-disk format and bounded volume bootstrap.
//!
//! JFS is Shinu's project-specific format. It is not compatible with IBM JFS.
//! The first implementation layer deliberately keeps serialization and geometry
//! independent of the VFS so they can be exercised against memory-backed devices.

use crate::block::{BlockDevice, BlockError, SECTOR_SIZE};

#[path = "jfs/ops.rs"]
mod ops;
#[allow(unused_imports)]
pub use ops::{DirectoryCursor, DirectoryEntryInfo, File, ObjectIdentity};

pub const BLOCK_SIZE: usize = 4096;
pub const SECTORS_PER_BLOCK: u64 = (BLOCK_SIZE / SECTOR_SIZE) as u64;
pub const FORMAT_VERSION: u32 = 1;
pub const MAGIC: &[u8; 8] = b"JIDAIFS1";
pub const INODE_SIZE: usize = 256;
pub const MAX_TRANSACTION_BLOCKS: usize = 32;
pub const MAX_EXTENT_TREE_EXTENTS: usize = 168;
const EXTENT_TREE_HEADER_SIZE: usize = 48;
const EXTENT_TREE_ENTRY_SIZE: usize = 24;
const EXTENT_TREE_MAGIC: &[u8; 4] = b"JEXT";
pub const MIN_JOURNAL_BLOCKS: u64 = 70;
pub const MAX_JOURNAL_BLOCKS: u64 = 256;
pub const ROOT_INODE: u64 = 1;
pub const FEATURE_INCOMPAT_MASK: u64 = 0;

const SUPERBLOCK_CRC_OFFSET: usize = 160;
const JOURNAL_MAGIC: &[u8; 8] = b"JFSJNL01";
const CHECKPOINT_MAGIC: &[u8; 8] = b"JFSCKP01";
const JOURNAL_SLOT_BLOCKS: u64 = (MAX_TRANSACTION_BLOCKS as u64) + 2;
const DESCRIPTOR_CRC_OFFSET: usize = 24 + MAX_TRANSACTION_BLOCKS * 16;
const COMMIT_CRC_OFFSET: usize = 28;
const INODE_MAGIC: &[u8; 4] = b"JINO";
const DIRECTORY_HEADER_SIZE: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Block(BlockError),
    InvalidPartition,
    TooSmall,
    ArithmeticOverflow,
    InvalidSuperblock,
    ConflictingSuperblocks,
    UnsupportedVersion,
    UnsupportedFeature,
    CorruptMetadata,
    ReadOnly,
    FlushUnsupported,
    TransactionTooLarge,
    JournalCorrupt,
    InvalidPath,
    NotFound,
    NotDirectory,
    IsDirectory,
    FileTooLarge,
    InvalidSeek,
    AlreadyExists,
    NoSpace,
    DirectoryNotEmpty,
    TooFragmented,
}

impl From<BlockError> for Error {
    fn from(value: BlockError) -> Self {
        Self::Block(value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Geometry {
    pub total_blocks: u64,
    pub journal_start: u64,
    pub journal_blocks: u64,
    pub inode_bitmap_start: u64,
    pub inode_bitmap_blocks: u64,
    pub block_bitmap_start: u64,
    pub block_bitmap_blocks: u64,
    pub inode_table_start: u64,
    pub inode_table_blocks: u64,
    pub data_start: u64,
    pub data_blocks: u64,
    pub backup_superblock: u64,
    pub inode_count: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Superblock {
    pub uuid: [u8; 16],
    pub clean: bool,
    pub total_blocks: u64,
    pub geometry: Geometry,
    pub journal_head: u64,
    pub journal_tail: u64,
    pub transaction_sequence: u64,
    pub generation: u64,
    pub compatible_features: u64,
    pub read_only_features: u64,
    pub incompatible_features: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VolumeInfo {
    pub partition_start_lba: u64,
    pub total_bytes: u64,
    pub free_blocks_hint: u64,
    pub read_only: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inode {
    pub number: u64,
    pub generation: u64,
    pub kind: u8,
    pub flags: u32,
    pub size: u64,
    pub allocated_blocks: u64,
    pub parent: u64,
    pub extent_count: u16,
    pub extents: [Extent; 4],
    pub extent_tree_root: u64,
    pub extent_tree_height: u8,
    pub extent_tree_nodes: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Extent {
    pub logical_start: u64,
    pub physical_start: u64,
    pub block_count: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DirectoryRecord<'a> {
    pub inode: u64,
    pub generation: u64,
    pub kind: u8,
    pub name: &'a str,
    pub record_length: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MetadataImage<'a> {
    pub target_block: u64,
    pub bytes: &'a [u8; BLOCK_SIZE],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Volume {
    partition_start_lba: u64,
    partition_sectors: u64,
    superblock: Superblock,
    read_only: bool,
    journal_head: u64,
    transaction_sequence: u64,
    checkpoint_generation: u64,
    free_blocks_hint: u64,
}

impl Geometry {
    pub fn calculate(partition_sectors: u64) -> Result<Self, Error> {
        if partition_sectors % SECTORS_PER_BLOCK != 0 {
            return Err(Error::InvalidPartition);
        }
        let total_blocks = partition_sectors / SECTORS_PER_BLOCK;
        // A modest fixed journal keeps boot-time memory and replay work bounded.
        let journal_blocks = (total_blocks / 256).clamp(MIN_JOURNAL_BLOCKS, MAX_JOURNAL_BLOCKS);
        let inode_count = (total_blocks / 16).clamp(128, 65_536);
        let inode_bitmap_blocks = div_ceil(inode_count, (BLOCK_SIZE * 8) as u64)?;
        let inode_table_blocks = div_ceil(
            inode_count
                .checked_mul(INODE_SIZE as u64)
                .ok_or(Error::ArithmeticOverflow)?,
            BLOCK_SIZE as u64,
        )?;
        let mut block_bitmap_blocks = 1u64;
        let mut data_start;
        let mut data_blocks;
        loop {
            let inode_bitmap_start = 1u64
                .checked_add(journal_blocks)
                .ok_or(Error::ArithmeticOverflow)?;
            let block_bitmap_start = inode_bitmap_start
                .checked_add(inode_bitmap_blocks)
                .ok_or(Error::ArithmeticOverflow)?;
            let inode_table_start = block_bitmap_start
                .checked_add(block_bitmap_blocks)
                .ok_or(Error::ArithmeticOverflow)?;
            data_start = inode_table_start
                .checked_add(inode_table_blocks)
                .ok_or(Error::ArithmeticOverflow)?;
            if data_start >= total_blocks.saturating_sub(1) {
                return Err(Error::TooSmall);
            }
            data_blocks = total_blocks - data_start - 1;
            let required = div_ceil(data_blocks, (BLOCK_SIZE * 8) as u64)?;
            if required == block_bitmap_blocks {
                break;
            }
            block_bitmap_blocks = required;
        }
        if total_blocks < MIN_JOURNAL_BLOCKS + 8 || data_blocks < 2 {
            return Err(Error::TooSmall);
        }
        let inode_bitmap_start = 1 + journal_blocks;
        let block_bitmap_start = inode_bitmap_start + inode_bitmap_blocks;
        let inode_table_start = block_bitmap_start + block_bitmap_blocks;
        Ok(Self {
            total_blocks,
            journal_start: 1,
            journal_blocks,
            inode_bitmap_start,
            inode_bitmap_blocks,
            block_bitmap_start,
            block_bitmap_blocks,
            inode_table_start,
            inode_table_blocks,
            data_start,
            data_blocks,
            backup_superblock: total_blocks - 1,
            inode_count,
        })
    }

    pub fn validate(self) -> Result<(), Error> {
        let g = self;
        if g.total_blocks < 2
            || g.backup_superblock != g.total_blocks - 1
            || g.journal_start != 1
            || g.journal_blocks < MIN_JOURNAL_BLOCKS
            || g.journal_blocks > MAX_JOURNAL_BLOCKS
            || g.inode_count < 2
            || g.inode_count > 65_536
            || g.data_blocks < 2
        {
            return Err(Error::InvalidSuperblock);
        }
        let regions = [
            (g.journal_start, g.journal_blocks),
            (g.inode_bitmap_start, g.inode_bitmap_blocks),
            (g.block_bitmap_start, g.block_bitmap_blocks),
            (g.inode_table_start, g.inode_table_blocks),
            (g.data_start, g.data_blocks),
        ];
        let mut previous_end = 1u64;
        for (start, length) in regions {
            let end = start.checked_add(length).ok_or(Error::ArithmeticOverflow)?;
            if length == 0 || start < previous_end || end > g.backup_superblock {
                return Err(Error::InvalidSuperblock);
            }
            previous_end = end;
        }
        if g.data_start.checked_add(g.data_blocks) != Some(g.backup_superblock) {
            return Err(Error::InvalidSuperblock);
        }
        if g.inode_bitmap_blocks < div_ceil(g.inode_count, (BLOCK_SIZE * 8) as u64)?
            || g.inode_table_blocks
                < div_ceil(g.inode_count * INODE_SIZE as u64, BLOCK_SIZE as u64)?
            || g.block_bitmap_blocks < div_ceil(g.data_blocks, (BLOCK_SIZE * 8) as u64)?
        {
            return Err(Error::InvalidSuperblock);
        }
        Ok(())
    }
}

impl Superblock {
    pub fn encode(self) -> Result<[u8; BLOCK_SIZE], Error> {
        self.geometry.validate()?;
        if self.uuid.iter().all(|byte| *byte == 0) {
            return Err(Error::InvalidSuperblock);
        }
        if self.total_blocks != self.geometry.total_blocks
            || self.journal_head >= self.geometry.journal_blocks
            || self.journal_tail >= self.geometry.journal_blocks
        {
            return Err(Error::InvalidSuperblock);
        }
        let mut bytes = [0u8; BLOCK_SIZE];
        bytes[..8].copy_from_slice(MAGIC);
        put_u32(&mut bytes, 8, FORMAT_VERSION);
        put_u32(&mut bytes, 12, BLOCK_SIZE as u32);
        bytes[16..32].copy_from_slice(&self.uuid);
        bytes[32] = u8::from(self.clean);
        put_u64(&mut bytes, 40, self.total_blocks);
        let g = self.geometry;
        for (offset, value) in [
            (48, g.journal_start),
            (56, g.journal_blocks),
            (64, g.inode_bitmap_start),
            (72, g.inode_bitmap_blocks),
            (80, g.block_bitmap_start),
            (88, g.block_bitmap_blocks),
            (96, g.inode_table_start),
            (104, g.inode_table_blocks),
            (112, g.data_start),
            (120, g.data_blocks),
            (128, g.backup_superblock),
            (136, g.inode_count),
            (144, self.journal_head),
            (152, self.journal_tail),
            (168, self.transaction_sequence),
            (176, self.generation),
            (184, self.compatible_features),
            (192, self.read_only_features),
            (200, self.incompatible_features),
        ] {
            put_u64(&mut bytes, offset, value);
        }
        let crc = crc32c(&bytes);
        put_u32(&mut bytes, SUPERBLOCK_CRC_OFFSET, crc);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8; BLOCK_SIZE]) -> Result<Self, Error> {
        if &bytes[..8] != MAGIC {
            return Err(Error::InvalidSuperblock);
        }
        if get_u32(bytes, 8)? != FORMAT_VERSION {
            return Err(Error::UnsupportedVersion);
        }
        if get_u32(bytes, 12)? as usize != BLOCK_SIZE {
            return Err(Error::InvalidSuperblock);
        }
        if bytes[32] > 1
            || bytes[33..40].iter().any(|byte| *byte != 0)
            || bytes[164..168].iter().any(|byte| *byte != 0)
            || bytes[208..].iter().any(|byte| *byte != 0)
        {
            return Err(Error::InvalidSuperblock);
        }
        let stored_crc = get_u32(bytes, SUPERBLOCK_CRC_OFFSET)?;
        let mut checked = *bytes;
        checked[SUPERBLOCK_CRC_OFFSET..SUPERBLOCK_CRC_OFFSET + 4].fill(0);
        if crc32c(&checked) != stored_crc {
            return Err(Error::InvalidSuperblock);
        }
        let g = Geometry {
            total_blocks: get_u64(bytes, 40)?,
            journal_start: get_u64(bytes, 48)?,
            journal_blocks: get_u64(bytes, 56)?,
            inode_bitmap_start: get_u64(bytes, 64)?,
            inode_bitmap_blocks: get_u64(bytes, 72)?,
            block_bitmap_start: get_u64(bytes, 80)?,
            block_bitmap_blocks: get_u64(bytes, 88)?,
            inode_table_start: get_u64(bytes, 96)?,
            inode_table_blocks: get_u64(bytes, 104)?,
            data_start: get_u64(bytes, 112)?,
            data_blocks: get_u64(bytes, 120)?,
            backup_superblock: get_u64(bytes, 128)?,
            inode_count: get_u64(bytes, 136)?,
        };
        g.validate()?;
        let total_blocks = get_u64(bytes, 40)?;
        if total_blocks != g.total_blocks || bytes[16..32].iter().all(|byte| *byte == 0) {
            return Err(Error::InvalidSuperblock);
        }
        let incompatible_features = get_u64(bytes, 200)?;
        if incompatible_features & !FEATURE_INCOMPAT_MASK != 0 {
            return Err(Error::UnsupportedFeature);
        }
        let journal_head = get_u64(bytes, 144)?;
        let journal_tail = get_u64(bytes, 152)?;
        if journal_head >= g.journal_blocks || journal_tail >= g.journal_blocks {
            return Err(Error::InvalidSuperblock);
        }
        Ok(Self {
            uuid: bytes[16..32]
                .try_into()
                .map_err(|_| Error::InvalidSuperblock)?,
            clean: bytes[32] == 1,
            total_blocks,
            geometry: g,
            journal_head,
            journal_tail,
            transaction_sequence: get_u64(bytes, 168)?,
            generation: get_u64(bytes, 176)?,
            compatible_features: get_u64(bytes, 184)?,
            read_only_features: get_u64(bytes, 192)?,
            incompatible_features,
        })
    }
}

impl Inode {
    pub fn encode(self) -> Result<[u8; INODE_SIZE], Error> {
        if self.number == 0
            || self.generation == 0
            || self.generation > u32::MAX as u64
            || self.extent_count as usize > self.extents.len()
            || (self.extent_tree_root == 0) != (self.extent_tree_height == 0)
            || (self.extent_tree_root == 0) != (self.extent_tree_nodes == 0)
            || self.extent_tree_height > 1
            || self.extent_tree_nodes > 1
        {
            return Err(Error::CorruptMetadata);
        }
        let mut bytes = [0u8; INODE_SIZE];
        bytes[..4].copy_from_slice(INODE_MAGIC);
        put_u64(&mut bytes, 8, self.number);
        put_u64(&mut bytes, 16, self.generation);
        bytes[24] = self.kind;
        put_u32(&mut bytes, 28, self.flags);
        put_u64(&mut bytes, 32, self.size);
        put_u64(&mut bytes, 40, self.allocated_blocks);
        put_u64(&mut bytes, 48, self.parent);
        put_u16(&mut bytes, 56, self.extent_count);
        put_u64(&mut bytes, 160, self.extent_tree_root);
        bytes[168] = self.extent_tree_height;
        put_u32(&mut bytes, 172, self.extent_tree_nodes);
        for (i, e) in self.extents.iter().enumerate() {
            let o = 64 + i * 24;
            put_u64(&mut bytes, o, e.logical_start);
            put_u64(&mut bytes, o + 8, e.physical_start);
            put_u32(&mut bytes, o + 16, e.block_count);
        }
        let crc = crc32c(&bytes);
        put_u32(&mut bytes, 252, crc);
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8; INODE_SIZE], data_start: u64, data_end: u64) -> Result<Self, Error> {
        if &bytes[..4] != INODE_MAGIC
            || bytes[25..28].iter().any(|b| *b != 0)
            || bytes[58..64].iter().any(|b| *b != 0)
            || bytes[169..172].iter().any(|b| *b != 0)
            || bytes[176..252].iter().any(|b| *b != 0)
        {
            return Err(Error::CorruptMetadata);
        }
        let stored = get_u32(bytes, 252)?;
        let mut checked = *bytes;
        checked[252..256].fill(0);
        if crc32c(&checked) != stored {
            return Err(Error::CorruptMetadata);
        }
        let count = get_u16(bytes, 56)? as usize;
        if count > 4 {
            return Err(Error::CorruptMetadata);
        }
        let mut extents = [Extent::default(); 4];
        let mut previous_logical_end = 0u64;
        let mut allocated = 0u64;
        for i in 0..count {
            let o = 64 + i * 24;
            let e = Extent {
                logical_start: get_u64(bytes, o)?,
                physical_start: get_u64(bytes, o + 8)?,
                block_count: get_u32(bytes, o + 16)?,
            };
            if bytes[o + 20..o + 24].iter().any(|b| *b != 0)
                || e.block_count == 0
                || e.logical_start != previous_logical_end
                || e.physical_start < data_start
            {
                return Err(Error::CorruptMetadata);
            }
            let physical_end = e
                .physical_start
                .checked_add(u64::from(e.block_count))
                .ok_or(Error::ArithmeticOverflow)?;
            let logical_end = e
                .logical_start
                .checked_add(u64::from(e.block_count))
                .ok_or(Error::ArithmeticOverflow)?;
            if physical_end > data_end {
                return Err(Error::CorruptMetadata);
            }
            for previous in &extents[..i] {
                let previous_end = previous
                    .physical_start
                    .checked_add(u64::from(previous.block_count))
                    .ok_or(Error::ArithmeticOverflow)?;
                if e.physical_start < previous_end && previous.physical_start < physical_end {
                    return Err(Error::CorruptMetadata);
                }
            }
            previous_logical_end = logical_end;
            allocated = allocated
                .checked_add(u64::from(e.block_count))
                .ok_or(Error::ArithmeticOverflow)?;
            extents[i] = e;
        }
        if extents[count..].iter().any(|e| *e != Extent::default()) {
            return Err(Error::CorruptMetadata);
        }
        let extent_tree_root = get_u64(bytes, 160)?;
        let extent_tree_height = bytes[168];
        let extent_tree_nodes = get_u32(bytes, 172)?;
        let number = get_u64(bytes, 8)?;
        let generation = get_u64(bytes, 16)?;
        let size = get_u64(bytes, 32)?;
        let allocated_blocks = get_u64(bytes, 40)?;
        if number == 0
            || generation == 0
            || generation > u32::MAX as u64
            || get_u64(bytes, 48)? == 0
            || !matches!(bytes[24], 1 | 2)
            || allocated > allocated_blocks
            || (extent_tree_root == 0 && allocated != allocated_blocks)
            || (extent_tree_root == 0) != (extent_tree_height == 0)
            || (extent_tree_root == 0) != (extent_tree_nodes == 0)
            || extent_tree_height > 1
            || extent_tree_nodes > 1
            || (extent_tree_root != 0
                && (extent_tree_root < data_start || extent_tree_root >= data_end))
            || size
                > allocated_blocks
                    .checked_mul(BLOCK_SIZE as u64)
                    .ok_or(Error::ArithmeticOverflow)?
        {
            return Err(Error::CorruptMetadata);
        }
        Ok(Self {
            number,
            generation,
            kind: bytes[24],
            flags: get_u32(bytes, 28)?,
            size,
            allocated_blocks,
            parent: get_u64(bytes, 48)?,
            extent_count: count as u16,
            extents,
            extent_tree_root,
            extent_tree_height,
            extent_tree_nodes,
        })
    }
}

pub fn parse_directory_record(
    block: &[u8; BLOCK_SIZE],
    offset: usize,
) -> Result<Option<DirectoryRecord<'_>>, Error> {
    if offset >= BLOCK_SIZE || offset % 8 != 0 || BLOCK_SIZE - offset < DIRECTORY_HEADER_SIZE {
        return Err(Error::CorruptMetadata);
    }
    let record_len = get_u16(block, offset + 13)? as usize;
    if record_len == 0 {
        if block[offset..].iter().any(|byte| *byte != 0) {
            return Err(Error::CorruptMetadata);
        }
        return Ok(None);
    }
    let name_len = block[offset + 15] as usize;
    if record_len < DIRECTORY_HEADER_SIZE
        || record_len % 8 != 0
        || offset
            .checked_add(record_len)
            .filter(|end| *end <= BLOCK_SIZE)
            .is_none()
        || name_len == 0
        || name_len > 255
        || DIRECTORY_HEADER_SIZE + name_len > record_len
    {
        return Err(Error::CorruptMetadata);
    }
    if get_u64(block, offset)? == 0
        || get_u32(block, offset + 8)? == 0
        || !matches!(block[offset + 12], 1 | 2)
    {
        return Err(Error::CorruptMetadata);
    }
    let name_bytes =
        &block[offset + DIRECTORY_HEADER_SIZE..offset + DIRECTORY_HEADER_SIZE + name_len];
    let name = core::str::from_utf8(name_bytes).map_err(|_| Error::CorruptMetadata)?;
    if name.as_bytes().contains(&b'/')
        || name.as_bytes().contains(&0)
        || name == "."
        || name == ".."
    {
        return Err(Error::CorruptMetadata);
    }
    let padding_start = offset + DIRECTORY_HEADER_SIZE + name_len;
    let padding_end = offset + record_len;
    if block[padding_start..padding_end]
        .iter()
        .any(|byte| *byte != 0)
    {
        return Err(Error::CorruptMetadata);
    }
    Ok(Some(DirectoryRecord {
        inode: get_u64(block, offset)?,
        generation: get_u32(block, offset + 8)? as u64,
        kind: block[offset + 12],
        name,
        record_length: record_len as u16,
    }))
}

impl Volume {
    pub fn format<B: BlockDevice>(
        device: &mut B,
        partition_start_lba: u64,
        partition_sectors: u64,
        uuid: [u8; 16],
    ) -> Result<Self, Error> {
        let info = device.info()?;
        let end = partition_start_lba
            .checked_add(partition_sectors)
            .ok_or(Error::ArithmeticOverflow)?;
        if partition_start_lba == 0 || partition_sectors == 0 || end > info.capacity_sectors {
            return Err(Error::InvalidPartition);
        }
        if info.device_read_only {
            return Err(Error::ReadOnly);
        }
        if !info.flush_supported {
            return Err(Error::FlushUnsupported);
        }
        let geometry = Geometry::calculate(partition_sectors)?;
        let superblock = Superblock {
            uuid,
            clean: true,
            total_blocks: geometry.total_blocks,
            geometry,
            journal_head: 0,
            journal_tail: 0,
            transaction_sequence: 0,
            generation: 1,
            compatible_features: 0,
            read_only_features: 0,
            incompatible_features: 0,
        };
        let encoded = superblock.encode()?;
        // Initialize only metadata and the initial directory blocks. Batch
        // sector writes instead of issuing two VirtIO requests for every block.
        let zero_end = geometry
            .data_start
            .checked_add(15)
            .ok_or(Error::ArithmeticOverflow)?;
        zero_blocks(
            device,
            partition_start_lba,
            partition_sectors,
            1,
            zero_end.checked_sub(1).ok_or(Error::ArithmeticOverflow)?,
        )?;
        // Reserve inode zero and allocate the root plus the initial system directory tree.
        let mut inode_bitmap = [0u8; BLOCK_SIZE];
        for inode in 0..=15usize {
            inode_bitmap[inode / 8] |= 1 << (inode % 8);
        }
        write_block(
            device,
            partition_start_lba,
            geometry.inode_bitmap_start,
            &inode_bitmap,
        )?;
        let mut block_bitmap = [0u8; BLOCK_SIZE];
        for block in 0..15usize {
            block_bitmap[block / 8] |= 1 << (block % 8);
        }
        write_block(
            device,
            partition_start_lba,
            geometry.block_bitmap_start,
            &block_bitmap,
        )?;

        let directories: [(&str, u64, u64); 14] = [
            ("bin", 2, ROOT_INODE),
            ("boot", 3, ROOT_INODE),
            ("dev", 4, ROOT_INODE),
            ("etc", 5, ROOT_INODE),
            ("home", 6, ROOT_INODE),
            ("lib", 7, ROOT_INODE),
            ("mnt", 8, ROOT_INODE),
            ("proc", 9, ROOT_INODE),
            ("sys", 10, ROOT_INODE),
            ("tmp", 11, ROOT_INODE),
            ("usr", 12, ROOT_INODE),
            ("var", 13, ROOT_INODE),
            ("bin", 14, 12),
            ("lib", 15, 12),
        ];
        let mut root_dir = [0u8; BLOCK_SIZE];
        let mut root_offset = 0usize;
        for (name, inode, _) in directories.iter().take(12) {
            root_offset = append_directory_record(&mut root_dir, root_offset, *inode, 1, 2, name)?;
        }
        let mut usr_dir = [0u8; BLOCK_SIZE];
        let mut usr_offset = 0usize;
        for (name, inode, _) in directories.iter().skip(12) {
            usr_offset = append_directory_record(&mut usr_dir, usr_offset, *inode, 1, 2, name)?;
        }
        write_block(device, partition_start_lba, geometry.data_start, &root_dir)?;
        write_block(
            device,
            partition_start_lba,
            geometry.data_start + 11,
            &usr_dir,
        )?;

        let mut inode_blocks = [[0u8; BLOCK_SIZE]; 1];
        let root = make_directory_inode(ROOT_INODE, ROOT_INODE, geometry.data_start).encode()?;
        inode_blocks[0][INODE_SIZE..INODE_SIZE * 2].copy_from_slice(&root);
        for (name, inode, parent) in directories {
            let data_block = geometry.data_start + inode - 1;
            let encoded = make_directory_inode(inode, parent, data_block).encode()?;
            let byte_offset = usize::try_from(inode)
                .map_err(|_| Error::ArithmeticOverflow)?
                .checked_mul(INODE_SIZE)
                .ok_or(Error::ArithmeticOverflow)?;
            let table_block = byte_offset / BLOCK_SIZE;
            let within = byte_offset % BLOCK_SIZE;
            if table_block == 0 {
                inode_blocks[0][within..within + INODE_SIZE].copy_from_slice(&encoded);
            } else {
                let mut table = [0u8; BLOCK_SIZE];
                read_block(
                    device,
                    partition_start_lba,
                    geometry.inode_table_start + table_block as u64,
                    &mut table,
                )?;
                table[within..within + INODE_SIZE].copy_from_slice(&encoded);
                write_block(
                    device,
                    partition_start_lba,
                    geometry.inode_table_start + table_block as u64,
                    &table,
                )?;
            }
            let _ = name;
        }
        write_block(
            device,
            partition_start_lba,
            geometry.inode_table_start,
            &inode_blocks[0],
        )?;
        let checkpoint = encode_checkpoint(1, 0)?;
        write_block(
            device,
            partition_start_lba,
            geometry.journal_start,
            &checkpoint,
        )?;
        write_block(
            device,
            partition_start_lba,
            geometry.journal_start + 1,
            &checkpoint,
        )?;
        write_block(
            device,
            partition_start_lba,
            geometry.backup_superblock,
            &encoded,
        )?;
        device.flush()?;
        write_block(device, partition_start_lba, 0, &encoded)?;
        device.flush()?;
        Self::mount(device, partition_start_lba, partition_sectors)
    }

    pub fn mount<B: BlockDevice>(
        device: &mut B,
        partition_start_lba: u64,
        partition_sectors: u64,
    ) -> Result<Self, Error> {
        let info = device.info()?;
        let end = partition_start_lba
            .checked_add(partition_sectors)
            .ok_or(Error::ArithmeticOverflow)?;
        if partition_start_lba == 0
            || partition_sectors == 0
            || end > info.capacity_sectors
            || partition_sectors % SECTORS_PER_BLOCK != 0
        {
            return Err(Error::InvalidPartition);
        }
        let total_blocks = partition_sectors / SECTORS_PER_BLOCK;
        if total_blocks < 2 {
            return Err(Error::TooSmall);
        }
        let mut primary_bytes = [0u8; BLOCK_SIZE];
        let mut backup_bytes = [0u8; BLOCK_SIZE];
        read_block(device, partition_start_lba, 0, &mut primary_bytes)?;
        read_block(
            device,
            partition_start_lba,
            total_blocks - 1,
            &mut backup_bytes,
        )?;
        let primary = Superblock::decode(&primary_bytes);
        let backup = Superblock::decode(&backup_bytes);
        let mut superblock = match (primary, backup) {
            (Err(Error::UnsupportedVersion), _) | (_, Err(Error::UnsupportedVersion)) => {
                return Err(Error::UnsupportedVersion);
            }
            (Err(Error::UnsupportedFeature), _) | (_, Err(Error::UnsupportedFeature)) => {
                return Err(Error::UnsupportedFeature);
            }
            (Ok(a), Ok(b)) if a == b => a,
            (Ok(_), Ok(_)) => return Err(Error::ConflictingSuperblocks),
            (Ok(a), Err(_)) => a,
            (Err(_), Ok(b)) => b,
            _ => return Err(Error::InvalidSuperblock),
        };
        if superblock.total_blocks != total_blocks {
            return Err(Error::InvalidSuperblock);
        }
        let (mut checkpoint_generation, mut journal_head) =
            load_checkpoint(device, partition_start_lba, superblock.geometry)?;
        let mut transaction_sequence = checkpoint_generation;
        recover_journal(
            device,
            partition_start_lba,
            superblock.geometry,
            &mut checkpoint_generation,
            &mut journal_head,
            &mut transaction_sequence,
            info.device_read_only,
            info.flush_supported,
        )?;
        superblock.transaction_sequence = transaction_sequence;
        superblock.journal_head = journal_head;
        let free_blocks_hint = count_free_blocks(device, partition_start_lba, superblock.geometry)?;
        let read_only =
            info.device_read_only || !info.flush_supported || superblock.read_only_features != 0;
        if !superblock.clean {
            return Err(Error::JournalCorrupt);
        } // Recovery is fail-closed until replay completes.
        let mut inode_bitmap = [0u8; BLOCK_SIZE];
        read_block(
            device,
            partition_start_lba,
            superblock.geometry.inode_bitmap_start,
            &mut inode_bitmap,
        )?;
        if inode_bitmap[0] & 0b10 == 0 {
            return Err(Error::CorruptMetadata);
        }
        let root_byte_offset = usize::try_from(ROOT_INODE)
            .map_err(|_| Error::ArithmeticOverflow)?
            .checked_mul(INODE_SIZE)
            .ok_or(Error::ArithmeticOverflow)?;
        let root_table_block = (root_byte_offset / BLOCK_SIZE) as u64;
        let root_within_block = root_byte_offset % BLOCK_SIZE;
        let mut inode_block = [0u8; BLOCK_SIZE];
        read_block(
            device,
            partition_start_lba,
            superblock
                .geometry
                .inode_table_start
                .checked_add(root_table_block)
                .ok_or(Error::ArithmeticOverflow)?,
            &mut inode_block,
        )?;
        let mut inode_bytes = [0u8; INODE_SIZE];
        inode_bytes
            .copy_from_slice(&inode_block[root_within_block..root_within_block + INODE_SIZE]);
        let root = Inode::decode(
            &inode_bytes,
            superblock.geometry.data_start,
            superblock.geometry.backup_superblock,
        )?;
        if root.number != ROOT_INODE || root.kind != 2 || root.parent != ROOT_INODE {
            return Err(Error::CorruptMetadata);
        }
        let volume = Self {
            partition_start_lba,
            partition_sectors,
            superblock,
            read_only,
            journal_head,
            transaction_sequence,
            checkpoint_generation,
            free_blocks_hint,
        };
        volume.validate_allocated_extents(device)?;
        Ok(volume)
    }

    pub const fn info(&self) -> VolumeInfo {
        VolumeInfo {
            partition_start_lba: self.partition_start_lba,
            total_bytes: self.partition_sectors.saturating_mul(SECTOR_SIZE as u64),
            free_blocks_hint: self.free_blocks_hint,
            read_only: self.read_only,
        }
    }

    pub const fn superblock(&self) -> Superblock {
        self.superblock
    }

    /// Returns whether a failed metadata commit has poisoned this mounted view.
    pub const fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Commits metadata after-images after a caller has completed its data writes.
    /// The initial flush is the data-before-metadata durability barrier.
    pub fn commit_metadata<B: BlockDevice>(
        &mut self,
        device: &mut B,
        images: &[MetadataImage<'_>],
    ) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        if images.is_empty() || images.len() > MAX_TRANSACTION_BLOCKS {
            return Err(Error::TransactionTooLarge);
        }
        let g = self.superblock.geometry;
        let slots = (g.journal_blocks - 2) / JOURNAL_SLOT_BLOCKS;
        if slots == 0 || self.journal_head >= slots {
            self.read_only = true;
            return Err(Error::JournalCorrupt);
        }
        for (i, image) in images.iter().enumerate() {
            if image.target_block == 0
                || image.target_block >= g.backup_superblock
                || (image.target_block >= g.journal_start
                    && image.target_block < g.journal_start + g.journal_blocks)
                || images[..i]
                    .iter()
                    .any(|other| other.target_block == image.target_block)
            {
                return Err(Error::CorruptMetadata);
            }
        }
        let slot_start = g.journal_start + 2 + self.journal_head * JOURNAL_SLOT_BLOCKS;
        let commit_lba = slot_start + JOURNAL_SLOT_BLOCKS - 1;
        let sequence = self
            .transaction_sequence
            .checked_add(1)
            .ok_or(Error::ArithmeticOverflow)?;
        let mut descriptor = [0u8; BLOCK_SIZE];
        descriptor[..8].copy_from_slice(JOURNAL_MAGIC);
        put_u64(&mut descriptor, 8, sequence);
        put_u32(&mut descriptor, 16, images.len() as u32);
        for (i, image) in images.iter().enumerate() {
            let o = 24 + i * 16;
            put_u64(&mut descriptor, o, image.target_block);
            put_u32(&mut descriptor, o + 8, crc32c(image.bytes));
        }
        let descriptor_crc_value = crc32c(&descriptor);
        put_u32(&mut descriptor, DESCRIPTOR_CRC_OFFSET, descriptor_crc_value);
        let descriptor_crc = get_u32(&descriptor, DESCRIPTOR_CRC_OFFSET)?;
        let mut commit = [0u8; BLOCK_SIZE];
        commit[..8].copy_from_slice(b"JFSCMT01");
        put_u64(&mut commit, 8, sequence);
        put_u32(&mut commit, 16, images.len() as u32);
        put_u32(&mut commit, 24, descriptor_crc);
        let commit_crc = crc32c(&commit);
        put_u32(&mut commit, COMMIT_CRC_OFFSET, commit_crc);
        let result = (|| {
            device.flush().map_err(Error::Block)?;
            write_block(device, self.partition_start_lba, slot_start, &descriptor)?;
            for (i, image) in images.iter().enumerate() {
                write_block(
                    device,
                    self.partition_start_lba,
                    slot_start + 1 + i as u64,
                    image.bytes,
                )?;
            }
            device.flush().map_err(Error::Block)?;
            write_block(device, self.partition_start_lba, commit_lba, &commit)?;
            device.flush().map_err(Error::Block)?;
            for image in images {
                write_block(
                    device,
                    self.partition_start_lba,
                    image.target_block,
                    image.bytes,
                )?;
            }
            device.flush().map_err(Error::Block)?;
            write_block(
                device,
                self.partition_start_lba,
                commit_lba,
                &[0u8; BLOCK_SIZE],
            )?;
            device.flush().map_err(Error::Block)?;
            let next = (self.journal_head + 1) % slots;
            persist_checkpoint(device, self.partition_start_lba, g, sequence, next)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.journal_head = (self.journal_head + 1) % slots;
                self.transaction_sequence = sequence;
                self.checkpoint_generation = sequence;
                self.superblock.transaction_sequence = sequence;
                self.superblock.journal_head = self.journal_head;
                Ok(())
            }
            Err(error) => {
                self.read_only = true;
                Err(error)
            }
        }
    }
}

fn encode_checkpoint(generation: u64, head: u64) -> Result<[u8; BLOCK_SIZE], Error> {
    let mut b = [0u8; BLOCK_SIZE];
    b[..8].copy_from_slice(CHECKPOINT_MAGIC);
    put_u64(&mut b, 8, generation);
    put_u64(&mut b, 16, head);
    let crc = crc32c(&b);
    put_u32(&mut b, 24, crc);
    Ok(b)
}
fn decode_checkpoint(b: &[u8; BLOCK_SIZE], slots: u64) -> Result<(u64, u64), Error> {
    if &b[..8] != CHECKPOINT_MAGIC || b[28..].iter().any(|v| *v != 0) {
        return Err(Error::JournalCorrupt);
    }
    let stored = get_u32(b, 24)?;
    let mut copy = *b;
    copy[24..28].fill(0);
    if crc32c(&copy) != stored {
        return Err(Error::JournalCorrupt);
    }
    let generation = get_u64(b, 8)?;
    let head = get_u64(b, 16)?;
    if generation == 0 || head >= slots {
        return Err(Error::JournalCorrupt);
    }
    Ok((generation, head))
}

fn count_free_blocks<B: BlockDevice>(
    device: &mut B,
    partition_start_lba: u64,
    geometry: Geometry,
) -> Result<u64, Error> {
    let bits_per_block = (BLOCK_SIZE * 8) as u64;
    let mut free = 0u64;
    for bitmap_index in 0..geometry.block_bitmap_blocks {
        let mut bitmap = [0u8; BLOCK_SIZE];
        read_block(
            device,
            partition_start_lba,
            geometry.block_bitmap_start + bitmap_index,
            &mut bitmap,
        )?;
        let first = bitmap_index * bits_per_block;
        let valid = geometry
            .data_blocks
            .saturating_sub(first)
            .min(bits_per_block) as usize;
        for bit in 0..valid {
            if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                free = free.checked_add(1).ok_or(Error::ArithmeticOverflow)?;
            }
        }
        for bit in valid..bits_per_block as usize {
            if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
                return Err(Error::CorruptMetadata);
            }
        }
    }
    Ok(free)
}

fn load_checkpoint<B: BlockDevice>(
    device: &mut B,
    start: u64,
    g: Geometry,
) -> Result<(u64, u64), Error> {
    let slots = (g.journal_blocks - 2) / JOURNAL_SLOT_BLOCKS;
    if slots == 0 {
        return Err(Error::InvalidSuperblock);
    }
    let mut a = [0u8; BLOCK_SIZE];
    let mut b = [0u8; BLOCK_SIZE];
    read_block(device, start, g.journal_start, &mut a)?;
    read_block(device, start, g.journal_start + 1, &mut b)?;
    match (decode_checkpoint(&a, slots), decode_checkpoint(&b, slots)) {
        (Ok(x), Ok(y)) if x == y => Ok(x),
        (Ok(x), Ok(y)) if x.0 > y.0 => Ok(x),
        (Ok(x), Ok(y)) if y.0 > x.0 => Ok(y),
        (Ok(_), Ok(_)) => Err(Error::JournalCorrupt),
        (Ok(x), Err(_)) => Ok(x),
        (Err(_), Ok(y)) => Ok(y),
        _ => Err(Error::JournalCorrupt),
    }
}

fn persist_checkpoint<B: BlockDevice>(
    device: &mut B,
    start: u64,
    g: Geometry,
    generation: u64,
    head: u64,
) -> Result<(), Error> {
    let bytes = encode_checkpoint(generation, head)?;
    write_block(device, start, g.journal_start, &bytes)?;
    device.flush().map_err(Error::Block)?;
    write_block(device, start, g.journal_start + 1, &bytes)?;
    device.flush().map_err(Error::Block)?;
    Ok(())
}
fn recover_journal<B: BlockDevice>(
    device: &mut B,
    start: u64,
    g: Geometry,
    checkpoint_generation: &mut u64,
    head: &mut u64,
    sequence: &mut u64,
    device_read_only: bool,
    flush_supported: bool,
) -> Result<(), Error> {
    let slots = (g.journal_blocks - 2) / JOURNAL_SLOT_BLOCKS;
    let mut found: Option<(u64, u64, usize, u32)> = None;
    for slot in 0..slots {
        let at = g.journal_start + 2 + slot * JOURNAL_SLOT_BLOCKS;
        let mut commit = [0u8; BLOCK_SIZE];
        read_block(device, start, at + JOURNAL_SLOT_BLOCKS - 1, &mut commit)?;
        if commit.iter().all(|v| *v == 0) {
            continue;
        }
        if &commit[..8] != b"JFSCMT01"
            || commit[20..24].iter().any(|v| *v != 0)
            || commit[32..].iter().any(|v| *v != 0)
        {
            return Err(Error::JournalCorrupt);
        }
        let stored = get_u32(&commit, COMMIT_CRC_OFFSET)?;
        let mut checked = commit;
        checked[COMMIT_CRC_OFFSET..COMMIT_CRC_OFFSET + 4].fill(0);
        if crc32c(&checked) != stored {
            return Err(Error::JournalCorrupt);
        }
        let seq = get_u64(&commit, 8)?;
        let count = get_u32(&commit, 16)? as usize;
        let descriptor_crc = get_u32(&commit, 24)?;
        if count == 0 || count > MAX_TRANSACTION_BLOCKS || found.is_some() {
            return Err(Error::JournalCorrupt);
        }
        found = Some((slot, seq, count, descriptor_crc));
    }
    let Some((slot, seq, count, expected_crc)) = found else {
        return Ok(());
    };
    if slot != *head
        || seq
            != checkpoint_generation
                .checked_add(1)
                .ok_or(Error::ArithmeticOverflow)?
    {
        return Err(Error::JournalCorrupt);
    }
    let at = g.journal_start + 2 + slot * JOURNAL_SLOT_BLOCKS;
    let mut descriptor = [0u8; BLOCK_SIZE];
    read_block(device, start, at, &mut descriptor)?;
    if &descriptor[..8] != JOURNAL_MAGIC
        || get_u64(&descriptor, 8)? != seq
        || get_u32(&descriptor, 16)? as usize != count
        || descriptor[20..24].iter().any(|v| *v != 0)
        || descriptor[DESCRIPTOR_CRC_OFFSET + 4..]
            .iter()
            .any(|v| *v != 0)
    {
        return Err(Error::JournalCorrupt);
    }
    let stored = get_u32(&descriptor, DESCRIPTOR_CRC_OFFSET)?;
    let mut checked = descriptor;
    checked[DESCRIPTOR_CRC_OFFSET..DESCRIPTOR_CRC_OFFSET + 4].fill(0);
    if stored != expected_crc
        || crc32c(&checked) != stored
        || descriptor[24 + count * 16..DESCRIPTOR_CRC_OFFSET]
            .iter()
            .any(|v| *v != 0)
    {
        return Err(Error::JournalCorrupt);
    }
    for i in 0..count {
        let o = 24 + i * 16;
        let target = get_u64(&descriptor, o)?;
        if target == 0
            || target >= g.backup_superblock
            || (target >= g.journal_start && target < g.journal_start + g.journal_blocks)
            || descriptor[o + 12..o + 16].iter().any(|v| *v != 0)
        {
            return Err(Error::JournalCorrupt);
        }
        for j in 0..i {
            if get_u64(&descriptor, 24 + j * 16)? == target {
                return Err(Error::JournalCorrupt);
            }
        }
        let mut image = [0u8; BLOCK_SIZE];
        read_block(device, start, at + 1 + i as u64, &mut image)?;
        if crc32c(&image) != get_u32(&descriptor, o + 8)? {
            return Err(Error::JournalCorrupt);
        }
    }
    if !flush_supported {
        return Err(Error::FlushUnsupported);
    }
    if device_read_only {
        return Err(Error::ReadOnly);
    }
    for i in 0..count {
        let target = get_u64(&descriptor, 24 + i * 16)?;
        let mut image = [0u8; BLOCK_SIZE];
        read_block(device, start, at + 1 + i as u64, &mut image)?;
        write_block(device, start, target, &image)?;
    }
    device.flush().map_err(Error::Block)?;
    write_block(
        device,
        start,
        at + JOURNAL_SLOT_BLOCKS - 1,
        &[0u8; BLOCK_SIZE],
    )?;
    device.flush().map_err(Error::Block)?;
    let next = (slot + 1) % slots;
    persist_checkpoint(device, start, g, seq, next)?;
    *checkpoint_generation = seq;
    *head = next;
    *sequence = seq;
    Ok(())
}

fn make_directory_inode(number: u64, parent: u64, data_block: u64) -> Inode {
    Inode {
        number,
        generation: 1,
        kind: 2,
        flags: 0,
        size: BLOCK_SIZE as u64,
        allocated_blocks: 1,
        parent,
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
}

fn append_directory_record(
    block: &mut [u8; BLOCK_SIZE],
    offset: usize,
    inode: u64,
    generation: u64,
    kind: u8,
    name: &str,
) -> Result<usize, Error> {
    let name_bytes = name.as_bytes();
    if name_bytes.is_empty()
        || name_bytes.len() > 255
        || name_bytes.contains(&b'/')
        || name_bytes.contains(&0)
    {
        return Err(Error::CorruptMetadata);
    }
    let raw = DIRECTORY_HEADER_SIZE
        .checked_add(name_bytes.len())
        .ok_or(Error::ArithmeticOverflow)?;
    let record_len = (raw + 7) & !7;
    let end = offset
        .checked_add(record_len)
        .ok_or(Error::ArithmeticOverflow)?;
    if end > BLOCK_SIZE || record_len > u16::MAX as usize {
        return Err(Error::TooSmall);
    }
    put_u64(block, offset, inode);
    put_u32(
        block,
        offset + 8,
        u32::try_from(generation).map_err(|_| Error::CorruptMetadata)?,
    );
    block[offset + 12] = kind;
    put_u16(block, offset + 13, record_len as u16);
    block[offset + 15] = name_bytes.len() as u8;
    block[offset + 16..offset + 16 + name_bytes.len()].copy_from_slice(name_bytes);
    Ok(end)
}

fn write_block<B: BlockDevice>(
    device: &mut B,
    partition_start: u64,
    block: u64,
    bytes: &[u8; BLOCK_SIZE],
) -> Result<(), Error> {
    let lba = partition_start
        .checked_add(
            block
                .checked_mul(SECTORS_PER_BLOCK)
                .ok_or(Error::ArithmeticOverflow)?,
        )
        .ok_or(Error::ArithmeticOverflow)?;
    device.write_sectors(lba, bytes).map_err(Error::Block)
}
fn zero_blocks<B: BlockDevice>(
    device: &mut B,
    partition_start: u64,
    partition_sectors: u64,
    first_block: u64,
    block_count: u64,
) -> Result<(), Error> {
    if partition_sectors == 0 || partition_sectors % SECTORS_PER_BLOCK != 0 {
        return Err(Error::InvalidPartition);
    }
    let total_blocks = partition_sectors / SECTORS_PER_BLOCK;
    let backup_superblock = total_blocks.checked_sub(1).ok_or(Error::InvalidPartition)?;
    let end_block = first_block
        .checked_add(block_count)
        .ok_or(Error::ArithmeticOverflow)?;
    if block_count == 0 || end_block > backup_superblock {
        return Err(Error::InvalidPartition);
    }
    let first_sector = first_block
        .checked_mul(SECTORS_PER_BLOCK)
        .ok_or(Error::ArithmeticOverflow)?;
    let sector_count = block_count
        .checked_mul(SECTORS_PER_BLOCK)
        .ok_or(Error::ArithmeticOverflow)?;
    let start_lba = partition_start
        .checked_add(first_sector)
        .ok_or(Error::ArithmeticOverflow)?;
    let end_lba = start_lba
        .checked_add(sector_count)
        .ok_or(Error::ArithmeticOverflow)?;
    let partition_end = partition_start
        .checked_add(partition_sectors)
        .ok_or(Error::ArithmeticOverflow)?;
    let backup_lba = partition_end
        .checked_sub(SECTORS_PER_BLOCK)
        .ok_or(Error::InvalidPartition)?;
    if end_lba > backup_lba {
        return Err(Error::InvalidPartition);
    }

    // The block driver bounds one request to seven sectors. Zeroing a long
    // contiguous metadata range in those chunks avoids two requests per block.
    let zero = [0u8; SECTOR_SIZE * 7];
    let mut completed = 0u64;
    while completed < sector_count {
        let count = (sector_count - completed).min(7) as usize;
        let lba = start_lba
            .checked_add(completed)
            .ok_or(Error::ArithmeticOverflow)?;
        device
            .write_sectors(lba, &zero[..count * SECTOR_SIZE])
            .map_err(Error::Block)?;
        completed += count as u64;
    }
    Ok(())
}

fn read_block<B: BlockDevice>(
    device: &mut B,
    partition_start: u64,
    block: u64,
    bytes: &mut [u8; BLOCK_SIZE],
) -> Result<(), Error> {
    let lba = partition_start
        .checked_add(
            block
                .checked_mul(SECTORS_PER_BLOCK)
                .ok_or(Error::ArithmeticOverflow)?,
        )
        .ok_or(Error::ArithmeticOverflow)?;
    device.read_sectors(lba, bytes).map_err(Error::Block)
}
fn div_ceil(value: u64, divisor: u64) -> Result<u64, Error> {
    value
        .checked_add(divisor - 1)
        .ok_or(Error::ArithmeticOverflow)
        .map(|v| v / divisor)
}
fn put_u16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put_u32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put_u64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}
fn get_u16(b: &[u8], o: usize) -> Result<u16, Error> {
    Ok(u16::from_le_bytes(
        b.get(o..o + 2)
            .ok_or(Error::CorruptMetadata)?
            .try_into()
            .map_err(|_| Error::CorruptMetadata)?,
    ))
}
fn get_u32(b: &[u8], o: usize) -> Result<u32, Error> {
    Ok(u32::from_le_bytes(
        b.get(o..o + 4)
            .ok_or(Error::CorruptMetadata)?
            .try_into()
            .map_err(|_| Error::CorruptMetadata)?,
    ))
}
fn get_u64(b: &[u8], o: usize) -> Result<u64, Error> {
    Ok(u64::from_le_bytes(
        b.get(o..o + 8)
            .ok_or(Error::CorruptMetadata)?
            .try_into()
            .map_err(|_| Error::CorruptMetadata)?,
    ))
}

/// Castagnoli CRC used by the JFS v1 disk format.
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0x82F6_3B78 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}
