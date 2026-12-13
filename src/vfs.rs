use alloc::string::String;

use core::{
    cell::UnsafeCell,
    hint::spin_loop,
    sync::atomic::{AtomicBool, Ordering},
};

use crate::{
    block::{BlockDevice, BlockError},
    directory_abi,
    fat32::{self, Fat32Error},
    jfs,
    open_handle_abi::{self, OpenHandleRecord},
    partition::{self, PartitionError},
    partition_provision::{self, ProvisionError, ProvisioningInfo, ProvisioningPlan},
    virtio_blk::VirtioBlockDevice,
};

enum MountedVolume {
    Fat32(fat32::Volume),
    Jfs(jfs::Volume),
}

struct MountCell(UnsafeCell<Option<MountedVolume>>);

// The volume is stored behind UnsafeCell. Every post-publication access that can
// touch it is serialized by VFS_LOCK.
unsafe impl Sync for MountCell {}

static MOUNT: MountCell = MountCell(UnsafeCell::new(None));
static MOUNTED: AtomicBool = AtomicBool::new(false);
static VFS_LOCK: AtomicBool = AtomicBool::new(false);

const OPEN_FILE_CAPACITY: usize = 64;

const OPEN_DIRECTORY_CAPACITY: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FileIdentity {
    Fat32 {
        directory_sector: u64,
        directory_offset: usize,
    },
    Jfs(jfs::ObjectIdentity),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryIdentity {
    Fat32(u32),
    Jfs(jfs::ObjectIdentity),
}

#[derive(Clone, Copy)]
struct OpenFileEntry {
    active: bool,
    identity: Option<FileIdentity>,
    owner_pid: u64,
    access: u8,
}

impl OpenFileEntry {
    const EMPTY: Self = Self {
        active: false,
        identity: None,
        owner_pid: 0,
        access: 0,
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

#[derive(Clone, Copy)]
struct OpenDirectoryEntry {
    active: bool,
    identity: Option<DirectoryIdentity>,
    owner_pid: u64,
    access: u8,
}

impl OpenDirectoryEntry {
    const EMPTY: Self = Self {
        active: false,
        identity: None,
        owner_pid: 0,
        access: 0,
    };
}

struct OpenDirectoryRegistry(UnsafeCell<[OpenDirectoryEntry; OPEN_DIRECTORY_CAPACITY]>);

// Access is serialized by OPEN_DIRECTORIES_LOCK.
unsafe impl Sync for OpenDirectoryRegistry {}

static OPEN_DIRECTORIES: OpenDirectoryRegistry = OpenDirectoryRegistry(UnsafeCell::new(
    [OpenDirectoryEntry::EMPTY; OPEN_DIRECTORY_CAPACITY],
));
static OPEN_DIRECTORIES_LOCK: AtomicBool = AtomicBool::new(false);

struct OpenDirectoriesLockGuard {
    _preemption: crate::scheduler::PreemptionGuard,
}

impl OpenDirectoriesLockGuard {
    fn acquire() -> Self {
        let preemption = crate::scheduler::PreemptionGuard::new();
        while OPEN_DIRECTORIES_LOCK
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

impl Drop for OpenDirectoriesLockGuard {
    fn drop(&mut self) {
        OPEN_DIRECTORIES_LOCK.store(false, Ordering::Release);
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

fn find_free_open_directory_slot() -> Result<usize, VfsError> {
    let _guard = OpenDirectoriesLockGuard::acquire();
    let entries = unsafe { &*OPEN_DIRECTORIES.0.get() };
    entries
        .iter()
        .position(|entry| !entry.active)
        .ok_or(VfsError::TooManyOpenFiles)
}

fn register_open_file(
    inner: FileInner,
    identity: FileIdentity,
    slot: usize,
    owner_pid: u64,
    access: u8,
) -> File {
    let _guard = OpenFilesLockGuard::acquire();
    let entries = unsafe { &mut *OPEN_FILES.0.get() };
    entries[slot] = OpenFileEntry {
        active: true,
        identity: Some(identity),
        owner_pid,
        access,
    };
    File {
        inner,
        registry_slot: slot,
    }
}

fn register_open_directory(
    cursor: DirectoryCursorInner,
    identity: DirectoryIdentity,
    slot: usize,
    owner_pid: u64,
    access: u8,
) -> Directory {
    let _guard = OpenDirectoriesLockGuard::acquire();
    let entries = unsafe { &mut *OPEN_DIRECTORIES.0.get() };
    entries[slot] = OpenDirectoryEntry {
        active: true,
        identity: Some(identity),
        owner_pid,
        access,
    };
    crate::serial_write(b"SHINU_VFS_DIRECTORY_REGISTER_SLOT=");
    crate::serial_write_u64(slot as u64);
    crate::serial_write(b"\r\n");
    Directory {
        cursor,
        registry_slot: slot,
    }
}

fn is_file_open(identity: FileIdentity) -> bool {
    let _guard = OpenFilesLockGuard::acquire();
    let entries = unsafe { &*OPEN_FILES.0.get() };
    entries
        .iter()
        .any(|entry| entry.active && entry.identity == Some(identity))
}

fn is_directory_open(identity: DirectoryIdentity) -> bool {
    let _guard = OpenDirectoriesLockGuard::acquire();
    let entries = unsafe { &*OPEN_DIRECTORIES.0.get() };
    entries
        .iter()
        .any(|entry| entry.active && entry.identity == Some(identity))
}

impl FileInner {
    fn size(&self) -> u64 {
        match self {
            Self::Fat32(file) => u64::from(file.size()),
            Self::Jfs(file) => file.size(),
        }
    }
    fn position(&self) -> u64 {
        match self {
            Self::Fat32(file) => file.position(),
            Self::Jfs(file) => file.position(),
        }
    }
    fn rewind(&mut self) {
        match self {
            Self::Fat32(file) => file.rewind(),
            Self::Jfs(file) => file.rewind(),
        }
    }
    fn identity(&self, volume: &MountedVolume) -> FileIdentity {
        match (self, volume) {
            (Self::Fat32(file), MountedVolume::Fat32(_)) => {
                let (directory_sector, directory_offset) = file.directory_identity();
                FileIdentity::Fat32 {
                    directory_sector,
                    directory_offset,
                }
            }
            (Self::Jfs(file), MountedVolume::Jfs(volume)) => {
                FileIdentity::Jfs(file.identity(volume.superblock().uuid))
            }
            _ => unreachable!("VFS file handle and mounted filesystem differ"),
        }
    }
}

impl DirectoryCursorInner {
    fn identity(&self, volume: &MountedVolume) -> DirectoryIdentity {
        match (self, volume) {
            (Self::Fat32(cursor), MountedVolume::Fat32(_)) => {
                DirectoryIdentity::Fat32(cursor.directory_cluster())
            }
            (Self::Jfs(cursor), MountedVolume::Jfs(volume)) => {
                DirectoryIdentity::Jfs(cursor.identity(volume.superblock().uuid))
            }
            _ => unreachable!("VFS directory handle and mounted filesystem differ"),
        }
    }
}

impl MountedVolume {
    fn mount_info(&self) -> MountInfo {
        match self {
            Self::Fat32(volume) => {
                let info = volume.info();
                MountInfo {
                    filesystem: FilesystemType::Fat32,
                    partition_start_lba: info.partition_start_lba,
                    total_sectors: u64::from(info.total_sectors),
                    total_bytes: u64::from(info.total_sectors) * 512,
                    free_bytes: 0,
                    read_only: false,
                    cluster_count: u64::from(info.cluster_count),
                    sectors_per_cluster: info.sectors_per_cluster,
                }
            }
            Self::Jfs(volume) => {
                let info = volume.info();
                MountInfo {
                    filesystem: FilesystemType::Jfs,
                    partition_start_lba: info.partition_start_lba,
                    total_sectors: info.total_bytes / 512,
                    total_bytes: info.total_bytes,
                    free_bytes: info.free_blocks_hint.saturating_mul(jfs::BLOCK_SIZE as u64),
                    read_only: info.read_only,
                    cluster_count: volume.superblock().geometry.data_blocks,
                    sectors_per_cluster: jfs::SECTORS_PER_BLOCK as u8,
                }
            }
        }
    }

    fn open<B: BlockDevice>(&mut self, device: &mut B, path: &[u8]) -> Result<FileInner, VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .open(device, path)
                .map(FileInner::Fat32)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume
                .open(device, path)
                .map(FileInner::Jfs)
                .map_err(VfsError::Jfs),
        }
    }

    fn create<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<FileInner, VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .create(device, path)
                .map(FileInner::Fat32)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume
                .create(device, path)
                .map(FileInner::Jfs)
                .map_err(VfsError::Jfs),
        }
    }

    fn open_directory<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<DirectoryCursorInner, VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .open_directory_cursor(device, path)
                .map(DirectoryCursorInner::Fat32)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume
                .open_directory_cursor(device, path)
                .map(DirectoryCursorInner::Jfs)
                .map_err(VfsError::Jfs),
        }
    }

    fn next_directory_entry<B: BlockDevice>(
        &mut self,
        device: &mut B,
        cursor: &mut DirectoryCursorInner,
    ) -> Result<Option<DirectoryEntryInfo>, VfsError> {
        match (self, cursor) {
            (Self::Fat32(volume), DirectoryCursorInner::Fat32(cursor)) => volume
                .next_directory_entry(device, cursor)
                .map(|entry| {
                    entry.map(|entry| DirectoryEntryInfo {
                        name: entry.name,
                        short_name: entry.short_name,
                        attributes: entry.attributes,
                        size: entry.size,
                    })
                })
                .map_err(VfsError::Fat32),
            (Self::Jfs(volume), DirectoryCursorInner::Jfs(cursor)) => volume
                .next_directory_entry(device, cursor)
                .map(|entry| {
                    entry.map(|entry| DirectoryEntryInfo {
                        name: entry.name,
                        short_name: entry.short_name,
                        attributes: entry.attributes,
                        size: entry.size,
                    })
                })
                .map_err(VfsError::Jfs),
            _ => Err(VfsError::NotMounted),
        }
    }

    fn read<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut FileInner,
        output: &mut [u8],
    ) -> Result<usize, VfsError> {
        match (self, file) {
            (Self::Fat32(volume), FileInner::Fat32(file)) => {
                volume.read(device, file, output).map_err(VfsError::Fat32)
            }
            (Self::Jfs(volume), FileInner::Jfs(file)) => {
                volume.read(device, file, output).map_err(VfsError::Jfs)
            }
            _ => Err(VfsError::NotMounted),
        }
    }

    fn write<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut FileInner,
        input: &[u8],
    ) -> Result<usize, VfsError> {
        match (self, file) {
            (Self::Fat32(volume), FileInner::Fat32(file)) => {
                volume.write(device, file, input).map_err(VfsError::Fat32)
            }
            (Self::Jfs(volume), FileInner::Jfs(file)) => {
                volume.write(device, file, input).map_err(VfsError::Jfs)
            }
            _ => Err(VfsError::NotMounted),
        }
    }

    fn append<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut FileInner,
        input: &[u8],
    ) -> Result<usize, VfsError> {
        match (self, file) {
            (Self::Fat32(volume), FileInner::Fat32(file)) => {
                volume.append(device, file, input).map_err(VfsError::Fat32)
            }
            (Self::Jfs(volume), FileInner::Jfs(file)) => {
                volume.append(device, file, input).map_err(VfsError::Jfs)
            }
            _ => Err(VfsError::NotMounted),
        }
    }

    fn refresh_file<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut FileInner,
    ) -> Result<(), VfsError> {
        match (self, file) {
            (Self::Fat32(volume), FileInner::Fat32(file)) => {
                volume.refresh_file(device, file).map_err(VfsError::Fat32)
            }
            (Self::Jfs(volume), FileInner::Jfs(file)) => {
                volume.refresh_file(device, file).map_err(VfsError::Jfs)
            }
            _ => Err(VfsError::NotMounted),
        }
    }

    fn set_len<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut FileInner,
        size: u64,
    ) -> Result<(), VfsError> {
        match (self, file) {
            (Self::Fat32(volume), FileInner::Fat32(file)) => {
                volume.set_len(device, file, size).map_err(VfsError::Fat32)
            }
            (Self::Jfs(volume), FileInner::Jfs(file)) => {
                volume.set_len(device, file, size).map_err(VfsError::Jfs)
            }
            _ => Err(VfsError::NotMounted),
        }
    }

    fn seek<B: BlockDevice>(
        &mut self,
        device: &mut B,
        file: &mut FileInner,
        position: u64,
    ) -> Result<(), VfsError> {
        match (self, file) {
            (Self::Fat32(volume), FileInner::Fat32(file)) => {
                volume.seek(device, file, position).map_err(VfsError::Fat32)
            }
            (Self::Jfs(volume), FileInner::Jfs(file)) => {
                volume.seek(device, file, position).map_err(VfsError::Jfs)
            }
            _ => Err(VfsError::NotMounted),
        }
    }

    fn create_directory<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .create_directory(device, path)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume.create_directory(device, path).map_err(VfsError::Jfs),
        }
    }

    fn rename<B: BlockDevice>(
        &mut self,
        device: &mut B,
        source: &[u8],
        destination: &[u8],
    ) -> Result<(), VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .rename(device, source, destination)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume
                .rename(device, source, destination)
                .map_err(VfsError::Jfs),
        }
    }

    fn remove_file<B: BlockDevice>(&mut self, device: &mut B, path: &[u8]) -> Result<(), VfsError> {
        match self {
            Self::Fat32(volume) => volume.remove_file(device, path).map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume.remove_file(device, path).map_err(VfsError::Jfs),
        }
    }

    fn remove_directory<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<(), VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .remove_directory(device, path)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume.remove_directory(device, path).map_err(VfsError::Jfs),
        }
    }

    fn file_identity<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<FileIdentity, VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .file_identity(device, path)
                .map(|(directory_sector, directory_offset)| FileIdentity::Fat32 {
                    directory_sector,
                    directory_offset,
                })
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume
                .file_identity(device, path)
                .map(FileIdentity::Jfs)
                .map_err(VfsError::Jfs),
        }
    }

    fn directory_identity<B: BlockDevice>(
        &mut self,
        device: &mut B,
        path: &[u8],
    ) -> Result<DirectoryIdentity, VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .directory_identity(device, path)
                .map(DirectoryIdentity::Fat32)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume
                .directory_identity(device, path)
                .map(DirectoryIdentity::Jfs)
                .map_err(VfsError::Jfs),
        }
    }

    fn directory_is_ancestor_or_equal<B: BlockDevice>(
        &mut self,
        device: &mut B,
        ancestor: &[u8],
        candidate: &[u8],
    ) -> Result<bool, VfsError> {
        match self {
            Self::Fat32(volume) => volume
                .directory_is_ancestor_or_equal(device, ancestor, candidate)
                .map_err(VfsError::Fat32),
            Self::Jfs(volume) => volume
                .directory_is_ancestor_or_equal(device, ancestor, candidate)
                .map_err(VfsError::Jfs),
        }
    }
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
pub enum FilesystemType {
    Fat32,
    Jfs,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MountInfo {
    pub filesystem: FilesystemType,
    pub partition_start_lba: u64,
    pub total_sectors: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub read_only: bool,
    pub cluster_count: u64,
    pub sectors_per_cluster: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VfsError {
    Block(BlockError),
    Partition(PartitionError),
    Fat32(Fat32Error),
    Jfs(jfs::Error),
    Provisioning(ProvisionError),
    ProvisioningIncomplete(Fat32Error),
    ProvisioningIncompleteJfs(jfs::Error),
    NotMounted,
    PermissionDenied,
    Busy,
    TooManyOpenFiles,
    DirectoryBufferTooSmall,
    CorruptVolume,
}

#[derive(Clone)]
enum DirectoryCursorInner {
    Fat32(fat32::DirectoryCursor),
    Jfs(jfs::DirectoryCursor),
}

enum FileInner {
    Fat32(fat32::File),
    Jfs(jfs::File),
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
        self.attributes & 0x10 != 0
    }
}

pub struct Directory {
    cursor: DirectoryCursorInner,
    registry_slot: usize,
}

pub struct File {
    inner: FileInner,
    registry_slot: usize,
}

impl Directory {
    pub(crate) fn registry_slot_for_debug(&self) -> usize {
        self.registry_slot
    }

