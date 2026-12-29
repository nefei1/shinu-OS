use alloc::string::String;

#[path = "vfs_publication.rs"]
mod publication;
#[path = "vfs_temporary.rs"]
mod temporary;
use self::publication::{PathState, PublicationOps, PublicationOutcome};
use self::temporary::{
    TEMPORARY_CLEANUP_RETRIES, TEMPORARY_FILE_CAPACITY, TEMPORARY_PATH_CAPACITY, TemporaryFileEntry,
};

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
static MOUNT_READ_ONLY: AtomicBool = AtomicBool::new(false);
static VFS_LOCK: AtomicBool = AtomicBool::new(false);

// Match the maximum descriptor footprint of all schedulable processes. The
// per-process table is 128 entries; a 64-entry global VFS registry silently
// made that advertised capacity unreachable under concurrent ownership.
const OPEN_FILE_CAPACITY: usize =
    crate::scheduler::MAX_TASKS * crate::user_file_abi::MAX_USER_FILE_DESCRIPTORS;
const OPEN_DIRECTORY_CAPACITY: usize =
    crate::scheduler::MAX_TASKS * crate::user_file_abi::MAX_USER_FILE_DESCRIPTORS;
static TEMPORARY_BACKUP_SEQUENCE: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FileIdentity {
    Fat32 {
        directory_sector: u64,
        directory_offset: usize,
    },
    Jfs(jfs::ObjectIdentity),
}

struct TemporaryFileRegistry(
    UnsafeCell<[TemporaryFileEntry<FileIdentity>; TEMPORARY_FILE_CAPACITY]>,
);

// The registry is protected by VFS_LOCK; no storage I/O occurs under a separate registry lock.
unsafe impl Sync for TemporaryFileRegistry {}

static TEMPORARY_FILES: TemporaryFileRegistry = TemporaryFileRegistry(UnsafeCell::new(
    [TemporaryFileEntry::EMPTY; TEMPORARY_FILE_CAPACITY],
));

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

fn find_temporary_file(path: &[u8]) -> Option<usize> {
    temporary::find_path(unsafe { &*TEMPORARY_FILES.0.get() }, path)
}

fn find_temporary_identity(identity: FileIdentity) -> Option<usize> {
    temporary::find_identity(unsafe { &*TEMPORARY_FILES.0.get() }, identity)
}

fn reserve_temporary_slot() -> Option<usize> {
    temporary::reserve_slot(unsafe { &*TEMPORARY_FILES.0.get() })
}

fn retain_recovery_artifact(slot: usize, path: &[u8], identity: Option<FileIdentity>) {
    let Some(entry) = TemporaryFileEntry::recovery_artifact(path, identity) else {
        crate::serial_write(b"SHINU_RECOVERY_ARTIFACT_PATH_INVALID\\r\\n");
        return;
    };
    unsafe {
        (&mut *TEMPORARY_FILES.0.get())[slot] = entry;
    }
}

fn reserve_recovery_slot(excluded: &[usize]) -> Result<usize, VfsError> {
    temporary::reserve_slot_except(unsafe { &*TEMPORARY_FILES.0.get() }, excluded)
        .ok_or(VfsError::TemporaryRegistryFull)
}

fn observed_recovery_identity<B: BlockDevice>(
    volume: &mut MountedVolume,
    device: &mut B,
    path: &[u8],
) -> Option<FileIdentity> {
    optional_file_identity(volume, device, path).ok().flatten()
}

fn is_not_found(error: VfsError) -> bool {
    matches!(
        error,
        VfsError::Fat32(Fat32Error::NotFound) | VfsError::Jfs(jfs::Error::NotFound)
    )
}

fn quarantine_temporary_file(slot: usize) {
    let entries = unsafe { &mut *TEMPORARY_FILES.0.get() };
    if entries[slot].active && !entries[slot].quarantined {
        entries[slot].quarantined = true;
        crate::serial_write(b"SHINU_TEMP_CLEANUP_QUARANTINED\\r\\n");
    }
}

