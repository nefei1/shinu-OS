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

const OPEN_FILE_CAPACITY: usize = 64;

#[derive(Clone, Copy)]
struct OpenFileEntry {
    active: bool,
    directory_sector: u64,
    directory_offset: usize,
}

impl OpenFileEntry {
    const EMPTY: Self = Self {
        active: false,
        directory_sector: 0,
        directory_offset: 0,
    };
}

struct OpenFileRegistry(UnsafeCell<[OpenFileEntry; OPEN_FILE_CAPACITY]>);

// Access is serialized by OPEN_FILES_LOCK.
unsafe impl Sync for OpenFileRegistry {}

static OPEN_FILES: OpenFileRegistry =
    OpenFileRegistry(UnsafeCell::new([OpenFileEntry::EMPTY; OPEN_FILE_CAPACITY]));
static OPEN_FILES_LOCK: AtomicBool = AtomicBool::new(false);

struct OpenFilesLockGuard {
    _preemption: crate::scheduler::PreemptionGuard,
}

impl OpenFilesLockGuard {
    fn acquire() -> Self {
        let preemption = crate::scheduler::PreemptionGuard::new();
        while OPEN_FILES_LOCK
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

impl Drop for OpenFilesLockGuard {
    fn drop(&mut self) {
        OPEN_FILES_LOCK.store(false, Ordering::Release);
    }
}

fn find_free_open_file_slot() -> Result<usize, VfsError> {
    let _guard = OpenFilesLockGuard::acquire();
    let entries = unsafe { &*OPEN_FILES.0.get() };
    entries
        .iter()
        .position(|entry| !entry.active)
        .ok_or(VfsError::TooManyOpenFiles)
}

fn register_open_file(inner: fat32::File, slot: usize) -> File {
    let _guard = OpenFilesLockGuard::acquire();
    let (directory_sector, directory_offset) = inner.directory_identity();
    let entries = unsafe { &mut *OPEN_FILES.0.get() };
    entries[slot] = OpenFileEntry {
        active: true,
        directory_sector,
        directory_offset,
    };
    File {
        inner,
        registry_slot: slot,
    }
}

fn is_file_open(identity: (u64, usize)) -> bool {
    let _guard = OpenFilesLockGuard::acquire();
    let entries = unsafe { &*OPEN_FILES.0.get() };
    entries.iter().any(|entry| {
        entry.active
            && entry.directory_sector == identity.0
            && entry.directory_offset == identity.1
    })
}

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
    Busy,
    TooManyOpenFiles,
}

pub struct File {
    inner: fat32::File,
    registry_slot: usize,
}

impl Drop for File {
    fn drop(&mut self) {
        let _guard = OpenFilesLockGuard::acquire();
        let entries = unsafe { &mut *OPEN_FILES.0.get() };
        entries[self.registry_slot] = OpenFileEntry::EMPTY;
    }
}

impl File {
    /// Returns the most recently synchronized size. Call refresh to observe changes
    /// made through another handle.
    pub const fn size(&self) -> u64 {
        self.inner.size()
    }

    pub const fn position(&self) -> u64 {
        self.inner.position()
    }

    pub fn rewind(&mut self) {
        self.inner.rewind();
    }

    /// Refreshes cached file metadata after another handle may have changed the file.
    pub fn refresh(&mut self) -> Result<(), VfsError> {
        let _guard = VfsLockGuard::acquire();
        if !MOUNTED.load(Ordering::Acquire) {
            return Err(VfsError::NotMounted);
        }

        let volume = unsafe { &*MOUNT.0.get() }
            .as_ref()
            .ok_or(VfsError::NotMounted)?;
        let mut device = VirtioBlockDevice;
        volume
            .refresh_file(&mut device, &mut self.inner)
            .map_err(VfsError::Fat32)
    }

    /// Changes the file length and updates its FAT32 cluster chain.
    pub fn set_len(&mut self, new_size: u64) -> Result<(), VfsError> {
        let _guard = VfsLockGuard::acquire();
        if !MOUNTED.load(Ordering::Acquire) {
            return Err(VfsError::NotMounted);
        }

        let volume = unsafe { &*MOUNT.0.get() }
            .as_ref()
            .ok_or(VfsError::NotMounted)?;
        let mut device = VirtioBlockDevice;
        volume
            .set_len(&mut device, &mut self.inner, new_size)
            .map_err(VfsError::Fat32)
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

    let slot = find_free_open_file_slot()?;
    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let inner = volume.open(&mut device, path).map_err(VfsError::Fat32)?;
    Ok(register_open_file(inner, slot))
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

    let slot = find_free_open_file_slot()?;
    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let inner = volume.create(&mut device, path).map_err(VfsError::Fat32)?;
    Ok(register_open_file(inner, slot))
}

/// Copies a file to a new path while holding the VFS operation lock.
/// The destination is removed if any read or write fails.
pub fn copy(source_path: &[u8], destination_path: &[u8]) -> Result<u64, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let mut source = volume
        .open(&mut device, source_path)
        .map_err(VfsError::Fat32)?;
    let mut destination = volume
        .create(&mut device, destination_path)
        .map_err(VfsError::Fat32)?;

    let result = (|| {
        let expected_size = source.size();
        let mut copied = 0u64;
        let mut buffer = [0u8; 512];

        while copied < expected_size {
            let count = usize::try_from((expected_size - copied).min(buffer.len() as u64))
                .map_err(|_| VfsError::Fat32(Fat32Error::FileTooLarge))?;
            let bytes_read = volume
                .read(&mut device, &mut source, &mut buffer[..count])
                .map_err(VfsError::Fat32)?;
            if bytes_read == 0 {
                return Err(VfsError::Fat32(Fat32Error::CorruptVolume));
            }

            let bytes_written = volume
                .write(&mut device, &mut destination, &buffer[..bytes_read])
                .map_err(VfsError::Fat32)?;
            if bytes_written != bytes_read {
                return Err(VfsError::Fat32(Fat32Error::CorruptVolume));
            }

            copied = copied
                .checked_add(bytes_written as u64)
                .ok_or(VfsError::Fat32(Fat32Error::FileTooLarge))?;
        }

        if copied != expected_size || destination.size() != expected_size {
            return Err(VfsError::Fat32(Fat32Error::CorruptVolume));
        }

        Ok(copied)
    })();

    if result.is_err() {
        drop(destination);
        drop(source);
        let _ = volume.remove_file(&mut device, destination_path);
    }

    result
}

/// Appends bytes at the current EOF while holding the VFS operation lock.
pub fn append(file: &mut File, input: &[u8]) -> Result<usize, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    volume
        .append(&mut device, &mut file.inner, input)
        .map_err(VfsError::Fat32)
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

/// Renames a file or directory within its current parent directory.
pub fn rename(source: &[u8], destination: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &*MOUNT.0.get() }
        .as_ref()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;

    match volume.file_identity(&mut device, source) {
        Ok(identity) if is_file_open(identity) => return Err(VfsError::Busy),
        Ok(_) | Err(Fat32Error::IsDirectory) => {}
        Err(error) => return Err(VfsError::Fat32(error)),
    }

    volume
        .rename(&mut device, source, destination)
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
    let identity = volume
        .file_identity(&mut device, path)
        .map_err(VfsError::Fat32)?;
    if is_file_open(identity) {
        return Err(VfsError::Busy);
    }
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