    /// Returns the next owned directory entry. The VFS lock is held only for
    /// this operation, never for the lifetime of the handle.
    pub fn next_entry(&mut self) -> Result<Option<DirectoryEntryInfo>, VfsError> {
        let _guard = VfsLockGuard::acquire();
        if !MOUNTED.load(Ordering::Acquire) {
            return Err(VfsError::NotMounted);
        }
        let volume = unsafe { &mut *MOUNT.0.get() }
            .as_mut()
            .ok_or(VfsError::NotMounted)?;
        let mut device = VirtioBlockDevice;
        let registry_slot = self.registry_slot;
        let result = volume.next_directory_entry(&mut device, &mut self.cursor);
        if self.registry_slot != registry_slot {
            crate::serial_write(b"SHINU_VFS_DIRECTORY_SLOT_CHANGED_IN_NEXT_ENTRY=");
            crate::serial_write_u64(self.registry_slot as u64);
            crate::serial_write(b"\r\n");
        }
        result
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _guard = OpenDirectoriesLockGuard::acquire();
        crate::serial_write(b"SHINU_VFS_DIRECTORY_DROP_SLOT=");
        crate::serial_write_u64(self.registry_slot as u64);
        crate::serial_write(b"\r\n");
        let entries = unsafe { &mut *OPEN_DIRECTORIES.0.get() };
        let Some(entry) = entries.get_mut(self.registry_slot) else {
            // A corrupted handle must not turn process exit into a kernel panic.
            // Keep the invariant violation visible for the QEMU diagnostics.
            crate::serial_write(b"SHINU_VFS_DIRECTORY_REGISTRY_SLOT_INVALID=");
            crate::serial_write_u64(self.registry_slot as u64);
            crate::serial_write(b"\r\n");
            return;
        };
        if !entry.active {
            crate::serial_write(b"SHINU_VFS_DIRECTORY_REGISTRY_ENTRY_INACTIVE\r\n");
            return;
        }
        *entry = OpenDirectoryEntry::EMPTY;
    }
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
    pub fn size(&self) -> u64 {
        self.inner.size()
    }

