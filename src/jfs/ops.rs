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
    pub const fn size(&self) -> u64 {
        self.size
    }
    pub const fn position(&self) -> u64 {
        self.position
    }
    pub const fn identity(&self, filesystem_uuid: [u8; 16]) -> ObjectIdentity {
        ObjectIdentity {
            filesystem_uuid,
            inode: self.inode,
            generation: self.generation,
        }
    }
    pub fn rewind(&mut self) {
        self.position = 0;
    }
}

#[derive(Clone)]
pub struct DirectoryCursor {
    inode: u64,
    generation: u64,
    offset: u64,
}

impl DirectoryCursor {
    pub const fn directory_identity(&self) -> (u64, u64) {
        (self.inode, self.generation)
    }
    pub const fn identity(&self, filesystem_uuid: [u8; 16]) -> ObjectIdentity {
        ObjectIdentity {
            filesystem_uuid,
            inode: self.inode,
            generation: self.generation,
        }
    }
    pub fn rewind(&mut self) {
        self.offset = 0;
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
    pub const fn is_directory(&self) -> bool {
        self.attributes & DIRECTORY_ATTRIBUTE != 0
    }
}

impl Volume {
    fn resolve_parent<'a, B: BlockDevice>(
        &self,
        device: &mut B,
        path: &'a [u8],
    ) -> Result<(Inode, &'a str), Error> {
        if path.is_empty() || path.len() > 255 || path.contains(&0) || path.ends_with(b"/") {
            return Err(Error::InvalidPath);
        }
        let text = core::str::from_utf8(path).map_err(|_| Error::InvalidPath)?;
        let (parent_path, name) = match text.rsplit_once('/') {
            Some(("", name)) => (b"/".as_slice(), name),
            Some((parent, name)) => (parent.as_bytes(), name),
            None => (b"/".as_slice(), text),
        };
        if name.is_empty() || name == "." || name == ".." || name.as_bytes().contains(&b'/') {
            return Err(Error::InvalidPath);
        }
        let parent = self.resolve_path(device, parent_path)?;
        if parent.kind != 2 {
            return Err(Error::NotDirectory);
        }
        Ok((parent, name))
    }

