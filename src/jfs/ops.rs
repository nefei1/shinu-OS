use alloc::{string::String, vec::Vec};

use super::*;

const DIRECTORY_ATTRIBUTE: u8 = 0x10;
const ARCHIVE_ATTRIBUTE: u8 = 0x20;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObjectIdentity {
    pub filesystem_uuid: [u8; 16],
    pub inode: u64,
    pub generation: u64,
}

pub struct File {
    inode: u64,
    generation: u64,
    position: u64,
    size: u64,
}

impl File {
    pub const fn size(&self, inode: &Inode) -> u64 { inode.size }
    pub const fn position(&self) -> u64 { self.position }
    pub fn rewind(&mut self) { self.position = 0; }
}

pub struct DirectoryCursor {
    inode: u64,
    generation: u64,
    offset: u64,
}

impl DirectoryCursor {
    pub const fn directory_identity(&self) -> (u64, u64) { (self.inode, self.generation) }
    pub fn rewind(&mut self) { self.offset = 0; }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryEntryInfo {
    pub name: String,
    pub short_name: [u8; 11],
    pub attributes: u8,
    pub size: u32,
}

impl DirectoryEntryInfo {
    pub const fn is_directory(&self) -> bool { self.attributes & DIRECTORY_ATTRIBUTE != 0 }
}

impl Volume {
    fn read_inode<B: BlockDevice>(&self, device: &mut B, number: u64) -> Result<Inode, Error> {
        let g = self.superblock.geometry;
        if number == 0 || number >= g.inode_count { return Err(Error::CorruptMetadata); }
        let bits_per_block = (BLOCK_SIZE * 8) as u64;
        let bitmap_block = number / bits_per_block;
        let bit = (number % bits_per_block) as usize;
        let mut bitmap = [0u8; BLOCK_SIZE];
        read_block(device, self.partition_start_lba, g.inode_bitmap_start + bitmap_block, &mut bitmap)?;
        if bitmap[bit / 8] & (1 << (bit % 8)) == 0 { return Err(Error::NotFound); }

        let byte_offset = number.checked_mul(INODE_SIZE as u64).ok_or(Error::ArithmeticOverflow)?;
        let table_block = byte_offset / BLOCK_SIZE as u64;
        let within = (byte_offset % BLOCK_SIZE as u64) as usize;
        let mut table = [0u8; BLOCK_SIZE];
        read_block(device, self.partition_start_lba, g.inode_table_start + table_block, &mut table)?;
        let mut encoded = [0u8; INODE_SIZE];
        encoded.copy_from_slice(&table[within..within + INODE_SIZE]);
        let inode = Inode::decode(&encoded, g.data_start, g.backup_superblock)?;
        if inode.number != number { return Err(Error::CorruptMetadata); }
        Ok(inode)
    }

    fn read_data_block<B: BlockDevice>(
        &self, device: &mut B, inode: &Inode, logical_block: u64,
        output: &mut [u8; BLOCK_SIZE],
    ) -> Result<(), Error> {
        for extent in &inode.extents[..inode.extent_count as usize] {
            let end = extent.logical_start.checked_add(u64::from(extent.block_count)).ok_or(Error::ArithmeticOverflow)?;
            if logical_block >= extent.logical_start && logical_block < end {
                let physical = extent.physical_start.checked_add(logical_block - extent.logical_start).ok_or(Error::ArithmeticOverflow)?;
                return read_block(device, self.partition_start_lba, physical, output);
            }
        }
        Err(Error::CorruptMetadata)
    }

    fn lookup_child<B: BlockDevice>(
        &self, device: &mut B, parent: &Inode, name: &str,
    ) -> Result<Inode, Error> {
        if parent.kind != 2 { return Err(Error::NotDirectory); }
        let block_count = div_ceil(parent.size, BLOCK_SIZE as u64)?;
        for logical in 0..block_count {
            let mut block = [0u8; BLOCK_SIZE];
            self.read_data_block(device, parent, logical, &mut block)?;
            let mut offset = 0usize;
            while offset + DIRECTORY_HEADER_SIZE <= BLOCK_SIZE {
                match parse_directory_record(&block, offset)? {
                    Some(record) => {
                        if record.name == name {
                            let inode = self.read_inode(device, record.inode)?;
                            if inode.generation != record.generation || inode.kind != record.kind {
                                return Err(Error::CorruptMetadata);
                            }
                            return Ok(inode);
                        }
                        offset += record.record_length as usize;
                    }
                    None => break,
                }
            }
        }
        Err(Error::NotFound)
    }

    fn resolve_path<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<Inode, Error> {
        if path.is_empty() || path.len() > 255 || path.contains(&0) {
            return Err(Error::InvalidPath);
        }
        let path = core::str::from_utf8(path).map_err(|_| Error::InvalidPath)?;
        let trailing_separator = path.len() > 1 && path.ends_with('/');
        let mut current = self.read_inode(device, ROOT_INODE)?;
        for component in path.split('/') {
            if component.is_empty() || component == "." { continue; }
            if component == ".." {
                current = self.read_inode(device, current.parent)?;
                continue;
            }
            if current.kind != 2 { return Err(Error::NotDirectory); }
            current = self.lookup_child(device, &current, component)?;
        }
        if trailing_separator && current.kind != 2 { return Err(Error::NotDirectory); }
        Ok(current)
    }