    pub fn position(&self) -> u64 {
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
        let volume = unsafe { &mut *MOUNT.0.get() }
            .as_mut()
            .ok_or(VfsError::NotMounted)?;
        volume.refresh_file(&mut VirtioBlockDevice, &mut self.inner)
    }

    /// Changes the file length using the mounted filesystem's allocation rules.
    pub fn set_len(&mut self, new_size: u64) -> Result<(), VfsError> {
        let _guard = VfsLockGuard::acquire();
        if !MOUNTED.load(Ordering::Acquire) {
            return Err(VfsError::NotMounted);
        }
        let volume = unsafe { &mut *MOUNT.0.get() }
            .as_mut()
            .ok_or(VfsError::NotMounted)?;
        volume.set_len(&mut VirtioBlockDevice, &mut self.inner, new_size)
    }

    /// Moves the cursor to an existing byte position. Seeking past EOF is rejected.
    pub fn seek(&mut self, position: u64) -> Result<(), VfsError> {
        let _guard = VfsLockGuard::acquire();
        if !MOUNTED.load(Ordering::Acquire) {
            return Err(VfsError::NotMounted);
        }
        let volume = unsafe { &mut *MOUNT.0.get() }
            .as_mut()
            .ok_or(VfsError::NotMounted)?;
        volume.seek(&mut VirtioBlockDevice, &mut self.inner, position)
    }
}

/// Discovers and mounts an existing FAT32 root volume without modifying disk metadata.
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

