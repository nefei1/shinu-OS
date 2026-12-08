use core::{
    cell::UnsafeCell,
    hint::spin_loop,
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
static VFS_LOCK: AtomicBool = AtomicBool::new(false);

struct VfsLockGuard {
    _preemption: crate::scheduler::PreemptionGuard,
}

impl VfsLockGuard {
    fn acquire() -> Self {
        let preemption = crate::scheduler::PreemptionGuard::new();
        while VFS_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
        Self {
            _preemption: preemption,
        }
    }
}

impl Drop for VfsLockGuard {
    fn drop(&mut self) {
        VFS_LOCK.store(false, Ordering::Release);
    }
}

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

    /// Moves the cursor to an existing byte position. Seeking past EOF is rejected.
    pub fn seek(&mut self, position: u64) -> Result<(), VfsError> {
        let _guard = VfsLockGuard::acquire();
        if !MOUNTED.load(Ordering::Acquire) {
            return Err(VfsError::NotMounted);
        }

        let volume = unsafe { &*MOUNT.0.get() }
            .as_ref()
            .ok_or(VfsError::NotMounted)?;
        let mut device = VirtioBlockDevice;
        volume
            .seek(&mut device, &mut self.inner, position)
            .map_err(VfsError::Fat32)
    }
}

/// Discovers the first supported MBR or GPT FAT32 partition and mounts it as the root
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
    let _guard = VfsLockGuard::acquire();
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
    let _guard = VfsLockGuard::acquire();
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

/// Creates an empty file with a VFAT long name and generated 8.3 alias when needed.
pub fn create(path: &[u8]) -> Result<File, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let inner = volume.create(&mut device, path).map_err(VfsError::Fat32)?;
    Ok(File { inner })
}

/// Writes bytes at the file handle's current position and updates its FAT32
/// allocation chain and directory entry.
pub fn write(file: &mut File, input: &[u8]) -> Result<usize, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    volume
        .write(&mut device, &mut file.inner, input)
        .map_err(VfsError::Fat32)
}


/// Creates a new directory in the mounted FAT32 volume.
pub fn create_directory(path: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    volume
        .create_directory(&mut device, path)
        .map_err(VfsError::Fat32)
}

/// Removes a regular file. Directories are rejected.
pub fn remove_file(path: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    volume
        .remove_file(&mut device, path)
        .map_err(VfsError::Fat32)
}

/// Removes an empty directory. Non-empty directories are never recursively
/// deleted by this primitive.
pub fn remove_directory(path: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    volume
        .remove_directory(&mut device, path)
        .map_err(VfsError::Fat32)
}


/// Visits the entries in a directory. The callback executes while the global
/// VFS operation lock is held and must not re-enter VFS.
pub fn list_directory<F>(
    path: &[u8],
    visitor: F,
) -> Result<(), VfsError>
where
    F: FnMut(fat32::DirectoryEntryInfo),
{
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    volume
        .visit_directory(&mut device, path, visitor)
        .map_err(VfsError::Fat32)
}