fn retry_temporary_cleanup(slot: usize) -> bool {
    let entries = unsafe { &mut *TEMPORARY_FILES.0.get() };
    if temporary::cleanup_retry_exhausted(&mut entries[slot], TEMPORARY_CLEANUP_RETRIES) {
        crate::serial_write(b"SHINU_TEMP_CLEANUP_QUARANTINED\\r\\n");
        true
    } else {
        false
    }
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
    fn mount_info<B: BlockDevice>(&self, device: &mut B) -> Result<MountInfo, VfsError> {
        match self {
            Self::Fat32(volume) => {
                let info = volume.info();
                let device_info = device.info().map_err(VfsError::Block)?;
                let free_bytes = volume.free_bytes(device).map_err(VfsError::Fat32)?;
                Ok(MountInfo {
                    filesystem: FilesystemType::Fat32,
                    partition_start_lba: info.partition_start_lba,
                    total_sectors: u64::from(info.total_sectors),
                    total_bytes: u64::from(info.total_sectors) * 512,
                    free_bytes,
                    read_only: device_info.device_read_only,
                    cluster_count: u64::from(info.cluster_count),
                    sectors_per_cluster: info.sectors_per_cluster,
                })
            }
            Self::Jfs(volume) => {
                let info = volume.info();
                Ok(MountInfo {
                    filesystem: FilesystemType::Jfs,
                    partition_start_lba: info.partition_start_lba,
                    total_sectors: info.total_bytes / 512,
                    total_bytes: info.total_bytes,
                    free_bytes: info.free_blocks_hint.saturating_mul(jfs::BLOCK_SIZE as u64),
                    read_only: info.read_only,
                    cluster_count: volume.superblock().geometry.data_blocks,
                    sectors_per_cluster: jfs::SECTORS_PER_BLOCK as u8,
                })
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

    fn acquire_bounded(timeout_ticks: u64) -> Result<Self, VfsError> {
        let preemption = crate::scheduler::PreemptionGuard::new();
        #[cfg(feature = "smp-test-hooks")]
        if !crate::power::storage_mutations_allowed()
            && crate::power::take_test_fault(crate::power::PowerTestFault::VfsLockTimeout)
        {
            return Err(VfsError::LockTimeout);
        }
        let deadline = crate::clock::ticks().saturating_add(timeout_ticks);
        loop {
            if VFS_LOCK
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(Self {
                    _preemption: preemption,
                });
            }
            if crate::clock::ticks() >= deadline {
                return Err(VfsError::LockTimeout);
            }
            spin_loop();
        }
    }
}

impl Drop for VfsLockGuard {
    fn drop(&mut self) {
        VFS_LOCK.store(false, Ordering::Release);
    }
}

/// Acquires the VFS serialization lock for an operation that can change storage.
/// The gate is checked after taking the same lock used by the transition worker.
fn acquire_mutation() -> Result<VfsLockGuard, VfsError> {
    let guard = VfsLockGuard::acquire();
    if !crate::power::storage_mutations_allowed() {
        return Err(VfsError::TransitionInProgress);
    }
    Ok(guard)
}

/// Reports whether a VFS operation currently owns the volume lock.
pub fn is_locked() -> bool {
    VFS_LOCK.load(Ordering::Acquire)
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
    ProvisioningIncompleteJfs(jfs::Error),
    NotMounted,
    TransitionInProgress,
    LockTimeout,
    PermissionDenied,
    Busy,
    TooManyOpenFiles,
    TemporaryRegistryFull,
    TemporaryPathTooLong,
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

impl Drop for Directory {
    fn drop(&mut self) {
        let _guard = OpenDirectoriesLockGuard::acquire();
        let entries = unsafe { &mut *OPEN_DIRECTORIES.0.get() };
        entries[self.registry_slot] = OpenDirectoryEntry::EMPTY;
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
        let _guard = acquire_mutation()?;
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
        return publish_volume(MountedVolume::Jfs(volume)).map(Some);
    }
    let Some(partition) = partition::find_first_fat32(&mut device).map_err(VfsError::Partition)?
    else {
        return Ok(None);
    };
    let volume = fat32::Volume::mount(&mut device, partition).map_err(VfsError::Fat32)?;
    publish_volume(MountedVolume::Fat32(volume)).map(Some)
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

fn publish_volume(volume: MountedVolume) -> Result<MountInfo, VfsError> {
    let mut device = VirtioBlockDevice;
    let info = volume.mount_info(&mut device)?;
    MOUNT_READ_ONLY.store(info.read_only, Ordering::Release);
    unsafe {
        *MOUNT.0.get() = Some(volume);
    }
    MOUNTED.store(true, Ordering::Release);
    Ok(info)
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
    jfs::Volume::format(
        &mut device,
        partition.start_lba,
        partition.sector_count,
        uuid,
    )
    .map_err(VfsError::ProvisioningIncompleteJfs)?;
    crate::serial_write(b"SHINU_VFS_JFS_FORMAT_VERIFIED\r\n");
    let volume = jfs::Volume::mount(&mut device, partition.start_lba, partition.sector_count)
        .map_err(VfsError::Jfs)?;
    publish_volume(MountedVolume::Jfs(volume))
}

pub fn mounted_info() -> Option<MountInfo> {
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return None;
    }

    let volume = unsafe { &*MOUNT.0.get() }.as_ref()?;
    let mut device = VirtioBlockDevice;
    volume.mount_info(&mut device).ok()
}

/// Closes the VFS side of storage admission, snapshots the mount policy, then
/// drops VFS_LOCK before waiting for the block-device lock or completion IRQ.
pub fn sync_bounded(timeout_ticks: u64) -> Result<(), VfsError> {
    let guard = VfsLockGuard::acquire_bounded(timeout_ticks)?;
    let mounted = MOUNTED.load(Ordering::Acquire);
    if mounted && unsafe { (&*MOUNT.0.get()).is_none() } {
        return Err(VfsError::NotMounted);
    }
    let read_only = MOUNT_READ_ONLY.load(Ordering::Acquire);
    let has_unflushed_writes = crate::virtio_blk::has_unflushed_writes();
    let must_flush =
        crate::storage_sync_policy::must_flush(mounted, read_only, has_unflushed_writes);
    drop(guard);

    if must_flush {
        crate::virtio_blk::flush_bounded(timeout_ticks).map_err(VfsError::Block)?;
    }
    if crate::virtio_blk::has_unflushed_writes() {
        return Err(VfsError::Block(BlockError::DirtyGenerationMismatch));
    }
    Ok(())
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
    let write_access = access & open_handle_abi::ACCESS_WRITE != 0;
    if let Some(temporary_slot) = find_temporary_file(path) {
        let entry = unsafe { (&*TEMPORARY_FILES.0.get())[temporary_slot] };
        let current_identity = volume.file_identity(&mut VirtioBlockDevice, path)?;
        if !temporary::allows_open(
            &entry,
            owner_pid,
            entry.identity == Some(current_identity),
            write_access,
        ) {
            return Err(VfsError::PermissionDenied);
        }
    }
    let mut device = VirtioBlockDevice;
    let inner = volume.open(&mut device, path)?;
    let identity = inner.identity(volume);
    if let Some(temporary_slot) = find_temporary_identity(identity) {
        let entry = unsafe { (&*TEMPORARY_FILES.0.get())[temporary_slot] };
        if !temporary::allows_open(
            &entry,
            owner_pid,
            entry.identity == Some(identity),
            write_access,
        ) {
            return Err(VfsError::PermissionDenied);
        }
    }
    let slot = find_free_open_file_slot()?;
    Ok(register_open_file(inner, identity, slot, owner_pid, access))
}

/// Creates and registers a process-owned temporary regular file. The registry
/// slot and open-file slot are reserved before the backend creates the file.
pub fn create_temporary_for_process(
    path: &[u8],
    owner_pid: u64,
    access: u8,
) -> Result<File, VfsError> {
    if owner_pid == 0
        || path.is_empty()
        || path.len() >= TEMPORARY_PATH_CAPACITY
        || path[0] != b'/'
        || path.contains(&0)
    {
        return Err(VfsError::PermissionDenied);
    }
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    if find_temporary_file(path).is_some() {
        return Err(VfsError::Busy);
    }
    let temporary_slot = reserve_temporary_slot().ok_or(VfsError::TemporaryRegistryFull)?;
    let open_slot = find_free_open_file_slot()?;
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let inner = volume.create(&mut device, path)?;
    let identity = inner.identity(volume);
    let mut entry = TemporaryFileEntry::EMPTY;
    entry.active = true;
    entry.owner_pid = owner_pid;
    entry.path[..path.len()].copy_from_slice(path);
    entry.path_length = path.len();
    entry.identity = Some(identity);
    unsafe {
        (&mut *TEMPORARY_FILES.0.get())[temporary_slot] = entry;
    }
    Ok(register_open_file(
        inner, identity, open_slot, owner_pid, access,
    ))
}

/// Opens or creates a kernel-owned staging file and registers it as a temporary
/// object. Kernel bootstrap uses PID zero, which is not available to user processes.
pub(crate) fn open_or_create_kernel_temporary(path: &[u8]) -> Result<File, VfsError> {
    if path.is_empty()
        || path.len() >= TEMPORARY_PATH_CAPACITY
        || path[0] != b'/'
        || path.contains(&0)
    {
        return Err(VfsError::PermissionDenied);
    }
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    if find_temporary_file(path).is_some() {
        return Err(VfsError::Busy);
    }
    let temporary_slot = reserve_temporary_slot().ok_or(VfsError::TemporaryRegistryFull)?;
    let open_slot = find_free_open_file_slot()?;
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let inner = match volume.open(&mut device, path) {
        Ok(file) => file,
        Err(error) if is_not_found(error) => volume.create(&mut device, path)?,
        Err(error) => return Err(error),
    };
    let identity = inner.identity(volume);
    let mut entry = TemporaryFileEntry::EMPTY;
    entry.active = true;
    entry.owner_pid = 0;
    entry.path[..path.len()].copy_from_slice(path);
    entry.path_length = path.len();
    entry.identity = Some(identity);
    unsafe {
        (&mut *TEMPORARY_FILES.0.get())[temporary_slot] = entry;
    }
    Ok(register_open_file(
        inner,
        identity,
        open_slot,
        0,
        open_handle_abi::ACCESS_READ | open_handle_abi::ACCESS_WRITE,
    ))
}

/// Explicitly discards a closed temporary file owned by the calling process.
pub fn discard_temporary_file_for_process(owner_pid: u64, path: &[u8]) -> Result<(), VfsError> {
    if owner_pid == 0 {
        return Err(VfsError::PermissionDenied);
    }
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    let slot = find_temporary_file(path).ok_or(VfsError::PermissionDenied)?;
    let entry = unsafe { (&*TEMPORARY_FILES.0.get())[slot] };
    if entry.owner_pid != owner_pid || entry.quarantined {
        return Err(VfsError::PermissionDenied);
    }
    let identity = entry.identity.ok_or(VfsError::CorruptVolume)?;
    if is_file_open(identity) {
        return Err(VfsError::Busy);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    if volume.file_identity(&mut device, path)? != identity {
        quarantine_temporary_file(slot);
        return Err(VfsError::PermissionDenied);
    }
    match volume.remove_file(&mut device, path) {
        Ok(()) => {
            unsafe {
                (&mut *TEMPORARY_FILES.0.get())[slot] = TemporaryFileEntry::EMPTY;
            }
            Ok(())
        }
        Err(error) => match volume.file_identity(&mut device, path) {
            Err(current) if is_not_found(current) => {
                unsafe {
                    (&mut *TEMPORARY_FILES.0.get())[slot] = TemporaryFileEntry::EMPTY;
                }
                Ok(())
            }
            Ok(current) if current == identity => Err(error),
            _ => {
                quarantine_temporary_file(slot);
                Err(VfsError::PermissionDenied)
            }
        },
    }
}

/// Removes only exact-identity temporary files owned by a terminated process.
/// Returns false while bounded retries remain; quarantined entries are retained.
pub fn cleanup_temporary_files_for_process(owner_pid: u64) -> bool {
    if owner_pid == 0 {
        return true;
    }
    let _guard = VfsLockGuard::acquire();
    if !MOUNTED.load(Ordering::Acquire) {
        return false;
    }
    if !crate::power::storage_mutations_allowed() {
        return false;
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .expect("mounted VFS volume disappeared");
    let mut device = VirtioBlockDevice;
    let mut complete = true;

    for slot in 0..TEMPORARY_FILE_CAPACITY {
        let entry = unsafe { (&*TEMPORARY_FILES.0.get())[slot] };
        if !entry.active || entry.owner_pid != owner_pid || entry.quarantined {
            continue;
        }
        let path = &entry.path[..entry.path_length];
        let Some(identity) = entry.identity else {
            quarantine_temporary_file(slot);
            continue;
        };
        if is_file_open(identity) {
            complete &= retry_temporary_cleanup(slot);
            continue;
        }
        match volume.file_identity(&mut device, path) {
            Err(error) if is_not_found(error) => {
                unsafe {
                    (&mut *TEMPORARY_FILES.0.get())[slot] = TemporaryFileEntry::EMPTY;
                }
                continue;
            }
            Ok(current) if !temporary::cleanup_identity_matches(Some(identity), Some(current)) => {
                quarantine_temporary_file(slot);
                continue;
            }
            Err(_) => {
                complete &= retry_temporary_cleanup(slot);
                continue;
            }
            Ok(_) => {}
        }
        if volume.remove_file(&mut device, path).is_ok() {
            unsafe {
                (&mut *TEMPORARY_FILES.0.get())[slot] = TemporaryFileEntry::EMPTY;
            }
            continue;
        }
        match volume.file_identity(&mut device, path) {
            Err(error) if is_not_found(error) => unsafe {
                (&mut *TEMPORARY_FILES.0.get())[slot] = TemporaryFileEntry::EMPTY;
            },
            Ok(current) if !temporary::cleanup_identity_matches(Some(identity), Some(current)) => {
                quarantine_temporary_file(slot)
            }
            _ => complete &= retry_temporary_cleanup(slot),
        }
    }
    complete
}

fn is_directory_error(error: VfsError) -> bool {
    matches!(
        error,
        VfsError::Fat32(Fat32Error::IsDirectory) | VfsError::Jfs(jfs::Error::IsDirectory)
    )
}

fn optional_file_identity<B: BlockDevice>(
    volume: &mut MountedVolume,
    device: &mut B,
    path: &[u8],
) -> Result<Option<FileIdentity>, VfsError> {
    match volume.file_identity(device, path) {
        Ok(identity) => Ok(Some(identity)),
        Err(error) if is_not_found(error) => Ok(None),
        Err(error) if is_directory_error(error) => Err(VfsError::Busy),
        Err(error) => Err(error),
    }
}

fn path_is_absent<B: BlockDevice>(
    volume: &mut MountedVolume,
    device: &mut B,
    path: &[u8],
) -> Result<bool, VfsError> {
    match volume.file_identity(device, path) {
        Ok(_) => Ok(false),
        Err(error) if is_directory_error(error) => Ok(false),
        Err(error) if is_not_found(error) => match volume.directory_identity(device, path) {
            Ok(_) => Ok(false),
            Err(directory_error) if is_not_found(directory_error) => Ok(true),
            Err(directory_error) => Err(directory_error),
        },
        Err(error) => Err(error),
    }
}

fn parent_path(path: &[u8]) -> Option<&[u8]> {
    let separator = path.iter().rposition(|byte| *byte == b'/')?;
    if separator == 0 {
        Some(b"/")
    } else {
        Some(&path[..separator])
    }
}

fn append_decimal(
    output: &mut [u8; TEMPORARY_PATH_CAPACITY],
    length: &mut usize,
    mut value: u64,
) -> bool {
    let mut digits = [0u8; 20];
    let mut count = 0usize;
    loop {
        digits[count] = b'0' + (value % 10) as u8;
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    if (*length).saturating_add(count) > output.len() {
        return false;
    }
    for digit in digits[..count].iter().rev() {
        output[*length] = *digit;
        *length += 1;
    }
    true
}

fn make_backup_path(
    target_path: &[u8],
    owner_pid: u64,
    output: &mut [u8; TEMPORARY_PATH_CAPACITY],
) -> Result<usize, VfsError> {
    let parent = parent_path(target_path).ok_or(VfsError::TemporaryPathTooLong)?;
    let mut length = 0usize;
    output[..parent.len()].copy_from_slice(parent);
    length += parent.len();
    if parent != b"/" {
        if length == output.len() {
            return Err(VfsError::TemporaryPathTooLong);
        }
        output[length] = b'/';
        length += 1;
    }
    let prefix = b".shinu-backup-";
    if length + prefix.len() > output.len() {
        return Err(VfsError::TemporaryPathTooLong);
    }
    output[length..length + prefix.len()].copy_from_slice(prefix);
    length += prefix.len();
    if !append_decimal(output, &mut length, owner_pid) || length == output.len() {
        return Err(VfsError::TemporaryPathTooLong);
    }
    output[length] = b'-';
    length += 1;
    let sequence = TEMPORARY_BACKUP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    if !append_decimal(output, &mut length, sequence) || length > 255 {
        return Err(VfsError::TemporaryPathTooLong);
    }
    Ok(length)
}

fn set_publication_observations<B: BlockDevice>(
    volume: &mut MountedVolume,
    device: &mut B,
    temporary_path: &[u8],
    target_path: &[u8],
    backup_path: Option<&[u8]>,
    output: &mut crate::temporary_file_abi::TemporaryPublicationResult,
) {
    output.flags = 0;
    output.temporary_path_length = 0;
    output.backup_path_length = 0;
    output.target_path_length = target_path.len() as u32;
    output.target_path[..target_path.len()].copy_from_slice(target_path);

    match optional_file_identity(volume, device, target_path) {
        Ok(Some(_)) => output.flags |= crate::temporary_file_abi::PUBLICATION_FLAG_TARGET_PRESENT,
        Ok(None) => {}
        Err(_) => output.flags |= crate::temporary_file_abi::PUBLICATION_FLAG_TARGET_STATE_UNKNOWN,
    }
    match optional_file_identity(volume, device, temporary_path) {
        Ok(Some(_)) => {
            output.flags |= crate::temporary_file_abi::PUBLICATION_FLAG_STAGED_PRESENT;
            output.temporary_path_length = temporary_path.len() as u32;
            output.temporary_path[..temporary_path.len()].copy_from_slice(temporary_path);
        }
        Ok(None) => {}
        Err(_) => {
            output.flags |= crate::temporary_file_abi::PUBLICATION_FLAG_STAGED_STATE_UNKNOWN;
            output.temporary_path_length = temporary_path.len() as u32;
            output.temporary_path[..temporary_path.len()].copy_from_slice(temporary_path);
        }
    }
    if let Some(backup_path) = backup_path {
        match optional_file_identity(volume, device, backup_path) {
            Ok(Some(_)) => {
                output.flags |= crate::temporary_file_abi::PUBLICATION_FLAG_BACKUP_PRESENT;
                output.backup_path_length = backup_path.len() as u32;
                output.backup_path[..backup_path.len()].copy_from_slice(backup_path);
            }
            Ok(None) => {}
            Err(_) => {
                output.flags |= crate::temporary_file_abi::PUBLICATION_FLAG_BACKUP_STATE_UNKNOWN;
                output.backup_path_length = backup_path.len() as u32;
                output.backup_path[..backup_path.len()].copy_from_slice(backup_path);
            }
        }
    }
}

// Adapter that lets the shared publication state machine operate on the mounted volume.
struct MountedVolumePublicationOps<'a> {
    volume: &'a mut MountedVolume,
    device: &'a mut VirtioBlockDevice,
}

impl PublicationOps for MountedVolumePublicationOps<'_> {
    type Identity = FileIdentity;

    fn path_state(&mut self, path: &[u8]) -> PathState<Self::Identity> {
        if let MountedVolume::Jfs(volume) = self.volume {
            if volume.is_read_only() {
                return PathState::Unknown;
            }
        }
        match optional_file_identity(self.volume, self.device, path) {
            Ok(Some(identity)) => PathState::Present(identity),
            Ok(None) => PathState::Absent,
            Err(_) => PathState::Unknown,
        }
    }

    fn rename(&mut self, source: &[u8], destination: &[u8]) -> Result<(), ()> {
        self.volume
            .rename(self.device, source, destination)
            .map_err(|_| ())
    }

    fn remove_file(&mut self, path: &[u8]) -> Result<(), ()> {
        self.volume.remove_file(self.device, path).map_err(|_| ())
    }
}

/// Publishes a process-owned temporary sibling while holding the VFS namespace lock.
/// The output distinguishes completed publication, restored original state, and
/// uncertain states whose candidate files must be retained for manual recovery.
pub fn publish_temporary_file_for_process(
    owner_pid: u64,
    temporary_path: &[u8],
    target_path: &[u8],
    output: &mut crate::temporary_file_abi::TemporaryPublicationResult,
) -> Result<(), VfsError> {
    if owner_pid == 0 {
        return Err(VfsError::PermissionDenied);
    }
    publish_temporary_file(owner_pid, temporary_path, target_path, output)
}

/// Publishes a kernel-owned staging file. This is reserved for boot-time system
/// installation and shares the same identity-checked publication state machine.
pub(crate) fn publish_temporary_file_for_kernel(
    temporary_path: &[u8],
    target_path: &[u8],
    output: &mut crate::temporary_file_abi::TemporaryPublicationResult,
) -> Result<(), VfsError> {
    publish_temporary_file(0, temporary_path, target_path, output)
}

fn publish_temporary_file(
    owner_pid: u64,
    temporary_path: &[u8],
    target_path: &[u8],
    output: &mut crate::temporary_file_abi::TemporaryPublicationResult,
) -> Result<(), VfsError> {
    use crate::temporary_file_abi as abi;

    *output = abi::TemporaryPublicationResult::empty();
    if temporary_path.is_empty()
        || target_path.is_empty()
        || temporary_path.len() > 255
        || target_path.len() > 255
        || temporary_path == target_path
    {
        return Err(VfsError::PermissionDenied);
    }
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }
    let temporary_slot = find_temporary_file(temporary_path).ok_or(VfsError::PermissionDenied)?;
    let entry = unsafe { (&*TEMPORARY_FILES.0.get())[temporary_slot] };
    if entry.owner_pid != owner_pid || entry.quarantined {
        return Err(VfsError::PermissionDenied);
    }
    let expected_identity = entry.identity.ok_or(VfsError::CorruptVolume)?;
    if is_file_open(expected_identity) {
        return Err(VfsError::Busy);
    }
    if find_temporary_file(target_path).is_some() {
        return Err(VfsError::Busy);
    }

    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let actual_temporary = volume.file_identity(&mut device, temporary_path)?;
    if actual_temporary != expected_identity {
        return Err(VfsError::PermissionDenied);
    }
    let temporary_parent = parent_path(temporary_path).ok_or(VfsError::PermissionDenied)?;
    let target_parent = parent_path(target_path).ok_or(VfsError::PermissionDenied)?;
    let temporary_parent_id = volume.directory_identity(&mut device, temporary_parent)?;
    let target_parent_id = volume.directory_identity(&mut device, target_parent)?;
    if temporary_parent_id != target_parent_id {
        return Err(VfsError::PermissionDenied);
    }

    let original_target = optional_file_identity(volume, &mut device, target_path)?;
    if original_target == Some(expected_identity) {
        return Err(VfsError::PermissionDenied);
    }
    if let Some(identity) = original_target {
        if find_temporary_identity(identity).is_some() {
            return Err(VfsError::Busy);
        }
        if is_file_open(identity) {
            return Err(VfsError::Busy);
        }
    }

    if original_target.is_none() {
        let recovery_slot = reserve_recovery_slot(&[temporary_slot])?;
        let report = {
            let mut operations = MountedVolumePublicationOps {
                volume,
                device: &mut device,
            };
            publication::publish(
                &mut operations,
                temporary_path,
                target_path,
                None,
                expected_identity,
                None,
            )
        };
        output.outcome = match report.outcome {
            PublicationOutcome::Published => {
                unsafe {
                    (&mut *TEMPORARY_FILES.0.get())[temporary_slot] = TemporaryFileEntry::EMPTY;
                }
                abi::PUBLICATION_PUBLISHED
            }
            PublicationOutcome::NotPublished => abi::PUBLICATION_NOT_PUBLISHED,
            PublicationOutcome::PublishedWithBackup | PublicationOutcome::RecoveryRequired => {
                if report.staged == PathState::Absent {
                    unsafe {
                        (&mut *TEMPORARY_FILES.0.get())[temporary_slot] = TemporaryFileEntry::EMPTY;
                    }
                } else {
                    let identity = observed_recovery_identity(volume, &mut device, temporary_path);
                    retain_recovery_artifact(temporary_slot, temporary_path, identity);
                }
                if report.target != PathState::Absent {
                    let identity = observed_recovery_identity(volume, &mut device, target_path);
                    retain_recovery_artifact(recovery_slot, target_path, identity);
                }
                abi::PUBLICATION_RECOVERY_REQUIRED
            }
        };
        set_publication_observations(
            volume,
            &mut device,
            temporary_path,
            target_path,
            None,
            output,
        );
        return Ok(());
    }

    let mut backup_buffer = [0u8; TEMPORARY_PATH_CAPACITY];
    let mut backup_length = None;
    for _ in 0..32 {
        let length = make_backup_path(target_path, owner_pid, &mut backup_buffer)?;
        if path_is_absent(volume, &mut device, &backup_buffer[..length])? {
            backup_length = Some(length);
            break;
        }
    }
    let backup_length = backup_length.ok_or(VfsError::Busy)?;
    let backup_path = &backup_buffer[..backup_length];
    // Reserve capacity before the first namespace mutation so every surviving
    // candidate can be retained even if rollback itself fails.
    let recovery_slot = reserve_recovery_slot(&[temporary_slot])?;
    let target_recovery_slot = reserve_recovery_slot(&[temporary_slot, recovery_slot])?;

    let report = {
        let mut operations = MountedVolumePublicationOps {
            volume,
            device: &mut device,
        };
        publication::publish(
            &mut operations,
            temporary_path,
            target_path,
            Some(backup_path),
            expected_identity,
            original_target,
        )
    };
    let (outcome, reported_backup) = match report.outcome {
        PublicationOutcome::Published => {
            unsafe {
                (&mut *TEMPORARY_FILES.0.get())[temporary_slot] = TemporaryFileEntry::EMPTY;
            }
            (abi::PUBLICATION_PUBLISHED, None)
        }
        PublicationOutcome::PublishedWithBackup => {
            unsafe {
                (&mut *TEMPORARY_FILES.0.get())[temporary_slot] = TemporaryFileEntry::EMPTY;
            }
            let backup_identity = observed_recovery_identity(volume, &mut device, backup_path);
            retain_recovery_artifact(recovery_slot, backup_path, backup_identity);
            (abi::PUBLICATION_PUBLISHED_WITH_BACKUP, Some(backup_path))
        }
        PublicationOutcome::NotPublished => (abi::PUBLICATION_NOT_PUBLISHED, None),
        PublicationOutcome::RecoveryRequired => {
            if report.staged == PathState::Absent {
                unsafe {
                    (&mut *TEMPORARY_FILES.0.get())[temporary_slot] = TemporaryFileEntry::EMPTY;
                }
            } else {
                let staged_identity =
                    observed_recovery_identity(volume, &mut device, temporary_path);
                retain_recovery_artifact(temporary_slot, temporary_path, staged_identity);
            }
            if report.backup != PathState::Absent {
                let backup_identity = observed_recovery_identity(volume, &mut device, backup_path);
                retain_recovery_artifact(recovery_slot, backup_path, backup_identity);
            }
            if report.target != PathState::Absent {
                let target_identity = observed_recovery_identity(volume, &mut device, target_path);
                retain_recovery_artifact(target_recovery_slot, target_path, target_identity);
            }
            (abi::PUBLICATION_RECOVERY_REQUIRED, Some(backup_path))
        }
    };
    output.outcome = outcome;
    set_publication_observations(
        volume,
        &mut device,
        temporary_path,
        target_path,
        reported_backup,
        output,
    );
    Ok(())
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
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    if find_temporary_file(path).is_some() {
        return Err(VfsError::Busy);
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
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    let source_path_slot = find_temporary_file(source_path);
    if let Some(slot) = source_path_slot {
        let entry = unsafe { (&*TEMPORARY_FILES.0.get())[slot] };
        if !entry.recovery_artifact {
            return Err(VfsError::Busy);
        }
        if entry.identity.is_none() {
            return Err(VfsError::PermissionDenied);
        }
    }
    if find_temporary_file(destination_path).is_some() {
        return Err(VfsError::Busy);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let mut source = volume.open(&mut device, source_path)?;
    let source_identity = source.identity(volume);
    if let Some(slot) = source_path_slot {
        let entry = unsafe { (&*TEMPORARY_FILES.0.get())[slot] };
        if !temporary::allows_copy_source(&entry, entry.identity == Some(source_identity)) {
            quarantine_temporary_file(slot);
            return Err(VfsError::PermissionDenied);
        }
    }
    if let Some(slot) = find_temporary_identity(source_identity) {
        let entry = unsafe { (&*TEMPORARY_FILES.0.get())[slot] };
        if !temporary::allows_copy_source(&entry, entry.identity == Some(source_identity)) {
            return Err(VfsError::Busy);
        }
    }
    if let Ok(identity) = volume.file_identity(&mut device, destination_path) {
        if find_temporary_identity(identity).is_some() {
            return Err(VfsError::Busy);
        }
    }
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
    let _guard = acquire_mutation()?;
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
    let _guard = acquire_mutation()?;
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
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    if find_temporary_file(path).is_some() {
        return Err(VfsError::Busy);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    volume.create_directory(&mut VirtioBlockDevice, path)
}

/// Renames a file or directory within its current parent directory.
pub fn rename(source: &[u8], destination: &[u8]) -> Result<(), VfsError> {
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    if find_temporary_file(source).is_some() || find_temporary_file(destination).is_some() {
        return Err(VfsError::Busy);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    if let Ok(identity) = volume.file_identity(&mut device, destination) {
        if find_temporary_identity(identity).is_some() {
            return Err(VfsError::Busy);
        }
    }
    match volume.file_identity(&mut device, source) {
        Ok(identity) if find_temporary_identity(identity).is_some() => return Err(VfsError::Busy),
        Ok(identity) if is_file_open(identity) => return Err(VfsError::Busy),
        Ok(_) => {}
        Err(VfsError::Fat32(Fat32Error::IsDirectory))
        | Err(VfsError::Jfs(jfs::Error::IsDirectory)) => {
            let identity = volume.directory_identity(&mut device, source)?;
            if is_directory_open(identity) {
                return Err(VfsError::Busy);
            }
            let entries = unsafe { &*TEMPORARY_FILES.0.get() };
            for entry in entries.iter().filter(|entry| entry.active) {
                let Some(parent) = parent_path(&entry.path[..entry.path_length]) else {
                    return Err(VfsError::CorruptVolume);
                };
                if volume.directory_is_ancestor_or_equal(&mut device, source, parent)? {
                    return Err(VfsError::Busy);
                }
            }
        }
        Err(error) => return Err(error),
    }
    volume.rename(&mut device, source, destination)
}

/// Removes a regular file. Directories are rejected.
pub fn remove_file(path: &[u8]) -> Result<(), VfsError> {
    let _guard = acquire_mutation()?;
    if !MOUNTED.load(Ordering::Acquire) {
        return Err(VfsError::NotMounted);
    }

    if find_temporary_file(path).is_some() {
        return Err(VfsError::Busy);
    }
    let volume = unsafe { &mut *MOUNT.0.get() }
        .as_mut()
        .ok_or(VfsError::NotMounted)?;
    let mut device = VirtioBlockDevice;
    let identity = volume.file_identity(&mut device, path)?;
    if find_temporary_identity(identity).is_some() {
        return Err(VfsError::Busy);
    }
    if is_file_open(identity) {
        return Err(VfsError::Busy);
    }
    volume.remove_file(&mut device, path)
}

/// Removes an empty directory. Non-empty directories are never recursively
/// deleted by this primitive.
pub fn remove_directory(path: &[u8]) -> Result<(), VfsError> {
    let _guard = acquire_mutation()?;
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
    let entries = unsafe { &*TEMPORARY_FILES.0.get() };
    for entry in entries.iter().filter(|entry| entry.active) {
        let candidate_parent =
            parent_path(&entry.path[..entry.path_length]).ok_or(VfsError::CorruptVolume)?;
        if volume.directory_is_ancestor_or_equal(&mut device, path, candidate_parent)? {
            return Err(VfsError::Busy);
        }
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
    let mut cursor = directory.cursor.clone();
    let mut written = 0usize;

    loop {
        // Advance a candidate cursor first. If the next record does not fit,
        // leave the committed cursor before that entry for the next syscall.
        let mut next_cursor = cursor.clone();
        let Some(entry) = volume.next_directory_entry(&mut device, &mut next_cursor)? else {
            cursor = next_cursor;
            break;
        };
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