    if let Some(partition) = partition::find_first_jfs(&mut device).map_err(VfsError::Partition)? {
        let volume = jfs::Volume::mount(&mut device, partition.start_lba, partition.sector_count)
            .map_err(VfsError::Jfs)?;
        return Ok(Some(publish_volume(MountedVolume::Jfs(volume))));
    }
    let Some(partition) = partition::find_first_fat32(&mut device).map_err(VfsError::Partition)?
    else {
        return Ok(None);
    };
    let volume = fat32::Volume::mount(&mut device, partition).map_err(VfsError::Fat32)?;
    Ok(Some(publish_volume(MountedVolume::Fat32(volume))))
}

fn generate_jfs_uuid(partition_start_lba: u64, partition_sectors: u64) -> [u8; 16] {
    let time = crate::clock::now_nanos();
    let tsc = crate::clock::read_tsc();
    let first = time ^ tsc.rotate_left(19) ^ partition_start_lba.rotate_left(7);
    let second =
        partition_sectors.rotate_right(11) ^ time.rotate_left(31) ^ tsc ^ 0x5348_494E_554A_4653;
    let mut uuid = [0u8; 16];
    uuid[..8].copy_from_slice(&first.to_le_bytes());
    uuid[8..].copy_from_slice(&second.to_le_bytes());
    if uuid.iter().all(|byte| *byte == 0) {
        uuid[0] = 1;
    }
    uuid
}