    fn find_free_inode<B: BlockDevice>(
        &self,
        device: &mut B,
    ) -> Result<(u64, u64, [u8; BLOCK_SIZE], u64), Error> {
        let g = self.superblock.geometry;
        let bits_per_block = (BLOCK_SIZE * 8) as u64;
        for bitmap_index in 0..g.inode_bitmap_blocks {
            let mut bitmap = [0u8; BLOCK_SIZE];
            read_block(
                device,
                self.partition_start_lba,
                g.inode_bitmap_start + bitmap_index,
                &mut bitmap,
            )?;
            let first = bitmap_index * bits_per_block;
            let end = (first + bits_per_block).min(g.inode_count);
            for number in first.max(1)..end {
                let bit = (number - first) as usize;
                if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                    return Ok((number, g.inode_bitmap_start + bitmap_index, bitmap, number));
                }
            }
        }
        Err(Error::NoSpace)
    }

    fn find_free_data_run<B: BlockDevice>(
        &self,
        device: &mut B,
        requested: u32,
    ) -> Result<(u64, u64, [u8; BLOCK_SIZE]), Error> {
        if requested == 0 {
            return Err(Error::NoSpace);
        }
        let g = self.superblock.geometry;
        let bits_per_block = (BLOCK_SIZE * 8) as u64;
        for bitmap_index in 0..g.block_bitmap_blocks {
            let mut bitmap = [0u8; BLOCK_SIZE];
            read_block(
                device,
                self.partition_start_lba,
                g.block_bitmap_start + bitmap_index,
                &mut bitmap,
            )?;
            let first = bitmap_index * bits_per_block;
            let end = (first + bits_per_block).min(g.data_blocks);
            let mut run_start = None;
            let mut run_length = 0u32;
            for index in first..end {
                let bit = (index - first) as usize;
                if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                    if run_start.is_none() {
                        run_start = Some(index);
                    }
                    run_length += 1;
                    if run_length == requested {
                        return Ok((
                            g.data_start + run_start.unwrap(),
                            g.block_bitmap_start + bitmap_index,
                            bitmap,
                        ));
                    }
                } else {
                    run_start = None;
                    run_length = 0;
                }
            }
        }
        Err(Error::NoSpace)
    }

    fn find_directory_append_block<B: BlockDevice>(
        &mut self,
        device: &mut B,
        directory: &Inode,
        name: &str,
    ) -> Result<(u64, [u8; BLOCK_SIZE], usize), Error> {
        match self.lookup_child(device, directory, name) {
            Ok(_) => return Err(Error::AlreadyExists),
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
        let extents = self.load_extents(device, directory)?;
        let required = DIRECTORY_HEADER_SIZE
            .checked_add(name.len())
            .and_then(|length| length.checked_add(7))
            .map(|length| length & !7)
            .ok_or(Error::ArithmeticOverflow)?;
        let block_count = div_ceil(directory.size, BLOCK_SIZE as u64)?;
        for logical in 0..block_count {
            let physical = Self::physical_block_in_extents(&extents, logical)?;
            let mut block = [0u8; BLOCK_SIZE];
            read_block(device, self.partition_start_lba, physical, &mut block)?;
            let mut offset = 0usize;
            while offset + DIRECTORY_HEADER_SIZE <= BLOCK_SIZE {
                match parse_directory_record(&block, offset)? {
                    Some(record) => offset += record.record_length as usize,
                    None => break,
                }
            }
            if offset
                .checked_add(required)
                .ok_or(Error::ArithmeticOverflow)?
                <= BLOCK_SIZE
            {
                return Ok((physical, block, offset));
            }
        }

        if self.read_only {
            return Err(Error::ReadOnly);
        }
        if self.free_blocks_hint == 0 {
            return Err(Error::NoSpace);
        }
        let mut bitmap_updates: Vec<(u64, [u8; BLOCK_SIZE])> = Vec::new();
        let mut allocated =
            self.allocate_data_extents(device, block_count, 1, &mut bitmap_updates)?;
        let new_block = allocated.pop().ok_or(Error::NoSpace)?.physical_start;
        let mut changed = extents.clone();
        let can_merge = changed.last().is_some_and(|last| {
            last.logical_start + u64::from(last.block_count) == block_count
                && last.physical_start + u64::from(last.block_count) == new_block
        });
        if can_merge {
            let last = changed.last_mut().ok_or(Error::CorruptMetadata)?;
            last.block_count = last.block_count.checked_add(1).ok_or(Error::FileTooLarge)?;
        } else {
            changed.push(Extent {
                logical_start: block_count,
                physical_start: new_block,
                block_count: 1,
            });
        }
        if changed.len() > 4 + MAX_EXTENT_TREE_EXTENTS {
            return Err(Error::TooFragmented);
        }
        let mut updated = *directory;
        let needs_tree = changed.len() > 4 && updated.extent_tree_root == 0;
        let tree_root = if changed.len() > 4 {
            if needs_tree {
                self.allocate_metadata_block(device, &mut bitmap_updates)?
            } else {
                updated.extent_tree_root
            }
        } else {
            0
        };
        let tree_node = self.set_extent_list(&mut updated, &changed, tree_root)?;
        let allocated_delta = 1 + if needs_tree { 1 } else { 0 };
        self.persist_directory_growth(
            device,
            updated,
            new_block,
            bitmap_updates,
            tree_node,
            allocated_delta,
        )?;
        Ok((new_block, [0u8; BLOCK_SIZE], 0))
    }

    fn persist_directory_growth<B: BlockDevice>(
        &mut self,
        device: &mut B,
        mut directory: Inode,
        new_block: u64,
        bitmap_updates: Vec<(u64, [u8; BLOCK_SIZE])>,
        tree_node: Option<[u8; BLOCK_SIZE]>,
        allocated_delta: u64,
    ) -> Result<(), Error> {
        directory.allocated_blocks = directory
            .allocated_blocks
            .checked_add(1)
            .ok_or(Error::FileTooLarge)?;
        directory.size = directory
            .size
            .checked_add(BLOCK_SIZE as u64)
            .ok_or(Error::FileTooLarge)?;
        write_block(
            device,
            self.partition_start_lba,
            new_block,
            &[0u8; BLOCK_SIZE],
        )?;
        let byte_offset = directory
            .number
            .checked_mul(INODE_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        let table_block = byte_offset / BLOCK_SIZE as u64;
        let within = (byte_offset % BLOCK_SIZE as u64) as usize;
        let table_target = self.superblock.geometry.inode_table_start + table_block;
        let mut inode_table = [0u8; BLOCK_SIZE];
        read_block(
            device,
            self.partition_start_lba,
            table_target,
            &mut inode_table,
        )?;
        inode_table[within..within + INODE_SIZE].copy_from_slice(&directory.encode()?);
        let mut images: Vec<MetadataImage<'_>> = Vec::with_capacity(bitmap_updates.len() + 2);
        for (target, bytes) in &bitmap_updates {
            images.push(MetadataImage {
                target_block: *target,
                bytes,
            });
        }
        if let Some(node) = &tree_node {
            images.push(MetadataImage {
                target_block: directory.extent_tree_root,
                bytes: node,
            });
        }
        images.push(MetadataImage {
            target_block: table_target,
            bytes: &inode_table,
        });
        if images.len() > MAX_TRANSACTION_BLOCKS {
            return Err(Error::TransactionTooLarge);
        }
        self.commit_metadata(device, &images)?;
        self.free_blocks_hint = self
            .free_blocks_hint
            .checked_sub(allocated_delta)
            .ok_or(Error::CorruptMetadata)?;
        Ok(())
    }

    fn find_directory_record<B: BlockDevice>(
        &self,
        device: &mut B,
        directory: &Inode,
        name: &str,
        inode_number: u64,
        generation: u64,
    ) -> Result<(u64, [u8; BLOCK_SIZE]), Error> {
        let extents = self.load_extents(device, directory)?;
        let block_count = div_ceil(directory.size, BLOCK_SIZE as u64)?;
        for logical in 0..block_count {
            let physical = Self::physical_block_in_extents(&extents, logical)?;
            let mut block = [0u8; BLOCK_SIZE];
            read_block(device, self.partition_start_lba, physical, &mut block)?;
            let mut offset = 0usize;
            while offset + DIRECTORY_HEADER_SIZE <= BLOCK_SIZE {
                match parse_directory_record(&block, offset)? {
                    Some(record) => {
                        if record.name == name
                            && record.inode == inode_number
                            && record.generation == generation
                        {
                            return Ok((physical, block));
                        }
                        offset += record.record_length as usize;
                    }
                    None => break,
                }
            }
        }
        Err(Error::NotFound)
    }

    fn next_inode_generation(
        &self,
        table: &[u8; BLOCK_SIZE],
        within: usize,
        number: u64,
    ) -> Result<u64, Error> {
        let old = &table[within..within + INODE_SIZE];
        if old.iter().all(|byte| *byte == 0) {
            return Ok(1);
        }
        if &old[..4] != INODE_MAGIC {
            return Err(Error::CorruptMetadata);
        }
        let mut encoded = [0u8; INODE_SIZE];
        encoded.copy_from_slice(old);
        let previous = Inode::decode(
            &encoded,
            self.superblock.geometry.data_start,
            self.superblock.geometry.backup_superblock,
        )?;
        if previous.number != number {
            return Err(Error::CorruptMetadata);
        }
        previous
            .generation
            .checked_add(1)
            .ok_or(Error::ArithmeticOverflow)
    }

    fn release_inode_bit<B: BlockDevice>(
        &self,
        device: &mut B,
        inode_number: u64,
    ) -> Result<(u64, [u8; BLOCK_SIZE]), Error> {
        let bits = (BLOCK_SIZE * 8) as u64;
        let bitmap_index = inode_number / bits;
        let bit = (inode_number % bits) as usize;
        let target = self.superblock.geometry.inode_bitmap_start + bitmap_index;
        let mut bitmap = [0u8; BLOCK_SIZE];
        read_block(device, self.partition_start_lba, target, &mut bitmap)?;
        if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
            return Err(Error::CorruptMetadata);
        }
        bitmap[bit / 8] &= !(1 << (bit % 8));
        Ok((target, bitmap))
    }

    fn release_data_bitmaps<B: BlockDevice>(
        &self,
        device: &mut B,
        inode: &Inode,
    ) -> Result<Vec<(u64, [u8; BLOCK_SIZE])>, Error> {
        let bits = (BLOCK_SIZE * 8) as u64;
        let extents = self.load_extents(device, inode)?;
        let mut indices: Vec<u64> = Vec::new();
        for extent in &extents {
            let first = extent.physical_start - self.superblock.geometry.data_start;
            let last = first + u64::from(extent.block_count) - 1;
            let first_bitmap = first / bits;
            let last_bitmap = last / bits;
            for index in first_bitmap..=last_bitmap {
                if !indices.contains(&index) {
                    indices.push(index);
                }
            }
        }
        if inode.extent_tree_root != 0 {
            let relative = inode.extent_tree_root - self.superblock.geometry.data_start;
            let index = relative / bits;
            if !indices.contains(&index) {
                indices.push(index);
            }
        }
        if indices.len() + 3 > MAX_TRANSACTION_BLOCKS {
            return Err(Error::TransactionTooLarge);
        }
        let mut updates = Vec::with_capacity(indices.len());
        for index in indices {
            let target = self.superblock.geometry.block_bitmap_start + index;
            let mut bitmap = [0u8; BLOCK_SIZE];
            read_block(device, self.partition_start_lba, target, &mut bitmap)?;
            updates.push((target, bitmap));
        }
        for extent in &extents {
            for offset in 0..u64::from(extent.block_count) {
                let physical = extent.physical_start + offset;
                let relative = physical - self.superblock.geometry.data_start;
                let index = relative / bits;
                let bit = (relative % bits) as usize;
                let bitmap = &mut updates
                    .iter_mut()
                    .find(|item| item.0 == self.superblock.geometry.block_bitmap_start + index)
                    .ok_or(Error::CorruptMetadata)?
                    .1;
                if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                    return Err(Error::CorruptMetadata);
                }
                bitmap[bit / 8] &= !(1 << (bit % 8));
            }
        }
        if inode.extent_tree_root != 0 {
            let relative = inode.extent_tree_root - self.superblock.geometry.data_start;
            let index = relative / bits;
            let bit = (relative % bits) as usize;
            let bitmap = &mut updates
                .iter_mut()
                .find(|item| item.0 == self.superblock.geometry.block_bitmap_start + index)
                .ok_or(Error::CorruptMetadata)?
                .1;
            if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                return Err(Error::CorruptMetadata);
            }
            bitmap[bit / 8] &= !(1 << (bit % 8));
        }
        Ok(updates)
    }

    fn remove_directory_record(
        &self,
        block: &[u8; BLOCK_SIZE],
        name: &str,
        inode_number: u64,
        generation: u64,
    ) -> Result<[u8; BLOCK_SIZE], Error> {
        let mut result = [0u8; BLOCK_SIZE];
        let mut source_offset = 0usize;
        let mut target_offset = 0usize;
        let mut removed = false;
        while source_offset + DIRECTORY_HEADER_SIZE <= BLOCK_SIZE {
            let Some(record) = parse_directory_record(block, source_offset)? else {
                break;
            };
            let record_length = record.record_length as usize;
            if record.name == name
                && record.inode == inode_number
                && record.generation == generation
            {
                removed = true;
            } else {
                result[target_offset..target_offset + record_length]
                    .copy_from_slice(&block[source_offset..source_offset + record_length]);
                target_offset += record_length;
            }
            source_offset += record_length;
        }
        if !removed {
            return Err(Error::NotFound);
        }
        Ok(result)
    }

    fn tombstone_inode(&self, inode: &Inode) -> Result<[u8; INODE_SIZE], Error> {
        Inode {
            number: inode.number,
            generation: inode.generation,
            kind: inode.kind,
            flags: 0,
            size: 0,
            allocated_blocks: 0,
            parent: inode.parent,
            extent_count: 0,
            extents: [Extent::default(); 4],
            extent_tree_root: 0,
            extent_tree_height: 0,
            extent_tree_nodes: 0,
        }
        .encode()
    }

    pub fn remove_file<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), Error> {
        self.remove_object(device, path, 1)
    }

    pub fn remove_directory<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), Error> {
        self.remove_object(device, path, 2)
    }

    fn remove_object<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
        expected_kind: u8,
    ) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let (parent, name) = self.resolve_parent(device, path)?;
        let inode = self.lookup_child(device, &parent, name)?;
        if inode.kind != expected_kind {
            return Err(if inode.kind == 2 {
                Error::IsDirectory
            } else {
                Error::NotDirectory
            });
        }
        if inode.number == ROOT_INODE {
            return Err(Error::InvalidPath);
        }
        if expected_kind == 2 {
            let mut cursor = DirectoryCursor {
                inode: inode.number,
                generation: inode.generation,
                offset: 0,
            };
            if self.next_directory_entry(device, &mut cursor)?.is_some() {
                return Err(Error::DirectoryNotEmpty);
            }
        }
        let (parent_block, parent_bytes) =
            self.find_directory_record(device, &parent, name, inode.number, inode.generation)?;
        let parent_bytes =
            self.remove_directory_record(&parent_bytes, name, inode.number, inode.generation)?;
        let (inode_bitmap_target, inode_bitmap) = self.release_inode_bit(device, inode.number)?;
        let bitmap_updates = self.release_data_bitmaps(device, &inode)?;
        let byte_offset = inode
            .number
            .checked_mul(INODE_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        let table_block = byte_offset / BLOCK_SIZE as u64;
        let within = (byte_offset % BLOCK_SIZE as u64) as usize;
        let table_target = self.superblock.geometry.inode_table_start + table_block;
        let mut inode_table = [0u8; BLOCK_SIZE];
        read_block(
            device,
            self.partition_start_lba,
            table_target,
            &mut inode_table,
        )?;
        inode_table[within..within + INODE_SIZE].copy_from_slice(&self.tombstone_inode(&inode)?);
        let mut images: Vec<MetadataImage<'_>> = Vec::with_capacity(bitmap_updates.len() + 3);
        images.push(MetadataImage {
            target_block: inode_bitmap_target,
            bytes: &inode_bitmap,
        });
        for (target, bytes) in &bitmap_updates {
            images.push(MetadataImage {
                target_block: *target,
                bytes,
            });
        }
        images.push(MetadataImage {
            target_block: table_target,
            bytes: &inode_table,
        });
        images.push(MetadataImage {
            target_block: parent_block,
            bytes: &parent_bytes,
        });
        self.commit_metadata(device, &images)?;
        let freed = inode
            .allocated_blocks
            .checked_add(u64::from(inode.extent_tree_nodes))
            .ok_or(Error::ArithmeticOverflow)?;
        self.free_blocks_hint = self
            .free_blocks_hint
            .checked_add(freed)
            .filter(|free| *free <= self.superblock.geometry.data_blocks)
            .ok_or(Error::CorruptMetadata)?;
        Ok(())
    }

    pub fn rename<B: BlockDevice>(
        &mut self,
        device: &mut B,
        source: &[u8],
        destination: &[u8],
    ) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let (source_parent, source_name) = self.resolve_parent(device, source)?;
        let (destination_parent, destination_name) = self.resolve_parent(device, destination)?;
        if source_parent.number == destination_parent.number && source_name == destination_name {
            return Ok(());
        }
        let inode = self.lookup_child(device, &source_parent, source_name)?;
        match self.lookup_child(device, &destination_parent, destination_name) {
            Ok(_) => return Err(Error::AlreadyExists),
            Err(Error::NotFound) => {}
            Err(error) => return Err(error),
        }
        if inode.kind == 2
            && self.directory_is_ancestor_or_equal(
                device,
                source,
                destination_parent_path(destination)?,
            )?
        {
            return Err(Error::InvalidPath);
        }
        let (source_block, source_bytes) = self.find_directory_record(
            device,
            &source_parent,
            source_name,
            inode.number,
            inode.generation,
        )?;
        let removed_source = self.remove_directory_record(
            &source_bytes,
            source_name,
            inode.number,
            inode.generation,
        )?;
        let same_parent = source_parent.number == destination_parent.number;
        let (destination_block, mut destination_bytes, destination_offset) = if same_parent {
            let mut offset = 0usize;
            while offset + DIRECTORY_HEADER_SIZE <= BLOCK_SIZE {
                match parse_directory_record(&removed_source, offset)? {
                    Some(record) => offset += record.record_length as usize,
                    None => break,
                }
            }
            let required = DIRECTORY_HEADER_SIZE
                .checked_add(destination_name.len())
                .and_then(|length| length.checked_add(7))
                .map(|length| length & !7)
                .ok_or(Error::ArithmeticOverflow)?;
            if offset
                .checked_add(required)
                .ok_or(Error::ArithmeticOverflow)?
                <= BLOCK_SIZE
            {
                (source_block, removed_source, offset)
            } else {
                let (block, bytes, append_offset) = self.find_directory_append_block(
                    device,
                    &destination_parent,
                    destination_name,
                )?;
                if block == source_block {
                    (block, removed_source, offset)
                } else {
                    (block, bytes, append_offset)
                }
            }
        } else {
            self.find_directory_append_block(device, &destination_parent, destination_name)?
        };
        append_directory_record(
            &mut destination_bytes,
            destination_offset,
            inode.number,
            inode.generation,
            inode.kind,
            destination_name,
        )?;
        let mut table_update: Option<(u64, [u8; BLOCK_SIZE])> = None;
        if !same_parent {
            let byte_offset = inode
                .number
                .checked_mul(INODE_SIZE as u64)
                .ok_or(Error::ArithmeticOverflow)?;
            let table_block = byte_offset / BLOCK_SIZE as u64;
            let within = (byte_offset % BLOCK_SIZE as u64) as usize;
            let table_target = self.superblock.geometry.inode_table_start + table_block;
            let mut table = [0u8; BLOCK_SIZE];
            read_block(device, self.partition_start_lba, table_target, &mut table)?;
            let mut updated = inode;
            updated.parent = destination_parent.number;
            table[within..within + INODE_SIZE].copy_from_slice(&updated.encode()?);
            table_update = Some((table_target, table));
        }
        if same_parent && destination_block == source_block {
            let images = [MetadataImage {
                target_block: source_block,
                bytes: &destination_bytes,
            }];
            self.commit_metadata(device, &images)?;
        } else if let Some((table_target, table)) = table_update {
            let images = [
                MetadataImage {
                    target_block: source_block,
                    bytes: &removed_source,
                },
                MetadataImage {
                    target_block: destination_block,
                    bytes: &destination_bytes,
                },
                MetadataImage {
                    target_block: table_target,
                    bytes: &table,
                },
            ];
            self.commit_metadata(device, &images)?;
        } else {
            let images = [
                MetadataImage {
                    target_block: source_block,
                    bytes: &removed_source,
                },
                MetadataImage {
                    target_block: destination_block,
                    bytes: &destination_bytes,
                },
            ];
            self.commit_metadata(device, &images)?;
        }
        Ok(())
    }

    pub fn set_len<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut File,
        new_size: u64,
    ) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let mut inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation {
            return Err(Error::NotFound);
        }
        if inode.kind != 1 {
            return Err(Error::IsDirectory);
        }
        let max_size = self
            .superblock
            .geometry
            .data_blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        if new_size > max_size {
            return Err(Error::FileTooLarge);
        }
        if new_size == inode.size {
            file.size = inode.size;
            if file.position > new_size {
                file.position = new_size;
            }
            return Ok(());
        }
        let old_blocks = div_ceil(inode.size, BLOCK_SIZE as u64)?;
        let new_blocks = div_ceil(new_size, BLOCK_SIZE as u64)?;
        let mut extents = self.load_extents(device, &inode)?;
        let mut bitmap_updates: Vec<(u64, [u8; BLOCK_SIZE])> = Vec::new();
        let mut tree_node_image: Option<[u8; BLOCK_SIZE]> = None;
        let mut allocated_delta = 0u64;
        let mut freed_delta = 0u64;
        let mut tail_after_commit: Option<(u64, [u8; BLOCK_SIZE])> = None;

        if new_size > inode.size {
            let extra = new_blocks
                .checked_sub(old_blocks)
                .ok_or(Error::CorruptMetadata)?;
            if extra != 0 {
                if extra > self.free_blocks_hint {
                    return Err(Error::NoSpace);
                }
                let allocated_extents =
                    self.allocate_data_extents(device, old_blocks, extra, &mut bitmap_updates)?;
                let mut merged_extents = allocated_extents.clone();
                if let (Some(last), Some(first)) = (extents.last_mut(), merged_extents.first()) {
                    if last.logical_start + u64::from(last.block_count) == first.logical_start
                        && last.physical_start + u64::from(last.block_count) == first.physical_start
                    {
                        last.block_count = last
                            .block_count
                            .checked_add(first.block_count)
                            .ok_or(Error::FileTooLarge)?;
                        merged_extents.remove(0);
                    }
                }
                extents.extend(merged_extents);
                if extents.len() > 4 + MAX_EXTENT_TREE_EXTENTS {
                    return Err(Error::TooFragmented);
                }
                inode.allocated_blocks = inode
                    .allocated_blocks
                    .checked_add(extra)
                    .ok_or(Error::FileTooLarge)?;
                let needs_tree = extents.len() > 4 && inode.extent_tree_root == 0;
                let tree_root = if extents.len() > 4 {
                    if needs_tree {
                        let root = self.allocate_metadata_block(device, &mut bitmap_updates)?;
                        allocated_delta = allocated_delta
                            .checked_add(1)
                            .ok_or(Error::ArithmeticOverflow)?;
                        root
                    } else {
                        inode.extent_tree_root
                    }
                } else {
                    0
                };
                tree_node_image = self.set_extent_list(&mut inode, &extents, tree_root)?;
                allocated_delta = allocated_delta
                    .checked_add(extra)
                    .ok_or(Error::ArithmeticOverflow)?;
                for extent in &allocated_extents {
                    for offset in 0..u64::from(extent.block_count) {
                        write_block(
                            device,
                            self.partition_start_lba,
                            extent.physical_start + offset,
                            &[0u8; BLOCK_SIZE],
                        )?;
                    }
                }
            }
            if inode.size % BLOCK_SIZE as u64 != 0 {
                let logical = inode.size / BLOCK_SIZE as u64;
                let physical = Self::physical_block_in_extents(&extents, logical)?;
                let mut tail = [0u8; BLOCK_SIZE];
                read_block(device, self.partition_start_lba, physical, &mut tail)?;
                tail[(inode.size % BLOCK_SIZE as u64) as usize..].fill(0);
                write_block(device, self.partition_start_lba, physical, &tail)?;
            }
        } else {
            let freed_data = old_blocks - new_blocks;
            let mut kept = Vec::with_capacity(extents.len());
            let mut freed_ranges: Vec<(u64, u64)> = Vec::with_capacity(extents.len() + 1);
            for extent in &extents {
                let logical_end = extent
                    .logical_start
                    .checked_add(u64::from(extent.block_count))
                    .ok_or(Error::ArithmeticOverflow)?;
                let keep = new_blocks
                    .saturating_sub(extent.logical_start)
                    .min(u64::from(extent.block_count));
                if keep != 0 {
                    kept.push(Extent {
                        block_count: keep as u32,
                        ..*extent
                    });
                }
                let first_free_logical = extent.logical_start + keep;
                if first_free_logical < logical_end {
                    freed_ranges.push((
                        extent.physical_start + keep,
                        logical_end - first_free_logical,
                    ));
                }
            }
            let free_tree = inode.extent_tree_root != 0 && kept.len() <= 4;
            if free_tree {
                freed_ranges.push((inode.extent_tree_root, 1));
            }
            let bits_per_block = (BLOCK_SIZE * 8) as u64;
            let mut bitmap_indices: Vec<u64> = Vec::new();
            for (start, count) in &freed_ranges {
                let first = start
                    .checked_sub(self.superblock.geometry.data_start)
                    .ok_or(Error::CorruptMetadata)?;
                let last = first
                    .checked_add(*count - 1)
                    .ok_or(Error::ArithmeticOverflow)?;
                for index in first / bits_per_block..=last / bits_per_block {
                    if !bitmap_indices.contains(&index) {
                        bitmap_indices.push(index);
                        if bitmap_indices.len() + 2 > MAX_TRANSACTION_BLOCKS {
                            return Err(Error::TransactionTooLarge);
                        }
                    }
                }
            }
            for index in bitmap_indices {
                let target = self.superblock.geometry.block_bitmap_start + index;
                let mut bitmap = [0u8; BLOCK_SIZE];
                read_block(device, self.partition_start_lba, target, &mut bitmap)?;
                bitmap_updates.push((target, bitmap));
            }
            for (start, count) in freed_ranges {
                for offset in 0..count {
                    let relative = start + offset - self.superblock.geometry.data_start;
                    let index = relative / bits_per_block;
                    let bit = (relative % bits_per_block) as usize;
                    let bitmap = &mut bitmap_updates
                        .iter_mut()
                        .find(|item| item.0 == self.superblock.geometry.block_bitmap_start + index)
                        .ok_or(Error::CorruptMetadata)?
                        .1;
                    if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                        return Err(Error::CorruptMetadata);
                    }
                    bitmap[bit / 8] &= !(1 << (bit % 8));
                }
            }
            inode.allocated_blocks = new_blocks;
            let tree_root = if kept.len() > 4 {
                inode.extent_tree_root
            } else {
                0
            };
            tree_node_image = self.set_extent_list(&mut inode, &kept, tree_root)?;
            freed_delta = freed_data + if free_tree { 1 } else { 0 };
            extents = kept;
            if new_size != 0 && new_size % BLOCK_SIZE as u64 != 0 {
                let logical = (new_size - 1) / BLOCK_SIZE as u64;
                let physical = Self::physical_block_in_extents(&extents, logical)?;
                let mut tail = [0u8; BLOCK_SIZE];
                read_block(device, self.partition_start_lba, physical, &mut tail)?;
                tail[(new_size % BLOCK_SIZE as u64) as usize..].fill(0);
                tail_after_commit = Some((physical, tail));
            }
        }

        inode.size = new_size;
        let byte_offset = inode
            .number
            .checked_mul(INODE_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        let table_block = byte_offset / BLOCK_SIZE as u64;
        let within = (byte_offset % BLOCK_SIZE as u64) as usize;
        let table_target = self.superblock.geometry.inode_table_start + table_block;
        let mut inode_table = [0u8; BLOCK_SIZE];
        read_block(
            device,
            self.partition_start_lba,
            table_target,
            &mut inode_table,
        )?;
        inode_table[within..within + INODE_SIZE].copy_from_slice(&inode.encode()?);
        let mut images: Vec<MetadataImage<'_>> = Vec::with_capacity(bitmap_updates.len() + 2);
        for (target, bytes) in &bitmap_updates {
            images.push(MetadataImage {
                target_block: *target,
                bytes,
            });
        }
        if let Some(node) = &tree_node_image {
            images.push(MetadataImage {
                target_block: inode.extent_tree_root,
                bytes: node,
            });
        }
        images.push(MetadataImage {
            target_block: table_target,
            bytes: &inode_table,
        });
        if images.len() > MAX_TRANSACTION_BLOCKS {
            return Err(Error::TransactionTooLarge);
        }
        self.commit_metadata(device, &images)?;
        self.free_blocks_hint = self
            .free_blocks_hint
            .checked_sub(allocated_delta)
            .ok_or(Error::CorruptMetadata)?
            .checked_add(freed_delta)
            .filter(|free| *free <= self.superblock.geometry.data_blocks)
            .ok_or(Error::CorruptMetadata)?;
        file.size = new_size;
        if file.position > new_size {
            file.position = new_size;
        }
        if let Some((physical, tail)) = tail_after_commit {
            if let Err(error) = write_block(device, self.partition_start_lba, physical, &tail) {
                self.read_only = true;
                return Err(error);
            }
            if let Err(error) = device.flush() {
                self.read_only = true;
                return Err(Error::Block(error));
            }
        }
        Ok(())
    }

    pub fn write<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut File,
        input: &[u8],
    ) -> Result<usize, Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        if input.is_empty() {
            return Ok(0);
        }
        let mut inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation {
            return Err(Error::NotFound);
        }
        if inode.kind != 1 {
            return Err(Error::IsDirectory);
        }
        if file.position > inode.size {
            return Err(Error::InvalidSeek);
        }
        let input_len = u64::try_from(input.len()).map_err(|_| Error::FileTooLarge)?;
        let end = file
            .position
            .checked_add(input_len)
            .ok_or(Error::FileTooLarge)?;
        let max_size = self
            .superblock
            .geometry
            .data_blocks
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        if end > max_size {
            return Err(Error::FileTooLarge);
        }

        let old_blocks = div_ceil(inode.size, BLOCK_SIZE as u64)?;
        let new_size = inode.size.max(end);
        let new_blocks = div_ceil(new_size, BLOCK_SIZE as u64)?;
        let extra = new_blocks
            .checked_sub(old_blocks)
            .ok_or(Error::CorruptMetadata)?;
        let mut extents = self.load_extents(device, &inode)?;
        let mut bitmap_updates: Vec<(u64, [u8; BLOCK_SIZE])> = Vec::new();
        let mut tree_node_image: Option<[u8; BLOCK_SIZE]> = None;
        let mut allocated_delta = 0u64;

        if extra != 0 {
            if extra > self.free_blocks_hint {
                return Err(Error::NoSpace);
            }
            let allocated_extents =
                self.allocate_data_extents(device, old_blocks, extra, &mut bitmap_updates)?;
            let mut merged_extents = allocated_extents.clone();
            if let (Some(last), Some(first)) = (extents.last_mut(), merged_extents.first()) {
                if last.logical_start + u64::from(last.block_count) == first.logical_start
                    && last.physical_start + u64::from(last.block_count) == first.physical_start
                {
                    last.block_count = last
                        .block_count
                        .checked_add(first.block_count)
                        .ok_or(Error::FileTooLarge)?;
                    merged_extents.remove(0);
                }
            }
            extents.extend(merged_extents);
            if extents.len() > 4 + MAX_EXTENT_TREE_EXTENTS {
                return Err(Error::TooFragmented);
            }
            inode.allocated_blocks = inode
                .allocated_blocks
                .checked_add(extra)
                .ok_or(Error::FileTooLarge)?;
            let needs_tree = extents.len() > 4 && inode.extent_tree_root == 0;
            let tree_root = if extents.len() > 4 {
                if needs_tree {
                    let root = self.allocate_metadata_block(device, &mut bitmap_updates)?;
                    allocated_delta = allocated_delta
                        .checked_add(1)
                        .ok_or(Error::ArithmeticOverflow)?;
                    root
                } else {
                    inode.extent_tree_root
                }
            } else {
                0
            };
            tree_node_image = self.set_extent_list(&mut inode, &extents, tree_root)?;
            allocated_delta = allocated_delta
                .checked_add(extra)
                .ok_or(Error::ArithmeticOverflow)?;
            for extent in &allocated_extents {
                for offset in 0..u64::from(extent.block_count) {
                    write_block(
                        device,
                        self.partition_start_lba,
                        extent.physical_start + offset,
                        &[0u8; BLOCK_SIZE],
                    )?;
                }
            }
        }

        let mut consumed = 0usize;
        while consumed < input.len() {
            let absolute = file
                .position
                .checked_add(consumed as u64)
                .ok_or(Error::ArithmeticOverflow)?;
            let logical = absolute / BLOCK_SIZE as u64;
            let within = (absolute % BLOCK_SIZE as u64) as usize;
            let count = (input.len() - consumed).min(BLOCK_SIZE - within);
            let mut block = [0u8; BLOCK_SIZE];
            if logical < old_blocks {
                let physical = Self::physical_block_in_extents(&extents, logical)?;
                read_block(device, self.partition_start_lba, physical, &mut block)?;
            }
            block[within..within + count].copy_from_slice(&input[consumed..consumed + count]);
            let physical = Self::physical_block_in_extents(&extents, logical)?;
            write_block(device, self.partition_start_lba, physical, &block)?;
            consumed += count;
        }

        inode.size = new_size;
        if new_size != file.size || extra != 0 {
            let byte_offset = inode
                .number
                .checked_mul(INODE_SIZE as u64)
                .ok_or(Error::ArithmeticOverflow)?;
            let table_block = byte_offset / BLOCK_SIZE as u64;
            let within = (byte_offset % BLOCK_SIZE as u64) as usize;
            let table_target = self.superblock.geometry.inode_table_start + table_block;
            let mut inode_table = [0u8; BLOCK_SIZE];
            read_block(
                device,
                self.partition_start_lba,
                table_target,
                &mut inode_table,
            )?;
            inode_table[within..within + INODE_SIZE].copy_from_slice(&inode.encode()?);
            let mut images: Vec<MetadataImage<'_>> = Vec::with_capacity(bitmap_updates.len() + 2);
            for (target, bytes) in &bitmap_updates {
                images.push(MetadataImage {
                    target_block: *target,
                    bytes,
                });
            }
            if let Some(node) = &tree_node_image {
                images.push(MetadataImage {
                    target_block: inode.extent_tree_root,
                    bytes: node,
                });
            }
            images.push(MetadataImage {
                target_block: table_target,
                bytes: &inode_table,
            });
            if images.len() > MAX_TRANSACTION_BLOCKS {
                return Err(Error::TransactionTooLarge);
            }
            self.commit_metadata(device, &images)?;
        } else if let Err(error) = device.flush() {
            self.read_only = true;
            return Err(Error::Block(error));
        }
        if allocated_delta != 0 {
            self.free_blocks_hint = self
                .free_blocks_hint
                .checked_sub(allocated_delta)
                .ok_or(Error::CorruptMetadata)?;
        }
        file.size = inode.size;
        file.position = end;
        Ok(input.len())
    }

    pub fn append<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut File,
        input: &[u8],
    ) -> Result<usize, Error> {
        let inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation {
            return Err(Error::NotFound);
        }
        file.position = inode.size;
        file.size = inode.size;
        self.write(device, file, input)
    }

    pub fn create<B: BlockDevice>(&mut self, device: &mut B, path: &[u8]) -> Result<File, Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let (parent, name) = self.resolve_parent(device, path)?;
        let (directory_block, mut directory_bytes, directory_offset) =
            self.find_directory_append_block(device, &parent, name)?;
        let (number, inode_bitmap_target, mut inode_bitmap, _) = self.find_free_inode(device)?;
        let byte_offset = number
            .checked_mul(INODE_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        let table_block = byte_offset / BLOCK_SIZE as u64;
        let within = (byte_offset % BLOCK_SIZE as u64) as usize;
        let mut inode_table = [0u8; BLOCK_SIZE];
        read_block(
            device,
            self.partition_start_lba,
            self.superblock.geometry.inode_table_start + table_block,
            &mut inode_table,
        )?;
        let generation = self.next_inode_generation(&inode_table, within, number)?;
        let inode = Inode {
            number,
            generation,
            kind: 1,
            flags: 0,
            size: 0,
            allocated_blocks: 0,
            parent: parent.number,
            extent_count: 0,
            extents: [Extent::default(); 4],
            extent_tree_root: 0,
            extent_tree_height: 0,
            extent_tree_nodes: 0,
        };
        let encoded = inode.encode()?;
        inode_table[within..within + INODE_SIZE].copy_from_slice(&encoded);
        let bit = (number % (BLOCK_SIZE * 8) as u64) as usize;
        inode_bitmap[bit / 8] |= 1 << (bit % 8);
        append_directory_record(
            &mut directory_bytes,
            directory_offset,
            number,
            generation,
            1,
            name,
        )?;
        let images = [
            MetadataImage {
                target_block: inode_bitmap_target,
                bytes: &inode_bitmap,
            },
            MetadataImage {
                target_block: self.superblock.geometry.inode_table_start + table_block,
                bytes: &inode_table,
            },
            MetadataImage {
                target_block: directory_block,
                bytes: &directory_bytes,
            },
        ];
        self.commit_metadata(device, &images)?;
        Ok(File {
            inode: number,
            generation,
            position: 0,
            size: 0,
        })
    }

    pub fn create_directory<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), Error> {
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        let (parent, name) = self.resolve_parent(device, path)?;
        let (directory_block, mut directory_bytes, directory_offset) =
            self.find_directory_append_block(device, &parent, name)?;
        let (number, inode_bitmap_target, mut inode_bitmap, _) = self.find_free_inode(device)?;
        if self.free_blocks_hint == 0 {
            return Err(Error::NoSpace);
        }
        let (data_block, block_bitmap_target, mut block_bitmap) =
            self.find_free_data_run(device, 1)?;
        let byte_offset = number
            .checked_mul(INODE_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        let table_block = byte_offset / BLOCK_SIZE as u64;
        let within = (byte_offset % BLOCK_SIZE as u64) as usize;
        let mut inode_table = [0u8; BLOCK_SIZE];
        read_block(
            device,
            self.partition_start_lba,
            self.superblock.geometry.inode_table_start + table_block,
            &mut inode_table,
        )?;
        let generation = self.next_inode_generation(&inode_table, within, number)?;
        let inode = make_directory_inode(number, parent.number, data_block);
        let mut inode = inode;
        inode.generation = generation;
        let encoded = inode.encode()?;
        inode_table[within..within + INODE_SIZE].copy_from_slice(&encoded);
        let inode_bit = (number % (BLOCK_SIZE * 8) as u64) as usize;
        inode_bitmap[inode_bit / 8] |= 1 << (inode_bit % 8);
        let block_index = data_block - self.superblock.geometry.data_start;
        let block_bit = (block_index % (BLOCK_SIZE * 8) as u64) as usize;
        block_bitmap[block_bit / 8] |= 1 << (block_bit % 8);
        append_directory_record(
            &mut directory_bytes,
            directory_offset,
            number,
            generation,
            2,
            name,
        )?;
        let zero = [0u8; BLOCK_SIZE];
        write_block(device, self.partition_start_lba, data_block, &zero)?;
        let images = [
            MetadataImage {
                target_block: inode_bitmap_target,
                bytes: &inode_bitmap,
            },
            MetadataImage {
                target_block: block_bitmap_target,
                bytes: &block_bitmap,
            },
            MetadataImage {
                target_block: self.superblock.geometry.inode_table_start + table_block,
                bytes: &inode_table,
            },
            MetadataImage {
                target_block: directory_block,
                bytes: &directory_bytes,
            },
        ];
        self.commit_metadata(device, &images)?;
        self.free_blocks_hint = self
            .free_blocks_hint
            .checked_sub(1)
            .ok_or(Error::CorruptMetadata)?;
        Ok(())
    }

    fn allocate_data_extents<B: BlockDevice>(
        &self,
        device: &mut B,
        logical_start: u64,
        count: u64,
        bitmap_updates: &mut Vec<(u64, [u8; BLOCK_SIZE])>,
    ) -> Result<Vec<Extent>, Error> {
        let bits_per_bitmap = (BLOCK_SIZE * 8) as u64;
        let mut remaining = count;
        let mut logical = logical_start;
        let mut extents: Vec<Extent> = Vec::new();
        for bitmap_index in 0..self.superblock.geometry.block_bitmap_blocks {
            if remaining == 0 {
                break;
            }
            let first_data_block = bitmap_index
                .checked_mul(bits_per_bitmap)
                .ok_or(Error::ArithmeticOverflow)?;
            let valid = self
                .superblock
                .geometry
                .data_blocks
                .saturating_sub(first_data_block)
                .min(bits_per_bitmap) as usize;
            if valid == 0 {
                continue;
            }
            let target = self.superblock.geometry.block_bitmap_start + bitmap_index;
            let existing = bitmap_updates.iter().position(|item| item.0 == target);
            let mut bitmap = if let Some(index) = existing {
                bitmap_updates[index].1
            } else {
                let mut bytes = [0u8; BLOCK_SIZE];
                read_block(device, self.partition_start_lba, target, &mut bytes)?;
                bytes
            };
            let mut changed = false;
            let mut bit = 0usize;
            while bit < valid && remaining != 0 {
                if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
                    bit += 1;
                    continue;
                }
                let run_start = bit;
                let mut run_count = 0u64;
                while bit < valid && remaining != 0 && bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                    bitmap[bit / 8] |= 1 << (bit % 8);
                    run_count += 1;
                    bit += 1;
                    remaining -= 1;
                    changed = true;
                }
                let physical = self
                    .superblock
                    .geometry
                    .data_start
                    .checked_add(first_data_block)
                    .and_then(|value| value.checked_add(run_start as u64))
                    .ok_or(Error::ArithmeticOverflow)?;
                if let Some(last) = extents.last_mut() {
                    if last.logical_start + u64::from(last.block_count) == logical
                        && last.physical_start + u64::from(last.block_count) == physical
                    {
                        last.block_count = last
                            .block_count
                            .checked_add(u32::try_from(run_count).map_err(|_| Error::FileTooLarge)?)
                            .ok_or(Error::FileTooLarge)?;
                    } else {
                        extents.push(Extent {
                            logical_start: logical,
                            physical_start: physical,
                            block_count: u32::try_from(run_count)
                                .map_err(|_| Error::FileTooLarge)?,
                        });
                    }
                } else {
                    extents.push(Extent {
                        logical_start: logical,
                        physical_start: physical,
                        block_count: u32::try_from(run_count).map_err(|_| Error::FileTooLarge)?,
                    });
                }
                if extents.len() > 4 + MAX_EXTENT_TREE_EXTENTS {
                    return Err(Error::TooFragmented);
                }
                logical = logical
                    .checked_add(run_count)
                    .ok_or(Error::ArithmeticOverflow)?;
            }
            if changed {
                if let Some(index) = existing {
                    bitmap_updates[index].1 = bitmap;
                } else {
                    bitmap_updates.push((target, bitmap));
                }
                if bitmap_updates.len() + 2 > MAX_TRANSACTION_BLOCKS {
                    return Err(Error::TransactionTooLarge);
                }
            }
        }
        if remaining != 0 {
            return Err(Error::NoSpace);
        }
        Ok(extents)
    }

    fn allocate_metadata_block<B: BlockDevice>(
        &self,
        device: &mut B,
        bitmap_updates: &mut Vec<(u64, [u8; BLOCK_SIZE])>,
    ) -> Result<u64, Error> {
        let mut allocated = self.allocate_data_extents(device, 0, 1, bitmap_updates)?;
        Ok(allocated.pop().ok_or(Error::NoSpace)?.physical_start)
    }

    fn load_extents<B: BlockDevice>(
        &self,
        device: &mut B,
        inode: &Inode,
    ) -> Result<Vec<Extent>, Error> {
        let mut extents = Vec::with_capacity(inode.extent_count as usize + MAX_EXTENT_TREE_EXTENTS);
        extents.extend_from_slice(&inode.extents[..inode.extent_count as usize]);
        if inode.extent_tree_root != 0 {
            let mut node = [0u8; BLOCK_SIZE];
            read_block(
                device,
                self.partition_start_lba,
                inode.extent_tree_root,
                &mut node,
            )?;
            if &node[..4] != EXTENT_TREE_MAGIC
                || get_u16(&node, 4)? != 1
                || get_u16(&node, 6)? != 0
                || node[10..16].iter().any(|byte| *byte != 0)
                || get_u64(&node, 16)? != inode.number
                || get_u64(&node, 24)? != inode.generation
                || get_u64(&node, 32)? != 0
                || node[40..EXTENT_TREE_HEADER_SIZE]
                    .iter()
                    .any(|byte| *byte != 0)
            {
                return Err(Error::CorruptMetadata);
            }
            let count = get_u16(&node, 8)? as usize;
            if count == 0 || count > MAX_EXTENT_TREE_EXTENTS {
                return Err(Error::CorruptMetadata);
            }
            let relative = inode
                .extent_tree_root
                .checked_sub(self.superblock.geometry.data_start)
                .ok_or(Error::CorruptMetadata)?;
            let bitmap_index = relative / (BLOCK_SIZE * 8) as u64;
            let bit = (relative % (BLOCK_SIZE * 8) as u64) as usize;
            let mut allocation_bitmap = [0u8; BLOCK_SIZE];
            read_block(
                device,
                self.partition_start_lba,
                self.superblock.geometry.block_bitmap_start + bitmap_index,
                &mut allocation_bitmap,
            )?;
            if allocation_bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                return Err(Error::CorruptMetadata);
            }
            let stored = get_u32(&node, BLOCK_SIZE - 4)?;
            let mut checked = node;
            checked[BLOCK_SIZE - 4..].fill(0);
            if crc32c(&checked) != stored {
                return Err(Error::CorruptMetadata);
            }
            for index in 0..count {
                let offset = EXTENT_TREE_HEADER_SIZE + index * EXTENT_TREE_ENTRY_SIZE;
                if node[offset + 20..offset + 24].iter().any(|byte| *byte != 0) {
                    return Err(Error::CorruptMetadata);
                }
                extents.push(Extent {
                    logical_start: get_u64(&node, offset)?,
                    physical_start: get_u64(&node, offset + 8)?,
                    block_count: get_u32(&node, offset + 16)?,
                });
            }
            let used_end = EXTENT_TREE_HEADER_SIZE + count * EXTENT_TREE_ENTRY_SIZE;
            if node[used_end..BLOCK_SIZE - 4].iter().any(|byte| *byte != 0) {
                return Err(Error::CorruptMetadata);
            }
        } else if inode.extent_tree_height != 0 || inode.extent_tree_nodes != 0 {
            return Err(Error::CorruptMetadata);
        }
        if (extents.len() > 4) != (inode.extent_tree_root != 0) {
            return Err(Error::CorruptMetadata);
        }
        let mut logical_end = 0u64;
        let mut allocated = 0u64;
        let bits_per_bitmap_block = (BLOCK_SIZE * 8) as u64;
        for (index, extent) in extents.iter().enumerate() {
            if extent.block_count == 0
                || extent.logical_start != logical_end
                || extent.physical_start < self.superblock.geometry.data_start
            {
                return Err(Error::CorruptMetadata);
            }
            let physical_end = extent
                .physical_start
                .checked_add(u64::from(extent.block_count))
                .ok_or(Error::ArithmeticOverflow)?;
            if physical_end > self.superblock.geometry.backup_superblock
                || (inode.extent_tree_root >= extent.physical_start
                    && inode.extent_tree_root < physical_end)
            {
                return Err(Error::CorruptMetadata);
            }

            let relative_start = extent
                .physical_start
                .checked_sub(self.superblock.geometry.data_start)
                .ok_or(Error::CorruptMetadata)?;
            let relative_end = physical_end
                .checked_sub(self.superblock.geometry.data_start)
                .ok_or(Error::CorruptMetadata)?;
            let first_bitmap = relative_start / bits_per_bitmap_block;
            let last_bitmap = (relative_end - 1) / bits_per_bitmap_block;
            for bitmap_index in first_bitmap..=last_bitmap {
                let bitmap_start = bitmap_index
                    .checked_mul(bits_per_bitmap_block)
                    .ok_or(Error::ArithmeticOverflow)?;
                let bitmap_end = bitmap_start
                    .checked_add(bits_per_bitmap_block)
                    .ok_or(Error::ArithmeticOverflow)?;
                let bitmap_block = self
                    .superblock
                    .geometry
                    .block_bitmap_start
                    .checked_add(bitmap_index)
                    .ok_or(Error::ArithmeticOverflow)?;
                let mut bitmap = [0u8; BLOCK_SIZE];
                read_block(device, self.partition_start_lba, bitmap_block, &mut bitmap)?;
                let first_bit = relative_start.max(bitmap_start) - bitmap_start;
                let end_bit = relative_end.min(bitmap_end) - bitmap_start;
                for bit in first_bit..end_bit {
                    let bit = bit as usize;
                    if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                        return Err(Error::CorruptMetadata);
                    }
                }
            }

            for previous in &extents[..index] {
                let previous_end = previous
                    .physical_start
                    .checked_add(u64::from(previous.block_count))
                    .ok_or(Error::ArithmeticOverflow)?;
                if extent.physical_start < previous_end && previous.physical_start < physical_end {
                    return Err(Error::CorruptMetadata);
                }
            }
            logical_end = logical_end
                .checked_add(u64::from(extent.block_count))
                .ok_or(Error::ArithmeticOverflow)?;
            allocated = allocated
                .checked_add(u64::from(extent.block_count))
                .ok_or(Error::ArithmeticOverflow)?;
        }
        if allocated != inode.allocated_blocks
            || inode.size
                > allocated
                    .checked_mul(BLOCK_SIZE as u64)
                    .ok_or(Error::ArithmeticOverflow)?
        {
            return Err(Error::CorruptMetadata);
        }
        Ok(extents)
    }

    /// Rejects inconsistent allocation metadata before a mounted volume can be used.
    pub(super) fn validate_allocated_extents<B: BlockDevice>(
        &self,
        device: &mut B,
    ) -> Result<(), Error> {
        let geometry = self.superblock.geometry;
        let bits_per_bitmap_block = (BLOCK_SIZE * 8) as u64;
        let inodes_per_table_block = (BLOCK_SIZE / INODE_SIZE) as u64;
        let mut cached_table_block = None;
        let mut inode_table = [0u8; BLOCK_SIZE];

        for bitmap_index in 0..geometry.inode_bitmap_blocks {
            let bitmap_block = geometry
                .inode_bitmap_start
                .checked_add(bitmap_index)
                .ok_or(Error::ArithmeticOverflow)?;
            let mut inode_bitmap = [0u8; BLOCK_SIZE];
            read_block(
                device,
                self.partition_start_lba,
                bitmap_block,
                &mut inode_bitmap,
            )?;

            for bit_index in 0..bits_per_bitmap_block {
                let inode_number = bitmap_index
                    .checked_mul(bits_per_bitmap_block)
                    .and_then(|base| base.checked_add(bit_index))
                    .ok_or(Error::ArithmeticOverflow)?;
                if inode_number == 0 || inode_number >= geometry.inode_count {
                    break;
                }
                let bit = bit_index as usize;
                if inode_bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
                    continue;
                }

                let table_block = inode_number / inodes_per_table_block;
                if cached_table_block != Some(table_block) {
                    let target = geometry
                        .inode_table_start
                        .checked_add(table_block)
                        .ok_or(Error::ArithmeticOverflow)?;
                    read_block(
                        device,
                        self.partition_start_lba,
                        target,
                        &mut inode_table,
                    )?;
                    cached_table_block = Some(table_block);
                }

                let within = (inode_number % inodes_per_table_block) as usize * INODE_SIZE;
                let mut encoded = [0u8; INODE_SIZE];
                encoded.copy_from_slice(&inode_table[within..within + INODE_SIZE]);
                let inode = Inode::decode(
                    &encoded,
                    geometry.data_start,
                    geometry.backup_superblock,
                )?;
                if inode.number != inode_number {
                    return Err(Error::CorruptMetadata);
                }
                self.load_extents(device, &inode)?;
            }
        }
        Ok(())
    }

    fn encode_extent_node(
        &self,
        inode: &Inode,
        extents: &[Extent],
    ) -> Result<[u8; BLOCK_SIZE], Error> {
        if extents.is_empty() || extents.len() > MAX_EXTENT_TREE_EXTENTS {
            return Err(Error::TooFragmented);
        }
        let mut node = [0u8; BLOCK_SIZE];
        node[..4].copy_from_slice(EXTENT_TREE_MAGIC);
        put_u16(&mut node, 4, 1);
        put_u16(&mut node, 6, 0);
        put_u16(&mut node, 8, extents.len() as u16);
        put_u64(&mut node, 16, inode.number);
        put_u64(&mut node, 24, inode.generation);
        for (index, extent) in extents.iter().enumerate() {
            let offset = EXTENT_TREE_HEADER_SIZE + index * EXTENT_TREE_ENTRY_SIZE;
            put_u64(&mut node, offset, extent.logical_start);
            put_u64(&mut node, offset + 8, extent.physical_start);
            put_u32(&mut node, offset + 16, extent.block_count);
        }
        let crc = crc32c(&node);
        put_u32(&mut node, BLOCK_SIZE - 4, crc);
        Ok(node)
    }

    fn set_extent_list(
        &self,
        inode: &mut Inode,
        extents: &[Extent],
        tree_root: u64,
    ) -> Result<Option<[u8; BLOCK_SIZE]>, Error> {
        if extents.len() > 4 + MAX_EXTENT_TREE_EXTENTS {
            return Err(Error::TooFragmented);
        }
        inode.extents = [Extent::default(); 4];
        let inline_count = extents.len().min(4);
        inode.extents[..inline_count].copy_from_slice(&extents[..inline_count]);
        inode.extent_count = inline_count as u16;
        if extents.len() > 4 {
            if tree_root == 0 {
                return Err(Error::CorruptMetadata);
            }
            inode.extent_tree_root = tree_root;
            inode.extent_tree_height = 1;
            inode.extent_tree_nodes = 1;
            Ok(Some(self.encode_extent_node(inode, &extents[4..])?))
        } else {
            inode.extent_tree_root = 0;
            inode.extent_tree_height = 0;
            inode.extent_tree_nodes = 0;
            Ok(None)
        }
    }

    fn physical_block_in_extents(extents: &[Extent], logical: u64) -> Result<u64, Error> {
        for extent in extents {
            let end = extent
                .logical_start
                .checked_add(u64::from(extent.block_count))
                .ok_or(Error::ArithmeticOverflow)?;
            if logical >= extent.logical_start && logical < end {
                return extent
                    .physical_start
                    .checked_add(logical - extent.logical_start)
                    .ok_or(Error::ArithmeticOverflow);
            }
        }
        Err(Error::CorruptMetadata)
    }

    fn read_inode<B: BlockDevice>(&self, device: &mut B, number: u64) -> Result<Inode, Error> {
        let g = self.superblock.geometry;
        if number == 0 || number >= g.inode_count {
            return Err(Error::CorruptMetadata);
        }
        let bits_per_block = (BLOCK_SIZE * 8) as u64;
        let bitmap_block = number / bits_per_block;
        let bit = (number % bits_per_block) as usize;
        let mut bitmap = [0u8; BLOCK_SIZE];
        read_block(
            device,
            self.partition_start_lba,
            g.inode_bitmap_start + bitmap_block,
            &mut bitmap,
        )?;
        if bitmap[bit / 8] & (1 << (bit % 8)) == 0 {
            return Err(Error::NotFound);
        }

        let byte_offset = number
            .checked_mul(INODE_SIZE as u64)
            .ok_or(Error::ArithmeticOverflow)?;
        let table_block = byte_offset / BLOCK_SIZE as u64;
        let within = (byte_offset % BLOCK_SIZE as u64) as usize;
        let mut table = [0u8; BLOCK_SIZE];
        read_block(
            device,
            self.partition_start_lba,
            g.inode_table_start + table_block,
            &mut table,
        )?;
        let mut encoded = [0u8; INODE_SIZE];
        encoded.copy_from_slice(&table[within..within + INODE_SIZE]);
        let inode = Inode::decode(&encoded, g.data_start, g.backup_superblock)?;
        if inode.number != number {
            return Err(Error::CorruptMetadata);
        }
        Ok(inode)
    }

    fn read_data_block<B: BlockDevice>(
        &self,
        device: &mut B,
        inode: &Inode,
        logical_block: u64,
        output: &mut [u8; BLOCK_SIZE],
    ) -> Result<(), Error> {
        let extents = self.load_extents(device, inode)?;
        let physical = Self::physical_block_in_extents(&extents, logical_block)?;
        read_block(device, self.partition_start_lba, physical, output)
    }

    fn lookup_child<B: BlockDevice>(
        &self,
        device: &mut B,
        parent: &Inode,
        name: &str,
    ) -> Result<Inode, Error> {
        if parent.kind != 2 {
            return Err(Error::NotDirectory);
        }
        let block_count = div_ceil(parent.size, BLOCK_SIZE as u64)?;
        let mut found = None;
        for logical in 0..block_count {
            let mut block = [0u8; BLOCK_SIZE];
            self.read_data_block(device, parent, logical, &mut block)?;
            let mut offset = 0usize;
            while offset + DIRECTORY_HEADER_SIZE <= BLOCK_SIZE {
                match parse_directory_record(&block, offset)? {
                    Some(record) => {
                        if record.name == name {
                            if found.is_some() {
                                return Err(Error::CorruptMetadata);
                            }
                            found = Some((record.inode, record.generation, record.kind));
                        }
                        offset += record.record_length as usize;
                    }
                    None => break,
                }
            }
        }
        let (number, generation, kind) = found.ok_or(Error::NotFound)?;
        let inode = self.read_inode(device, number)?;
        if inode.generation != generation || inode.kind != kind {
            return Err(Error::CorruptMetadata);
        }
        Ok(inode)
    }

    fn resolve_path<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<Inode, Error> {
        if path.is_empty() || path.len() > 255 || path.contains(&0) {
            return Err(Error::InvalidPath);
        }
        let path = core::str::from_utf8(path).map_err(|_| Error::InvalidPath)?;
        let trailing_separator = path.len() > 1 && path.ends_with('/');
        let mut current = self.read_inode(device, ROOT_INODE)?;
        for component in path.split('/') {
            if component.is_empty() || component == "." {
                continue;
            }
            if component == ".." {
                current = self.read_inode(device, current.parent)?;
                continue;
            }
            if current.kind != 2 {
                return Err(Error::NotDirectory);
            }
            current = self.lookup_child(device, &current, component)?;
        }
        if trailing_separator && current.kind != 2 {
            return Err(Error::NotDirectory);
        }
        Ok(current)
    }

    pub fn open<B: BlockDevice>(&self, device: &mut B, path: &[u8]) -> Result<File, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind == 2 {
            return Err(Error::IsDirectory);
        }
        Ok(File {
            inode: inode.number,
            generation: inode.generation,
            position: 0,
            size: inode.size,
        })
    }

    pub fn open_directory_cursor<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<DirectoryCursor, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind != 2 {
            return Err(Error::NotDirectory);
        }
        Ok(DirectoryCursor {
            inode: inode.number,
            generation: inode.generation,
            offset: 0,
        })
    }

    pub fn next_directory_entry<B: BlockDevice>(
        &self,
        device: &mut B,
        cursor: &mut DirectoryCursor,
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
                    cursor.offset = cursor
                        .offset
                        .checked_add(record.record_length as u64)
                        .ok_or(Error::ArithmeticOverflow)?;
                    let inode = self.read_inode(device, record.inode)?;
                    if inode.generation != record.generation || inode.kind != record.kind {
                        return Err(Error::CorruptMetadata);
                    }
                    return Ok(Some(DirectoryEntryInfo {
                        name: String::from(record.name),
                        short_name: [0; 11],
                        attributes: if inode.kind == 2 {
                            DIRECTORY_ATTRIBUTE
                        } else {
                            ARCHIVE_ATTRIBUTE
                        },
                        size: inode.size.min(u32::MAX as u64) as u32,
                    }));
                }
                None => {
                    let block_count = div_ceil(directory.size, BLOCK_SIZE as u64)?;
                    cursor.offset = if logical + 1 < block_count {
                        (logical + 1) * BLOCK_SIZE as u64
                    } else {
                        directory.size
                    };
                }
            }
        }
        Ok(None)
    }

    pub fn read<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        output: &mut [u8],
    ) -> Result<usize, Error> {
        let inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation {
            return Err(Error::NotFound);
        }
        if inode.kind != 1 {
            return Err(Error::IsDirectory);
        }
        if file.position >= inode.size || output.is_empty() {
            return Ok(0);
        }
        let available = inode.size - file.position;
        let mut remaining = available.min(output.len() as u64) as usize;
        let mut written = 0usize;
        while remaining != 0 {
            let logical = file.position / BLOCK_SIZE as u64;
            let within = (file.position % BLOCK_SIZE as u64) as usize;
            let count = remaining.min(BLOCK_SIZE - within);
            let mut block = [0u8; BLOCK_SIZE];
            self.read_data_block(device, &inode, logical, &mut block)?;
            output[written..written + count].copy_from_slice(&block[within..within + count]);
            file.position = file
                .position
                .checked_add(count as u64)
                .ok_or(Error::ArithmeticOverflow)?;
            written += count;
            remaining -= count;
        }
        Ok(written)
    }

    pub fn seek<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
        position: u64,
    ) -> Result<(), Error> {
        let inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation {
            return Err(Error::NotFound);
        }
        if position > inode.size {
            return Err(Error::InvalidSeek);
        }
        file.position = position;
        Ok(())
    }

    pub fn refresh_file<B: BlockDevice>(
        &self,
        device: &mut B,
        file: &mut File,
    ) -> Result<(), Error> {
        let inode = self.read_inode(device, file.inode)?;
        if inode.generation != file.generation {
            return Err(Error::NotFound);
        }
        file.size = inode.size;
        if file.position > inode.size {
            file.position = inode.size;
        }
        Ok(())
    }

    pub fn file_identity<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<ObjectIdentity, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind == 2 {
            return Err(Error::IsDirectory);
        }
        Ok(ObjectIdentity {
            filesystem_uuid: self.superblock.uuid,
            inode: inode.number,
            generation: inode.generation,
        })
    }

    pub fn directory_identity<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<ObjectIdentity, Error> {
        let inode = self.resolve_path(device, path)?;
        if inode.kind != 2 {
            return Err(Error::NotDirectory);
        }
        Ok(ObjectIdentity {
            filesystem_uuid: self.superblock.uuid,
            inode: inode.number,
            generation: inode.generation,
        })
    }

    pub fn directory_is_ancestor_or_equal<B: BlockDevice>(
        &self,
        device: &mut B,
        ancestor_path: &[u8],
        candidate_path: &[u8],
    ) -> Result<bool, Error> {
        let ancestor = self.resolve_path(device, ancestor_path)?;
        let mut candidate = self.resolve_path(device, candidate_path)?;
        if ancestor.kind != 2 || candidate.kind != 2 {
            return Err(Error::NotDirectory);
        }
        loop {
            if candidate.number == ancestor.number && candidate.generation == ancestor.generation {
                return Ok(true);
            }
            if candidate.number == ROOT_INODE {
                return Ok(false);
            }
            candidate = self.read_inode(device, candidate.parent)?;
            if candidate.kind != 2 {
                return Err(Error::CorruptMetadata);
            }
        }
    }

    pub fn inode_info<B: BlockDevice>(
        &self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(u64, u64, u8), Error> {
        let inode = self.resolve_path(device, path)?;
        Ok((inode.number, inode.size, inode.kind))
    }
}

fn destination_parent_path(destination: &[u8]) -> Result<&[u8], Error> {
    if destination.is_empty() || destination.len() > 255 || destination.contains(&0) {
        return Err(Error::InvalidPath);
    }
    let text = core::str::from_utf8(destination).map_err(|_| Error::InvalidPath)?;
    match text.rsplit_once('/') {
        Some(("", _)) => Ok(b"/"),
        Some((parent, _)) => Ok(parent.as_bytes()),
        None => Ok(b"/"),
    }
}