    pub fn open<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<File, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind == 2 { return Err(Error::IsDirectory); }
        Ok(File { inode: inode.number, generation: inode.generation, position: 0 })
    }

    pub fn open_directory_cursor<B: BlockDevice>(
        &self, device: &mut B, path: &[u8],
    ) -> Result<DirectoryCursor, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind != 2 { return Err(Error::NotDirectory); }
        Ok(DirectoryCursor { inode: inode.number, generation: inode.generation, offset: 0 })
    }

    pub fn next_directory_entry<B: BlockDevice>(
        &self, device: &mut B, cursor: &mut DirectoryCursor,
    ) -> Result<Option<DirectoryEntryInfo>, Error> {
        let directory = self.read_inode(device, cursor.inode)?;
        if directory.generation != cursor.generation || directory.kind != 2 {
            return Err(Error::CorruptMetadata);
        }
        while cursor.offset < directory.size {
            let logical = cursor.offset / BLOCK_SIZE as u64;
            let within = (cursor.offset % BLOCK_SIZE as u64) as usize;
            if BLOCK_SIZE - within < DIRECTORY_HEADER_SIZE {
                cursor.offset = (logical + 1) * BLOCK_SIZE as u64;
                continue;
            }
            let mut block = [0u8; BLOCK_SIZE];
            self.read_data_block(device, &directory, logical, &mut block)?;
            match parse_directory_record(&block, within)? {
                Some(record) => {
                    cursor.offset = cursor.offset.checked_add(record.record_length as u64).ok_or(Error::ArithmeticOverflow)?;
                    let inode = self.read_inode(device, record.inode)?;
                    if inode.generation != record.generation || inode.kind != record.kind {
                        return Err(Error::CorruptMetadata);
                    }
                    return Ok(Some(DirectoryEntryInfo {
                        name: String::from(record.name),
                        short_name: [0; 11],
                        attributes: if inode.kind == 2 { DIRECTORY_ATTRIBUTE } else { ARCHIVE_ATTRIBUTE },
                        size: inode.size.min(u32::MAX as u64) as u32,
                    }));
                }
                None => cursor.offset = (logical + 1) * BLOCK_SIZE as u64,
            }
        }
        Ok(None)
    }

    pub fn read<B: BlockDevice>(
        &self, device: &mut B, file: &mut File, output: &mut [u8],
    ) -> Result<usize, Error> {
        let inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation { return Err(Error::NotFound); }
        if inode.kind != 1 { return Err(Error::IsDirectory); }
        if file.position >= inode.size || output.is_empty() { return Ok(0); }
        let available = inode.size - file.position;
        let mut remaining = output.len().min(usize::try_from(available).unwrap_or(usize::MAX));
        let mut written = 0usize;
        while remaining != 0 {
            let logical = file.position / BLOCK_SIZE as u64;
            let within = (file.position % BLOCK_SIZE as u64) as usize;
            let count = remaining.min(BLOCK_SIZE - within);
            let mut block = [0u8; BLOCK_SIZE];
            self.read_data_block(device, &inode, logical, &mut block)?;
            output[written..written + count].copy_from_slice(&block[within..within + count]);
            file.position = file.position.checked_add(count as u64).ok_or(Error::ArithmeticOverflow)?;
            written += count;
            remaining -= count;
        }
        Ok(written)
    }

    pub fn seek<B: BlockDevice>(&self, device: &mut B, file: &mut File, position: u64) -> Result<(), Error> {
        let inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation { return Err(Error::NotFound); }
        if position > inode.size { return Err(Error::InvalidPath); }
        file.position = position;
        Ok(())
    }

    pub fn refresh_file<B: BlockDevice>(&self, device: &mut B, file: &mut File) -> Result<u64, Error> {
        let inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation { return Err(Error::NotFound); }
        file.size = inode.size;
        if file.position > inode.size { file.position = inode.size; }
        Ok(())
    }

    pub fn file_identity<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<ObjectIdentity, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind == 2 { return Err(Error::IsDirectory); }
        Ok(ObjectIdentity { filesystem_uuid: self.superblock.uuid, inode: inode.number, generation: inode.generation })
    }

    pub fn directory_identity<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<ObjectIdentity, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind != 2 { return Err(Error::NotDirectory); }
        Ok(ObjectIdentity { filesystem_uuid: self.superblock.uuid, inode: inode.number, generation: inode.generation })
    }

    pub fn directory_is_ancestor_or_equal<B: BlockDevice>(
        &self, device: &mut B, ancestor_path: &[u8], candidate_path: &[u8],
    ) -> Result<bool, Error> {
        let ancestor = self.resolve_path(device, ancestor_path)?;
        let mut candidate = self.resolve_path(device, candidate_path)?;
        if ancestor.kind != 2 || candidate.kind != 2 { return Err(Error::NotDirectory); }
        loop {
            if candidate.number == ancestor.number && candidate.generation == ancestor.generation { return Ok(true); }
            if candidate.number == ROOT_INODE { return Ok(false); }
            candidate = self.read_inode(device, candidate.parent)?;
            if candidate.kind != 2 { return Err(Error::CorruptMetadata); }
        }
    }

    pub fn inode_info<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<(u64, u64, u8), Error> {
        let inode = self.resolve_path(device, path)?;
        Ok((inode.number, inode.size, inode.kind))
    }
}