fn publish_volume(volume: MountedVolume) -> MountInfo {
    let info = volume.mount_info();
    unsafe {
        *MOUNT.0.get() = Some(volume);
    }
    MOUNTED.store(true, Ordering::Release);
    info
}

/// Read-only capacity discovery for the interactive first-run setup.
pub fn provisioning_info() -> Result<ProvisioningInfo, VfsError> {
    let mut device = VirtioBlockDevice;
    partition_provision::inspect(&mut device).map_err(VfsError::Provisioning)
}

pub fn plan_root_maximum() -> Result<ProvisioningPlan, VfsError> {
    let mut device = VirtioBlockDevice;
    partition_provision::plan_maximum(&mut device).map_err(VfsError::Provisioning)
}

pub fn plan_root_custom_gib(gib: u64) -> Result<ProvisioningPlan, VfsError> {
    let mut device = VirtioBlockDevice;
    partition_provision::plan_custom_gib(&mut device, gib).map_err(VfsError::Provisioning)
}

/// Commits the selected partition entry, formats only that extent, validates it,
/// and publishes the VFS mount only after Volume::mount succeeds.
pub fn commit_root_provisioning(plan: ProvisioningPlan) -> Result<MountInfo, VfsError> {
    if MOUNTED.load(Ordering::Acquire) {
        return mounted_info().ok_or(VfsError::NotMounted);
    }
    let mut device = VirtioBlockDevice;
    let partition =
        partition_provision::commit(&mut device, plan).map_err(VfsError::Provisioning)?;
    crate::serial_write(b"SHINU_VFS_PARTITION_ENTRY_VERIFIED\r\n");
    let uuid = generate_jfs_uuid(partition.start_lba, partition.sector_count);
    let formatted = jfs::Volume::format(
        &mut device,
        partition.start_lba,
        partition.sector_count,
        uuid,
    )
    .map_err(VfsError::ProvisioningIncompleteJfs)?;
    drop(formatted);
    crate::serial_write(b"SHINU_VFS_JFS_FORMAT_VERIFIED\r\n");
    let volume = jfs::Volume::mount(&mut device, partition.start_lba, partition.sector_count)
        .map_err(VfsError::Jfs)?;
    Ok(publish_volume(MountedVolume::Jfs(volume)))
}

