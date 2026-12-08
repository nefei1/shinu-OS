use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    block::{BlockError, BlockDevice},
    fat32::{self, Fat32Error},
    partition::{self, PartitionError},
    virtio_blk::VirtioBlockDevice,
};

struct MountCell(UnsafeCell<Option<fat32::Volume>>);

// The volume is written once during boot, then accessed immutably after the
// release-store to MOUNTED. No code mutates it after publication.
unsafe impl Sync for MountCell {}

static MOUNT: MountCell = MountCell(UnsafeCell::new(None));
static MOUNTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MountInfo {
    pub partition_start_lba: u64,
    pub total_sectors: u32,
    pub cluster_count: u32,
    pub sectors_per_cluster: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VfsError {
    Block(BlockError),
    Partition(PartitionError),
    Fat32(Fat32Error),
    NotMounted,
}

pub struct File {
    inner: fat32::File,
}

impl File {
    pub const fn size(&self) -> u64 {
        self.inner.size()
    }

    pub const fn position(&self) -> u64 {
        self.inner.position()
    }

    pub fn rewind(&mut self) {
        self.inner.rewind();
    }
}

/// Discovers the first primary MBR FAT32 partition and mounts it as the root
/// filesystem. The mounted volume is immutable; file position lives in handles.
pub fn initialize() -> Result<Option<MountInfo>, VfsError> {
    if MOUNTED.load(Ordering::Acquire) {
        return mounted_info().map(Some).ok_or(VfsError::NotMounted);
    }

    let mut device = VirtioBlockDevice;
    match device.info() {
        Ok(_) => {}
        Err(BlockError::NotReady) => return Ok(None),
        Err(error) => return Err(VfsError::Block(error)),
    }

    let partition = partition::find_first_fat32(&mut device)
        .map_err(VfsError::Partition)?;
    let Some(partition) = partition else {
        return Ok(None);
    };

    let volume = fat32::Volume::mount(&mut device, partition).map_err(VfsError::Fat32)?;
    let info = volume.info();
    unsafe {
        *MOUNT.0.get() = Some(volume);
    }
    MOUNTED.store(true, Ordering::Release);

    Ok(Some(MountInfo {
        partition_start_lba: info.partition_start_lba,
        total_sectors: info.total_sectors,
        cluster_count: info.cluster_count,
        sectors_per_cluster: info.sectors_per_cluster,
    }))
}

pub fn mounted_info() -> Option<MountInfo> {
    if !MOUNTED.load(Ordering::Acquire) {
        return None;
    }

    let volume = unsafe { &*MOUNT.0.get() }.as_ref()?;
    let info = volume.info();
    Some(MountInfo {
        partition_start_lba: info.partition_start_lba,
        total_sectors: info.total_sectors,
        cluster_count: info.cluster_count,
        sectors_per_cluster: info.sectors_per_cluster,
    })
}

pub fn open(path: &[u8]) -> Result<File, VfsError> {
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let inner = volume.open(&mut device, path).map_err(VfsError::Fat32)?;
    Ok(File { inner })
}

pub fn read(file: &mut File, output: &mut [u8]) -> Result<usize, VfsError> {
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    volume
        .read(&mut device, &mut file.inner, output)
        .map_err(VfsError::Fat32)
}