pub fn mounted_info() -> Option<MountInfo> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return None;
    }

    let volume = unsafe { &*MOUNT.0.get() }.as_ref()?;
    Some(volume.mount_info())
}

/// Opens a directory stream without retaining a VFS lock or volume borrow.
pub fn open_directory(path: &[u8]) -> Result<Directory, VfsError> {
    open_directory_for_process(path, 0, open_handle_abi::ACCESS_READ)
}

/// Opens and registers a directory cursor with its process owner. PID zero is
/// reserved for kernel-owned temporary handles.
pub fn open_directory_for_process(
    path: &[u8],
    owner_pid: u64,
    access: u8,
) -> Result<Directory, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let cursor = volume.open_directory(&mut device, path)?;
    let identity = cursor.identity(volume);
    let slot = find_free_open_directory_slot()?;
    Ok(register_open_directory(
        cursor, identity, slot, owner_pid, access,
    ))
}

pub fn open(path: &[u8]) -> Result<File, VfsError> {
    open_for_process(path, 0, 0)
}

/// Opens a regular file and records its process owner and access mode.
pub fn open_for_process(path: &[u8], owner_pid: u64, access: u8) -> Result<File, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let inner = volume.open(&mut device, path)?;
    let identity = inner.identity(volume);
    let slot = find_free_open_file_slot()?;
    Ok(register_open_file(inner, identity, slot, owner_pid, access))
}

pub fn read(file: &mut File, output: &mut [u8]) -> Result<usize, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    volume.read(&mut VirtioBlockDevice, &mut file.inner, output)
}

/// Creates an empty regular file using the mounted filesystem's naming rules.
pub fn create(path: &[u8]) -> Result<File, VfsError> {
    create_for_process(path, 0, 0)
}

/// Creates a regular file and registers its returned handle with the owner.
pub fn create_for_process(path: &[u8], owner_pid: u64, access: u8) -> Result<File, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let slot = find_free_open_file_slot()?;
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let inner = volume.create(&mut VirtioBlockDevice, path)?;
    let identity = inner.identity(volume);
    Ok(register_open_file(inner, identity, slot, owner_pid, access))
}

/// Copies a file to a new path while holding the VFS operation lock.
/// The destination is removed if any read or write fails.
pub fn copy(source_path: &[u8], destination_path: &[u8]) -> Result<u64, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let mut source = volume.open(&mut device, source_path)?;
    let mut destination = volume.create(&mut device, destination_path)?;

    let result = (|| {
        let expected_size = source.size();
        let mut copied = 0u64;
        let mut buffer = [0u8; 512];
        while copied < expected_size {
            let count = usize::try_from((expected_size - copied).min(buffer.len() as u64))
                .map_err(|_| VfsError::CorruptVolume)?;
            let bytes_read = volume.read(&mut device, &mut source, &mut buffer[..count])?;
            if bytes_read == 0 {
                return Err(VfsError::CorruptVolume);
            }
            let bytes_written =
                volume.write(&mut device, &mut destination, &buffer[..bytes_read])?;
            if bytes_written != bytes_read {
                return Err(VfsError::CorruptVolume);
            }
            copied = copied
                .checked_add(bytes_written as u64)
                .ok_or(VfsError::CorruptVolume)?;
        }
        if copied != expected_size || destination.size() != expected_size {
            return Err(VfsError::CorruptVolume);
        }
        Ok(copied)
    })();
    if result.is_err() {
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

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    volume.append(&mut VirtioBlockDevice, &mut file.inner, input)
}

/// Writes bytes at the file handle's current position and updates filesystem metadata.
pub fn write(file: &mut File, input: &[u8]) -> Result<usize, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    volume.write(&mut VirtioBlockDevice, &mut file.inner, input)
}

/// Creates a new directory in the mounted filesystem.
pub fn create_directory(path: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    volume.create_directory(&mut VirtioBlockDevice, path)
}

/// Renames a file or directory within its current parent directory.
pub fn rename(source: &[u8], destination: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    match volume.file_identity(&mut device, source) {
        Ok(identity) if is_file_open(identity) => return Err(VfsError::Busy),
        Ok(_) => {}
        Err(VfsError::Fat32(Fat32Error::IsDirectory))
        | Err(VfsError::Jfs(jfs::Error::IsDirectory)) => {
            let identity = volume.directory_identity(&mut device, source)?;
            if is_directory_open(identity) {
                return Err(VfsError::Busy);
            }
        }
        Err(error) => return Err(error),
    }
    volume.rename(&mut device, source, destination)
}

/// Removes a regular file. Directories are rejected.
pub fn remove_file(path: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let identity = volume.file_identity(&mut device, path)?;
    if is_file_open(identity) {
        return Err(VfsError::Busy);
    }
    volume.remove_file(&mut device, path)
}

/// Removes an empty directory. Non-empty directories are never recursively
/// deleted by this primitive.
pub fn remove_directory(path: &[u8]) -> Result<(), VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let identity = volume.directory_identity(&mut device, path)?;
    if is_directory_open(identity) {
        return Err(VfsError::Busy);
    }
    volume.remove_directory(&mut device, path)
}

/// Returns direct handles for exactly one file or directory object. Filesystem
/// lookup completes before registry locks are acquired; no block I/O occurs while
/// either registry is locked. The return value is the untruncated match count.
pub fn list_open_handles(
    path: &[u8],
    output: &mut [OpenHandleRecord],
) -> Result<(usize, bool), VfsError> {
    let (file_identity, directory_identity) = {
        let _guard = VfsLockGuard::acquire();
        if !MOUNTED.load(Ordering::Acquire) {
            return Err(VfsError::NotMounted);
        }
        let volume = unsafe { &mut *MOUNT.0.get() }
            .as_mut()
            .ok_or(VfsError::NotMounted)?;
        let mut device = VirtioBlockDevice;
        match volume.directory_identity(&mut device, path) {
            Ok(identity) => (None, Some(identity)),
            Err(VfsError::Fat32(Fat32Error::NotDirectory))
            | Err(VfsError::Jfs(jfs::Error::NotDirectory)) => {
                (Some(volume.file_identity(&mut device, path)?), None)
            }
            Err(error) => return Err(error),
        }
    };

    let mut required = 0usize;
    if let Some(identity) = file_identity {
        let _guard = OpenFilesLockGuard::acquire();
        let entries = unsafe { &*OPEN_FILES.0.get() };
        for entry in entries
            .iter()
            .filter(|entry| entry.active && entry.identity == Some(identity))
        {
            if required < output.len() {
                output[required] = OpenHandleRecord {
                    process_id: entry.owner_pid,
                    kind: open_handle_abi::KIND_FILE,
                    access: entry.access,
                    reserved: [0; 6],
                };
            }
            required += 1;
        }
    }

    if let Some(identity) = directory_identity {
        let _guard = OpenDirectoriesLockGuard::acquire();
        let entries = unsafe { &*OPEN_DIRECTORIES.0.get() };
        for entry in entries
            .iter()
            .filter(|entry| entry.active && entry.identity == Some(identity))
        {
            if required < output.len() {
                output[required] = OpenHandleRecord {
                    process_id: entry.owner_pid,
                    kind: open_handle_abi::KIND_DIRECTORY,
                    access: entry.access,
                    reserved: [0; 6],
                };
            }
            required += 1;
        }
    }

    Ok((required, directory_identity.is_some()))
}

/// Resolves a directory path to its stable filesystem identity.
pub fn directory_identity(path: &[u8]) -> Result<DirectoryIdentity, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    volume.directory_identity(&mut VirtioBlockDevice, path)
}

/// Returns whether ancestor_path names the same directory as, or a parent
/// directory of, candidate_path using the mounted filesystem's stable object identity.
pub fn directory_is_ancestor_or_equal(
    ancestor_path: &[u8],
    candidate_path: &[u8],
) -> Result<bool, VfsError> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    volume.directory_is_ancestor_or_equal(&mut VirtioBlockDevice, ancestor_path, candidate_path)
}

/// Encodes as many complete Shinu directory records as fit. The cursor is
/// copied first and committed only after the entire batch has been encoded.
pub fn read_directory_batch(
    directory: &mut Directory,
    output: &mut [u8],
) -> Result<usize, VfsError> {
    if output.is_empty() || output.len() > directory_abi::MAX_BUFFER_SIZE {
        return Err(VfsError::DirectoryBufferTooSmall);
    }
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let registry_slot = directory.registry_slot;
    let mut cursor = directory.cursor.clone();
    let mut written = 0usize;

    loop {
        // Advance a candidate cursor first. If the next record does not fit,
        // leave the committed cursor before that entry for the next syscall.
        let mut next_cursor = cursor.clone();
        let Some(entry) = volume.next_directory_entry(&mut device, &mut next_cursor)? else {
            if directory.registry_slot != registry_slot {
                crate::serial_write(b"SHINU_VFS_DIRECTORY_SLOT_CHANGED_IN_BATCH_END=");
                crate::serial_write_u64(directory.registry_slot as u64);
                crate::serial_write(b"\r\n");
            }
            cursor = next_cursor;
            break;
        };
        if directory.registry_slot != registry_slot {
            crate::serial_write(b"SHINU_VFS_DIRECTORY_SLOT_CHANGED_IN_BATCH_READ=");
            crate::serial_write_u64(directory.registry_slot as u64);
            crate::serial_write(b"\r\n");
        }
        let name = entry.name.as_bytes();
        let record_length = directory_abi::aligned_record_length(name.len())
            .ok_or(VfsError::DirectoryBufferTooSmall)?;
        if record_length > output.len() - written {
            if written == 0 {
                return Err(VfsError::DirectoryBufferTooSmall);
            }
            break;
        }

        cursor = next_cursor;
        let record = &mut output[written..written + record_length];
        record.fill(0);
        record[directory_abi::RECORD_LENGTH_OFFSET..directory_abi::RECORD_LENGTH_OFFSET + 2]
            .copy_from_slice(&(record_length as u16).to_le_bytes());
        record[directory_abi::NAME_LENGTH_OFFSET..directory_abi::NAME_LENGTH_OFFSET + 2]
            .copy_from_slice(&(name.len() as u16).to_le_bytes());
        record[directory_abi::FILE_TYPE_OFFSET] = if entry.is_directory() {
            directory_abi::TYPE_DIRECTORY
        } else {
            directory_abi::TYPE_REGULAR
        };
        let size = if entry.is_directory() { 0 } else { entry.size };
        record[directory_abi::SIZE_OFFSET..directory_abi::SIZE_OFFSET + 4]
            .copy_from_slice(&size.to_le_bytes());
        record[directory_abi::NAME_OFFSET..directory_abi::NAME_OFFSET + name.len()]
            .copy_from_slice(name);
        written += record_length;
    }

    directory.cursor = cursor;
    if directory.registry_slot != registry_slot {
        crate::serial_write(b"SHINU_VFS_DIRECTORY_SLOT_CHANGED_IN_BATCH_ASSIGN=");
        crate::serial_write_u64(directory.registry_slot as u64);
        crate::serial_write(b"\r\n");
    }
    Ok(written)
}

/// Visits directory entries while holding the VFS operation lock. The callback
/// must not re-enter VFS; this preserves the original listing consistency contract.
pub fn list_directory<F>(path: &[u8], mut visitor: F) -> Result<(), VfsError>
where
    F: FnMut(DirectoryEntryInfo),
{
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let mut cursor = volume.open_directory(&mut device, path)?;
    while let Some(entry) = volume.next_directory_entry(&mut device, &mut cursor)? {
        visitor(entry);
    }
    Ok(())
}
