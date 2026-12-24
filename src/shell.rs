use alloc::vec::Vec;
use core::arch::asm;

use crate::{
    block::{BlockError, SECTOR_SIZE},
    clock, cpu, interrupts, memory, pci, scheduler, serial_write, serial_write_u64, terminal, tty,
    vfs, virtio_blk,
};

const INPUT_CAPACITY: usize = tty::LINE_CAPACITY;
const MAX_EXECUTABLE_FILE_SIZE: usize = 1024 * 1024;

fn scheduler_error_name(error: scheduler::SchedulerError) -> &'static [u8] {
    use scheduler::SchedulerError;
    match error {
        SchedulerError::InterruptsEnabled => b"InterruptsEnabled",
        SchedulerError::AlreadyInitialized => b"AlreadyInitialized",
        SchedulerError::NotInitialized => b"NotInitialized",
        SchedulerError::AlreadyStarted => b"AlreadyStarted",
        SchedulerError::InvalidTaskStack => b"InvalidTaskStack",
        SchedulerError::TaskCapacityReached => b"TaskCapacityReached",
        SchedulerError::TaskGenerationExhausted => b"TaskGenerationExhausted",
        SchedulerError::ProcessIdExhausted => b"ProcessIdExhausted",
        SchedulerError::IpcPermissionCapacity => b"IpcPermissionCapacity",
        SchedulerError::PipeInvariant => b"PipeInvariant",
        SchedulerError::DisplayServiceBusy => b"DisplayServiceBusy",
        SchedulerError::SessionClosed => b"SessionClosed",
        SchedulerError::InvalidPipeDescriptor => b"InvalidPipeDescriptor",
        SchedulerError::PipeDirectionMismatch => b"PipeDirectionMismatch",
        SchedulerError::NotUserTask => b"NotUserTask",
        SchedulerError::SchedulerInactive => b"SchedulerInactive",
        SchedulerError::InvalidUserProgram => b"InvalidUserProgram",
        SchedulerError::UserProgramTooLarge => b"UserProgramTooLarge",
        SchedulerError::OutOfMemory => b"OutOfMemory",
        SchedulerError::AddressSpaceCreationFailed => b"AddressSpaceCreationFailed",
        SchedulerError::Paging(_) => b"Paging",
        SchedulerError::Elf(_) => b"Elf",
    }
}

fn wait_error_name(error: scheduler::WaitError) -> &'static [u8] {
    use scheduler::WaitError;
    match error {
        WaitError::InterruptsDisabled => b"InterruptsDisabled",
        WaitError::SchedulerInactive => b"SchedulerInactive",
        WaitError::InvalidCurrentTask => b"InvalidCurrentTask",
        WaitError::InvalidTaskId => b"InvalidTaskId",
        WaitError::SelfWait => b"SelfWait",
        WaitError::NotUserTask => b"NotUserTask",
        WaitError::NotChild => b"NotChild",
        WaitError::Interrupted => b"Interrupted",
        WaitError::MissingExitCode => b"MissingExitCode",
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RecoveryReason {
    NoRootVolume,
    BlockDeviceUnavailable,
    JfsMountFailed,
    Fat32MountFailed,
    PartitionTableInvalid,
    NoEligibleExtent,
    StaleProvisioningPlan,
    ReadOnlyStorage,
    ProvisioningUnavailable,
    ProvisioningIncomplete,
    BootstrapFailed,
    UserShellMissing,
    UserShellInvalid,
    UserShellLoadFailed,
    UserShellStartFailed,
    UserShellWaitFailed,
    UserShellExited,
}
impl RecoveryReason {
    const fn marker(self) -> &'static [u8] {
        match self {
            Self::NoRootVolume => b"NO_ROOT_VOLUME",
            Self::BlockDeviceUnavailable => b"BLOCK_DEVICE_UNAVAILABLE",
            Self::JfsMountFailed => b"JFS_MOUNT_FAILED",
            Self::Fat32MountFailed => b"FAT32_MOUNT_FAILED",
            Self::PartitionTableInvalid => b"PARTITION_TABLE_INVALID",
            Self::NoEligibleExtent => b"NO_ELIGIBLE_ROOT_EXTENT",
            Self::StaleProvisioningPlan => b"STALE_PROVISIONING_PLAN",
            Self::ReadOnlyStorage => b"READ_ONLY_STORAGE",
            Self::ProvisioningUnavailable => b"PROVISIONING_UNAVAILABLE",
            Self::ProvisioningIncomplete => b"PROVISIONING_INCOMPLETE",
            Self::BootstrapFailed => b"BOOTSTRAP_FAILED",
            Self::UserShellMissing => b"USER_SHELL_MISSING",
            Self::UserShellInvalid => b"USER_SHELL_INVALID",
            Self::UserShellLoadFailed => b"USER_SHELL_LOAD_FAILED",
            Self::UserShellStartFailed => b"USER_SHELL_START_FAILED",
            Self::UserShellWaitFailed => b"USER_SHELL_WAIT_FAILED",
            Self::UserShellExited => b"USER_SHELL_EXITED",
        }
    }
    const fn description(self) -> &'static [u8] {
        match self {
            Self::NoRootVolume => b"No supported root volume is mounted.",
            Self::BlockDeviceUnavailable => b"The block storage device is unavailable.",
            Self::JfsMountFailed => b"An existing JFS root volume could not be mounted; it was not reformatted.",
            Self::Fat32MountFailed => b"An existing FAT32 compatibility volume could not be mounted; it was not reformatted.",
            Self::PartitionTableInvalid => b"The partition table could not be validated; disk contents were left unchanged.",
            Self::NoEligibleExtent => b"No safe free partition extent is available; disk contents were left unchanged.",
            Self::StaleProvisioningPlan => b"The disk changed after the provisioning plan was displayed; no stale plan was committed.",
            Self::ReadOnlyStorage => b"The storage device is read-only; provisioning was not attempted.",
            Self::ProvisioningUnavailable => b"Safe root provisioning is unavailable; disk contents were left unchanged.",
            Self::ProvisioningIncomplete => b"Root provisioning failed after a commit; automatic formatting is disabled.",
            Self::BootstrapFailed => b"System userland bootstrap failed; the kernel recovery shell remains available.",
            Self::UserShellMissing => b"The user shell executable is missing; the kernel recovery shell remains available.",
            Self::UserShellInvalid => b"The user shell executable is invalid; the kernel recovery shell remains available.",
            Self::UserShellLoadFailed => b"The user shell could not be read; the kernel recovery shell remains available.",
            Self::UserShellStartFailed => b"The user shell could not be started; the kernel recovery shell remains available.",
            Self::UserShellWaitFailed => b"The user shell could not be supervised; the kernel recovery shell remains available.",
            Self::UserShellExited => b"The user shell exited; control returned to the kernel recovery shell.",
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StorageStartupOutcome {
    ExistingRoot,
    ProvisionedRoot,
    NoRootVolume,
    DeviceUnavailable,
    RecoveryRequired(RecoveryReason),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BootstrapStartupOutcome {
    NotRequired,
    Ready,
    ConflictPreserved,
    Failed,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UserShellOutcome {
    Missing,
    Invalid,
    LoadFailed,
    StartFailed,
    WaitFailed,
    Exited,
}

fn print_prompt() {
    serial_write(b"\r\nshinu> ");
}

fn print_banner() {
    serial_write(b"\r\nWelcome to Shinu OS.\r\n");
    serial_write(b"Type 'help' to list available commands.\r\n");
}

fn print_help() {
    serial_write(b"Available commands:\r\n");
    serial_write(b"  help     Show this command list\r\n");
    serial_write(b"  clear    Clear the console\r\n");
    serial_write(b"  info     Show CPU information\r\n");
    serial_write(b"  memory   Show physical memory information\r\n");
    serial_write(b"  pci      List PCI/PCIe devices discovered through ACPI MCFG\r\n");
    serial_write(b"  block    Show detected block storage devices\r\n");
    serial_write(b"  cat      Print a file (quote paths containing spaces)\r\n");
    serial_write(
        b"  exec     Load and run a static ELF64 executable from the mounted filesystem\r\n",
    );
    serial_write(b"  ls       List a directory (quote paths containing spaces)\r\n");
    serial_write(b"  touch    Create an empty file (quote paths containing spaces)\r\n");
    serial_write(b"  write    Create a file and write text: write <path> <text>\r\n");
    serial_write(b"  append   Append text to an existing file: append <path> <text>\r\n");
    serial_write(b"  truncate Change file length: truncate <path> <size>\r\n");
    serial_write(b"  mv       Rename a file or directory: mv <source> <destination>\r\n");
    serial_write(b"  cp       Copy a file: cp <source> <destination>\r\n");
    serial_write(b"  mkdir    Create a directory (quote paths containing spaces)\r\n");
    serial_write(b"  rm       Remove a file (quote paths containing spaces)\r\n");
    serial_write(b"  rmdir    Remove an empty directory (quote paths containing spaces)\r\n");
    serial_write(b"  uptime   Show time since kernel start\r\n");
    serial_write(b"  sleep    Sleep this thread for a duration in milliseconds\r\n");
    serial_write(b"  tasks    Show kernel tasks and supervised user processes\r\n");
    serial_write(b"  kill     Request termination of a user process: kill <PID>\r\n");
    serial_write(b"  reboot   Request a guest reboot\r\n");
    serial_write(b"  poweroff Request guest shutdown\r\n");
    serial_write(b"  version  Show Shinu build information\r\n");
}

fn print_cpu_info() {
    let info = cpu::identify();

    serial_write(b"Vendor: ");
    serial_write(&info.vendor);
    serial_write(b"\r\nBrand: ");
    serial_write(info.brand());
    serial_write(b"\r\nFamily/model/stepping: ");
    serial_write_u64(info.family as u64);
    serial_write(b"/");
    serial_write_u64(info.model as u64);
    serial_write(b"/");
    serial_write_u64(info.stepping as u64);
    serial_write(b"\r\nPhysical address width: ");
    serial_write_u64(info.physical_address_bits as u64);
    serial_write(b" bits\r\nLinear address width: ");
    serial_write_u64(info.linear_address_bits as u64);
    serial_write(b" bits\r\n");
}

fn print_memory_info() {
    serial_write(b"Usable regions: ");
    serial_write_u64(memory::region_count() as u64);
    serial_write(b"\r\nUsable physical memory: ");
    serial_write_u64(memory::usable_bytes());
    serial_write(b" bytes\r\nPage size: ");
    serial_write_u64(memory::PAGE_SIZE);
    serial_write(b" bytes\r\n");
}

fn print_uptime() {
    let ticks = clock::ticks();
    let uptime_millis = clock::uptime_millis();

    serial_write(b"Timer ticks: ");
    serial_write_u64(ticks);
    serial_write(b"\r\nUptime: ");
    serial_write_u64(uptime_millis / 1_000);
    serial_write(b".");
    let centiseconds = (uptime_millis % 1_000) / 10;
    if centiseconds < 10 {
        serial_write(b"0");
    }
    serial_write_u64(centiseconds);
    serial_write(b" seconds\r\n");
    serial_write(b"SHINU_CLOCK_UPTIME_OK\r\n");
}

fn print_pci_devices() {
    use core::fmt::Write as _;

    let summary = pci::summary();
    let mut output = alloc::string::String::new();
    let reserve_bytes = summary
        .device_count
        .saturating_mul(1024)
        .saturating_add(128);
    if output.try_reserve_exact(reserve_bytes).is_err() {
        serial_write(b"PCI inventory output unavailable: insufficient memory\r\n");
        return;
    }

    let _ = write!(
        &mut output,
        "PCIe devices: {}, bridges: {}, buses scanned: {}\r\n",
        summary.device_count, summary.bridge_count, summary.bus_count
    );

    for index in 0..summary.device_count {
        let Some(device) = pci::device(index) else {
            continue;
        };
        let class_code = ((device.class_code as u64) << 16)
            | ((device.subclass as u64) << 8)
            | device.programming_interface as u64;
        let _ = writeln!(
            &mut output,
            "  {}:{}:{}.{} vendor=0x{:016X} device=0x{:016X} class=0x{:016X}",
            device.segment_group,
            device.bus,
            device.device,
            device.function,
            device.vendor_id,
            device.device_id,
            class_code
        );

        if device.capabilities.count > 0 {
            let _ = write!(
                &mut output,
                "    Capabilities: {} (PM {}, PCIe {}, MSI {}, MSI-X {})",
                device.capabilities.count,
                device.capabilities.power_management_count,
                device.capabilities.pcie_count,
                device.capabilities.msi_count,
                device.capabilities.msix_count
            );
            if !device.capabilities.chain_valid {
                output.push_str(" [malformed chain]");
            }
            output.push_str("\r\n");
        }

        if device.extended_capabilities.count > 0 {
            let _ = write!(
                &mut output,
                "    Extended capabilities: {} (AER {}, DSN {}, ACS {}, ARI {}, ATS {}, SR-IOV {}, ReBAR {}, LTR {})",
                device.extended_capabilities.count,
                device.extended_capabilities.aer_count,
                device.extended_capabilities.dsn_count,
                device.extended_capabilities.acs_count,
                device.extended_capabilities.ari_count,
                device.extended_capabilities.ats_count,
                device.extended_capabilities.sriov_count,
                device.extended_capabilities.resizable_bar_count,
                device.extended_capabilities.ltr_count
            );
            if !device.extended_capabilities.chain_valid {
                output.push_str(" [malformed chain]");
            }
            output.push_str("\r\n");
        }

        for bar in device.bars.iter().flatten() {
            let kind = match bar.kind {
                pci::PciBarKind::Io => "I/O",
                pci::PciBarKind::Memory32 => "memory32",
                pci::PciBarKind::MemoryBelow1M => "memory<1MiB",
                pci::PciBarKind::Memory64 => "memory64",
            };
            let _ = write!(
                &mut output,
                "    BAR{} {} base=0x{:016X}",
                bar.index, kind, bar.base_address
            );
            if bar.prefetchable {
                output.push_str(" prefetchable");
            }
            output.push_str("\r\n");
        }
    }

    if summary.capability_count > 0 {
        output.push_str("SHINU_SHELL_PCI_CAP_OK\r\n");
    }
    if summary.extended_capability_count > 0 {
        output.push_str("SHINU_SHELL_PCI_EXT_CAP_OK\r\n");
    }
    if summary.nonzero_bar_count > 0 {
        output.push_str("SHINU_SHELL_PCI_BAR_OK\r\n");
    }
    output.push_str("SHINU_SHELL_PCI_OK\r\n");

    // Render the complete inventory in one compositor update. Emit the serial
    // completion marker only after the terminal has finished presenting it.
    let _preemption = scheduler::PreemptionGuard::new();
    terminal::write_bytes(output.as_bytes());
    crate::serial_write_raw(output.as_bytes());
}

fn print_block_info() {
    match virtio_blk::info() {
        Some(info) => {
            serial_write(b"Legacy VirtIO block device: ");
            serial_write_u64(info.capacity_sectors);
            serial_write(b" sectors, ");
            serial_write_u64(info.capacity_sectors.saturating_mul(SECTOR_SIZE as u64));
            serial_write(b" bytes\r\n");
            if info.device_read_only {
                serial_write(b"Device advertises read-only operation\r\n");
            } else {
                serial_write(b"Device is writable; current driver API is read-only\r\n");
            }
        }
        None => {
            serial_write(b"No supported legacy VirtIO block device detected\r\n");
        }
    }
    serial_write(b"SHINU_SHELL_BLOCK_OK\r\n");
}

fn fail_storage_self_test(message: &[u8]) -> ! {
    serial_write(b"VIRTIO BLOCK SELF-TEST FAILED: ");
    serial_write(message);
    serial_write(b"\r\n");
    interrupts::disable();
    loop {
        unsafe {
            asm!("hlt", options(nomem, nostack));
        }
    }
}

fn run_block_self_test() {
    if !virtio_blk::status_contract_self_test() {
        fail_storage_self_test(b"VirtIO device-status safety self-test failed");
    }

    let Some(info) = virtio_blk::info() else {
        fail_storage_self_test(b"no initialized block device");
    };

    let mut sectors = [0u8; SECTOR_SIZE * 2];
    let requests_before_read = virtio_blk::submitted_requests();
    match virtio_blk::read_sectors(1, &mut sectors) {
        Ok(()) => {}
        Err(BlockError::Timeout) => {
            fail_storage_self_test(b"virtqueue completion timed out");
        }
        Err(BlockError::InvalidCompletionId(id)) => {
            serial_write(b"Unexpected virtqueue completion ID: ");
            serial_write_u64(u64::from(id));
            serial_write(b"\r\n");
            fail_storage_self_test(b"invalid completion descriptor ID");
        }
        Err(BlockError::DeviceStatus(status)) => {
            serial_write(b"VirtIO block request status: ");
            serial_write_u64(u64::from(status));
            serial_write(b"\r\n");
            fail_storage_self_test(b"device rejected the read request");
        }
        Err(BlockError::OutOfRange) => {
            fail_storage_self_test(b"read request exceeded device capacity");
        }
        Err(BlockError::InvalidBufferLength) => {
            fail_storage_self_test(b"read buffer is not sector aligned");
        }
        Err(BlockError::ReadOnly) => {
            fail_storage_self_test(b"unexpected read-only block device");
        }
        Err(BlockError::UnsupportedOperation) => {
            fail_storage_self_test(b"unexpected unsupported block operation");
        }
        Err(BlockError::DeviceError) => {
            fail_storage_self_test(b"unspecified block device error");
        }
        Err(BlockError::NotReady) => {
            fail_storage_self_test(b"block device is no longer ready");
        }
        Err(BlockError::LockTimeout) => {
            fail_storage_self_test(b"unexpected block-device lock timeout");
        }
        Err(BlockError::DirtyGenerationMismatch) => {
            fail_storage_self_test(b"unexpected block write-generation mismatch");
        }
    }

    if virtio_blk::submitted_requests().wrapping_sub(requests_before_read) != 1 {
        fail_storage_self_test(b"two-sector read was not submitted as one VirtIO request");
    }

    const FIRST_EXPECTED: &[u8] = b"SHINU-VIRTIO-BLOCK-TEST";
    const SECOND_EXPECTED: &[u8] = b"SHINU-VIRTIO-SECOND-SECTOR";
    if &sectors[..FIRST_EXPECTED.len()] != FIRST_EXPECTED {
        fail_storage_self_test(b"first sector contents did not match the test image");
    }
    if &sectors[SECTOR_SIZE..SECTOR_SIZE + SECOND_EXPECTED.len()] != SECOND_EXPECTED {
        fail_storage_self_test(b"second sector contents did not match the test image");
    }

    let mut out_of_range_buffer = [0u8; SECTOR_SIZE];
    if virtio_blk::read_sectors(info.capacity_sectors, &mut out_of_range_buffer)
        != Err(BlockError::OutOfRange)
    {
        fail_storage_self_test(b"out-of-range read was not rejected");
    }

    let mut unaligned_buffer = [0u8; 1];
    if virtio_blk::read_sectors(0, &mut unaligned_buffer) != Err(BlockError::InvalidBufferLength) {
        fail_storage_self_test(b"non-sector-aligned read buffer was not rejected");
    }

    const BATCH_SECTOR_COUNT: usize = virtio_blk::MAX_TRANSFER_SECTORS + 1;
    let mut batch_data = alloc::vec![0u8; SECTOR_SIZE * BATCH_SECTOR_COUNT];
    for (index, byte) in batch_data.iter_mut().enumerate() {
        *byte = (index.wrapping_mul(37).wrapping_add(index / SECTOR_SIZE)) as u8;
    }
    let write_marker = b"SHINU-VIRTIO-WRITE-TEST";
    batch_data[..write_marker.len()].copy_from_slice(write_marker);

    let expected_batch_requests =
        BATCH_SECTOR_COUNT.div_ceil(virtio_blk::MAX_TRANSFER_SECTORS) as u64;
    let requests_before_write = virtio_blk::submitted_requests();
    if virtio_blk::write_sectors(3, &batch_data).is_err() {
        fail_storage_self_test(b"VirtIO block multi-sector write failed");
    }
    let write_requests = virtio_blk::submitted_requests().wrapping_sub(requests_before_write);
    if write_requests != expected_batch_requests {
        fail_storage_self_test(b"VirtIO block write did not use the expected number of batches");
    }

    if info.flush_supported {
        if virtio_blk::flush().is_err() {
            fail_storage_self_test(b"VirtIO block flush request failed");
        }
        serial_write(b"VirtIO block cache flush: verified\r\n");
        serial_write(b"SHINU_VIRTIO_BLK_FLUSH_OK\r\n");
    } else {
        serial_write(b"VirtIO block cache flush: not advertised by device\r\n");
    }

    batch_data.fill(0);
    let requests_before_batch_read = virtio_blk::submitted_requests();
    if virtio_blk::read_sectors(3, &mut batch_data).is_err() {
        fail_storage_self_test(b"VirtIO block multi-sector read failed");
    }
    let read_requests = virtio_blk::submitted_requests().wrapping_sub(requests_before_batch_read);
    if read_requests != expected_batch_requests {
        fail_storage_self_test(b"VirtIO block read did not use the expected number of batches");
    }
    for (index, byte) in batch_data.iter().copied().enumerate() {
        let expected = if index < write_marker.len() {
            write_marker[index]
        } else {
            (index.wrapping_mul(37).wrapping_add(index / SECTOR_SIZE)) as u8
        };
        if byte != expected {
            fail_storage_self_test(b"VirtIO block batched read-back contents were incorrect");
        }
    }

    serial_write(b"VirtIO block batch: ");
    serial_write_u64(BATCH_SECTOR_COUNT as u64);
    serial_write(b" sectors round-tripped using ");
    serial_write_u64(read_requests);
    serial_write(b" read and ");
    serial_write_u64(write_requests);
    serial_write(b" write requests; maximum batch ");
    serial_write_u64(virtio_blk::MAX_TRANSFER_SECTORS as u64);
    serial_write(b" sectors\r\n");
    serial_write(b"SHINU_VIRTIO_BLK_BATCH_OK\r\n");

    if virtio_blk::msix_enabled() {
        if virtio_blk::completion_interrupt_count() == 0 {
            fail_storage_self_test(b"VirtIO MSI-X queue completion interrupt was not observed");
        }
        serial_write(b"VirtIO MSI-X completion: verified\r\n");
        serial_write(b"SHINU_VIRTIO_MSIX_COMPLETION_OK\r\n");
    }

    serial_write(b"VirtIO block read/write bounds and batched round-trip verified\r\n");
    serial_write(b"SHINU_VIRTIO_BLK_READ_OK\r\n");
    serial_write(b"SHINU_VIRTIO_BLK_WRITE_OK\r\n");
}

fn read_provisioning_line(prompt: &[u8], input: &mut [u8]) -> Option<usize> {
    serial_write(prompt);
    match tty::read(input) {
        Ok(length) => Some(length.saturating_sub(1)),
        Err(_) => None,
    }
}

fn parse_provisioning_gib(input: &[u8]) -> Option<u64> {
    if input.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for byte in input {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add(u64::from(*byte - b'0'))?;
    }
    (value > 0).then_some(value)
}

fn report_mounted_root(info: vfs::MountInfo, provisioned: bool) {
    match info.filesystem {
        vfs::FilesystemType::Jfs => {
            if provisioned {
                serial_write(b"New JFS partition formatted and mounted at /: LBA ");
            } else {
                serial_write(b"JFS root mounted at /: partition LBA ");
            }
        }
        vfs::FilesystemType::Fat32 => {
            if provisioned {
                serial_write(b"New FAT32 compatibility partition formatted and mounted at /: LBA ");
            } else {
                serial_write(b"FAT32 compatibility root mounted at /: partition LBA ");
            }
        }
    }
    serial_write_u64(info.partition_start_lba);
    serial_write(b", ");
    serial_write_u64(info.total_sectors);
    serial_write(b" sectors, ");
    serial_write_u64(info.cluster_count);
    serial_write(b" allocation units\r\n");
    serial_write(b"Volume capacity: ");
    serial_write_u64(info.total_bytes);
    serial_write(b" bytes\r\n");
    serial_write(b"Available space: ");
    serial_write_u64(info.free_bytes);
    serial_write(b" bytes\r\n");
    serial_write(b"Filesystem access: ");
    serial_write(if info.read_only {
        b"read-only\r\n"
    } else {
        b"read-write\r\n"
    });
    match info.filesystem {
        vfs::FilesystemType::Jfs => serial_write(b"SHINU_VFS_JFS_READY\r\n"),
        vfs::FilesystemType::Fat32 => serial_write(b"SHINU_VFS_FAT32_READY\r\n"),
    }
    if provisioned {
        match info.filesystem {
            vfs::FilesystemType::Jfs => serial_write(b"SHINU_VFS_JFS_PROVISIONED\r\n"),
            vfs::FilesystemType::Fat32 => serial_write(b"SHINU_VFS_FAT32_PROVISIONED\r\n"),
        }
    }
}

fn initialize_vfs(vfs_test: bool, provisioning_test: bool) -> StorageStartupOutcome {
    let vfs_initialization = vfs::initialize();
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"AFTER_VFS_DISCOVERY");
    match vfs_initialization {
        Ok(Some(info)) => {
            report_mounted_root(info, false);
            StorageStartupOutcome::ExistingRoot
        }
        Ok(None) if provisioning_test => {
            serial_write(b"SHINU_VFS_PROVISION_TEST_MODE\r\n");
            let plan = match vfs::plan_root_custom_gib(1) {
                Ok(plan) => plan,
                Err(_) => fail_storage_self_test(b"test provisioning plan could not be created"),
            };
            serial_write(b"SHINU_VFS_PROVISION_PLAN=");
            serial_write(alloc::format!("{plan:?}").as_bytes());
            serial_write(b"\r\n");
            let info = match vfs::commit_root_provisioning(plan) {
                Ok(info) => info,
                Err(error) => {
                    serial_write(b"SHINU_VFS_PROVISION_ERROR=");
                    serial_write(alloc::format!("{error:?}").as_bytes());
                    serial_write(b"\r\n");
                    fail_storage_self_test(b"test provisioning failed");
                }
            };
            report_mounted_root(info, true);
            StorageStartupOutcome::ProvisionedRoot
        }
        Ok(None) if vfs_test => fail_storage_self_test(b"requested root filesystem was not found"),
        Ok(None) if virtio_blk::info().is_none() => {
            serial_write(b"No usable VirtIO block device is available; disk was not modified.\r\n");
            StorageStartupOutcome::DeviceUnavailable
        }
        Ok(None) => {
            serial_write(b"No mountable JFS root volume found. Inspecting partition table without writing.\r\n");
            let provisioning_info = vfs::provisioning_info();
            #[cfg(feature = "smp-test-hooks")]
            report_scheduler_active(b"AFTER_PROVISIONING_INFO");
            let info = match provisioning_info {
                Ok(info) => info,
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::ExistingFat32Damaged,
                )) => {
                    serial_write(b"An existing FAT32 compatibility volume appears damaged; disk left unchanged.\r\n");
                    return StorageStartupOutcome::RecoveryRequired(
                        RecoveryReason::Fat32MountFailed,
                    );
                }
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::ReadOnly,
                )) => {
                    serial_write(b"Storage device is read-only; disk left unchanged.\r\n");
                    return StorageStartupOutcome::RecoveryRequired(
                        RecoveryReason::ReadOnlyStorage,
                    );
                }
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::InvalidTable
                    | crate::partition_provision::ProvisionError::DegradedGpt,
                )) => {
                    serial_write(b"Partition table validation failed; disk left unchanged.\r\n");
                    return StorageStartupOutcome::RecoveryRequired(
                        RecoveryReason::PartitionTableInvalid,
                    );
                }
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::NoFreeExtent
                    | crate::partition_provision::ProvisionError::NoFreeEntry,
                )) => {
                    serial_write(
                        b"No safe free partition extent is available; disk left unchanged.\r\n",
                    );
                    return StorageStartupOutcome::RecoveryRequired(
                        RecoveryReason::NoEligibleExtent,
                    );
                }
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::Block(_),
                )) => {
                    serial_write(b"Block storage I/O failed during partition inspection; disk left unchanged.\r\n");
                    return StorageStartupOutcome::RecoveryRequired(
                        RecoveryReason::BlockDeviceUnavailable,
                    );
                }
                Err(_) => {
                    serial_write(b"Safe JFS provisioning is unavailable; disk left unchanged.\r\n");
                    return StorageStartupOutcome::RecoveryRequired(
                        RecoveryReason::ProvisioningUnavailable,
                    );
                }
            };
            serial_write(b"Storage device: VirtIO block device\r\n");
            serial_write(b"Partition table: ");
            match info.table {
                crate::partition_provision::PartitionTable::Mbr => serial_write(b"MBR\r\n"),
                crate::partition_provision::PartitionTable::Gpt => serial_write(b"GPT\r\n"),
            }
            if info.maximum_sectors == 0 {
                serial_write(
                    b"No safe free partition extent is available; disk left unchanged.\r\n",
                );
                return StorageStartupOutcome::RecoveryRequired(RecoveryReason::NoEligibleExtent);
            }
            serial_write(b"Largest eligible contiguous free extent: ");
            serial_write_u64(info.maximum_gib_hundredths / 100);
            serial_write(b".");
            if info.maximum_gib_hundredths % 100 < 10 {
                serial_write(b"0");
            }
            serial_write_u64(info.maximum_gib_hundredths % 100);
            serial_write(b" GiB (");
            serial_write_u64(info.maximum_sectors / 2048);
            serial_write(b" MiB).\r\n");
            let mut input = [0u8; tty::LINE_CAPACITY];
            let Some(length) = read_provisioning_line(
                b"Enter size in whole GiB, 'max' for the largest extent, or 'cancel': ",
                &mut input,
            ) else {
                serial_write(b"Interactive input unavailable; disk left unchanged.\r\n");
                return StorageStartupOutcome::NoRootVolume;
            };
            #[cfg(feature = "smp-test-hooks")]
            report_scheduler_active(b"AFTER_SIZE_INPUT");
            let choice = &input[..length];
            let plan = if choice.eq_ignore_ascii_case(b"cancel") {
                serial_write(b"Provisioning cancelled; disk left unchanged.\r\n");
                return StorageStartupOutcome::NoRootVolume;
            } else if choice.eq_ignore_ascii_case(b"max") {
                vfs::plan_root_maximum()
            } else if let Some(gib) = parse_provisioning_gib(choice) {
                vfs::plan_root_custom_gib(gib)
            } else {
                serial_write(b"Invalid size selection; disk left unchanged.\r\n");
                return StorageStartupOutcome::NoRootVolume;
            };
            let plan = match plan {
                Ok(plan) => plan,
                Err(_) => {
                    serial_write(
                        b"Requested size is unavailable or invalid; disk left unchanged.\r\n",
                    );
                    return StorageStartupOutcome::NoRootVolume;
                }
            };
            #[cfg(feature = "smp-test-hooks")]
            report_scheduler_active(b"AFTER_SIZE_PLAN");
            serial_write(b"Proposed JFS partition: LBA ");
            serial_write_u64(plan.start_lba);
            serial_write(b" through ");
            serial_write_u64(plan.end_lba_inclusive());
            serial_write(b" (");
            serial_write_u64(plan.sector_count);
            serial_write(b" sectors).\r\nOnly this new partition will be formatted; existing partitions and their data will not be modified.\r\n");
            let Some(confirm_length) = read_provisioning_line(
                b"Type 'yes' to commit partition metadata and format, or anything else to cancel: ",
                &mut input,
            ) else {
                serial_write(b"Interactive confirmation unavailable; disk left unchanged.\r\n");
                return StorageStartupOutcome::NoRootVolume;
            };
            #[cfg(feature = "smp-test-hooks")]
            report_scheduler_active(b"AFTER_CONFIRM_INPUT");
            if !input[..confirm_length].eq_ignore_ascii_case(b"yes") {
                serial_write(b"Provisioning cancelled; disk left unchanged.\r\n");
                return StorageStartupOutcome::NoRootVolume;
            }
            let provisioning_commit = vfs::commit_root_provisioning(plan);
            #[cfg(feature = "smp-test-hooks")]
            report_scheduler_active(b"AFTER_PROVISIONING_COMMIT");
            match provisioning_commit {
                Ok(info) => {
                    report_mounted_root(info, true);
                    StorageStartupOutcome::ProvisionedRoot
                }
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::StalePlan,
                )) => {
                    serial_write(b"The disk changed after the provisioning plan was displayed; no stale plan was committed.\r\n");
                    StorageStartupOutcome::RecoveryRequired(RecoveryReason::StaleProvisioningPlan)
                }
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::VerificationFailed,
                )) => {
                    serial_write(b"Partition metadata verification failed; provisioning state is uncertain and automatic retry is disabled.\r\n");
                    StorageStartupOutcome::RecoveryRequired(RecoveryReason::ProvisioningIncomplete)
                }
                Err(vfs::VfsError::Provisioning(
                    crate::partition_provision::ProvisionError::Block(_),
                )) => {
                    serial_write(b"Block storage I/O failed during partition commit; automatic retry is disabled.\r\n");
                    StorageStartupOutcome::RecoveryRequired(RecoveryReason::ProvisioningIncomplete)
                }
                Err(vfs::VfsError::ProvisioningIncompleteJfs(_)) => {
                    serial_write(b"JFS formatting failed after partition commit. The disk may contain an incomplete filesystem; no automatic retry will be attempted.\r\n");
                    StorageStartupOutcome::RecoveryRequired(RecoveryReason::ProvisioningIncomplete)
                }
                Err(_) => {
                    serial_write(b"JFS provisioning failed. Existing data was not automatically reformatted.\r\n");
                    StorageStartupOutcome::RecoveryRequired(RecoveryReason::ProvisioningUnavailable)
                }
            }
        }
        Err(vfs::VfsError::Fat32(_)) => {
            serial_write(b"An existing FAT32 compatibility partition appears damaged or unsupported; disk left unchanged.\r\n");
            if vfs_test {
                fail_storage_self_test(b"requested root filesystem could not be mounted");
            }
            StorageStartupOutcome::RecoveryRequired(RecoveryReason::Fat32MountFailed)
        }
        Err(vfs::VfsError::Jfs(_)) => {
            serial_write(
                b"An existing JFS root volume could not be mounted; it was not reformatted.\r\n",
            );
            if vfs_test {
                fail_storage_self_test(b"requested JFS root filesystem could not be mounted");
            }
            StorageStartupOutcome::RecoveryRequired(RecoveryReason::JfsMountFailed)
        }
        Err(vfs::VfsError::Partition(_)) => {
            serial_write(b"Partition table validation failed; disk left unchanged.\r\n");
            if vfs_test {
                fail_storage_self_test(b"requested root filesystem could not be mounted");
            }
            StorageStartupOutcome::RecoveryRequired(RecoveryReason::PartitionTableInvalid)
        }
        Err(vfs::VfsError::Block(_)) => {
            serial_write(
                b"Block storage I/O failed during root discovery; disk was not reformatted.\r\n",
            );
            if vfs_test {
                fail_storage_self_test(b"block storage failed during root discovery");
            }
            StorageStartupOutcome::RecoveryRequired(RecoveryReason::BlockDeviceUnavailable)
        }
        Err(vfs::VfsError::ProvisioningIncompleteJfs(_)) => {
            serial_write(b"Root provisioning is incomplete; automatic formatting is disabled.\r\n");
            StorageStartupOutcome::RecoveryRequired(RecoveryReason::ProvisioningIncomplete)
        }
        Err(_) => {
            serial_write(b"Root filesystem initialization failed; disk left unchanged.\r\n");
            if vfs_test {
                fail_storage_self_test(b"requested VFS could not be mounted");
            }
            StorageStartupOutcome::RecoveryRequired(RecoveryReason::ProvisioningUnavailable)
        }
    }
}

fn run_jfs_vfs_self_test() {
    serial_write(b"SHINU_VFS_JFS_TEST_BEGIN\r\n");
    let mut a = match vfs::create(b"/tmp/jfs-a.bin") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS could not create the first fragmented test file"),
    };
    let mut b = match vfs::create(b"/tmp/jfs-b.bin") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS could not create the second fragmented test file"),
    };
    let a_block = alloc::vec![0xA5; crate::jfs::BLOCK_SIZE];
    let b_block = alloc::vec![0x5A; crate::jfs::BLOCK_SIZE];
    if vfs::write(&mut a, &a_block).ok() != Some(crate::jfs::BLOCK_SIZE)
        || vfs::write(&mut b, &b_block).ok() != Some(crate::jfs::BLOCK_SIZE)
    {
        fail_storage_self_test(b"JFS initial file writes failed");
    }
    for _ in 0..3 {
        if vfs::write(&mut a, &a_block).ok() != Some(crate::jfs::BLOCK_SIZE)
            || vfs::write(&mut b, &b_block).ok() != Some(crate::jfs::BLOCK_SIZE)
        {
            fail_storage_self_test(b"JFS fragmented allocation failed");
        }
    }
    if vfs::write(&mut a, &a_block).ok() != Some(crate::jfs::BLOCK_SIZE)
        || a.size() != (5 * crate::jfs::BLOCK_SIZE) as u64
    {
        fail_storage_self_test(b"JFS external extent-tree allocation failed");
    }
    if a.seek(0).is_err() {
        fail_storage_self_test(b"JFS fragmented file seek failed");
    }
    let mut contents = alloc::vec![0u8; 5 * crate::jfs::BLOCK_SIZE];
    if vfs::read(&mut a, &mut contents).ok() != Some(contents.len())
        || contents
            .chunks_exact(crate::jfs::BLOCK_SIZE)
            .any(|block| block.iter().any(|byte| *byte != 0xA5))
    {
        fail_storage_self_test(b"JFS external extent-tree read-back failed");
    }
    if a.set_len((4 * crate::jfs::BLOCK_SIZE) as u64).is_err() {
        fail_storage_self_test(b"JFS extent-tree truncation failed");
    }
    drop(a);
    drop(b);

    if vfs::rename(b"/tmp/jfs-a.bin", b"/tmp/jfs-renamed.bin").is_err() {
        fail_storage_self_test(b"JFS file rename failed");
    }
    if vfs::copy(b"/tmp/jfs-b.bin", b"/tmp/jfs-copy.bin").ok()
        != Some((4 * crate::jfs::BLOCK_SIZE) as u64)
    {
        fail_storage_self_test(b"JFS file copy failed");
    }
    if vfs::remove_file(b"/tmp/jfs-renamed.bin").is_err()
        || vfs::remove_file(b"/tmp/jfs-b.bin").is_err()
        || vfs::remove_file(b"/tmp/jfs-copy.bin").is_err()
    {
        fail_storage_self_test(b"JFS file removal failed");
    }
    serial_write(b"SHINU_VFS_JFS_EXTENT_TREE_OK\r\n");

    if vfs::create_directory(b"/tmp/jfs-dir").is_err() {
        fail_storage_self_test(b"JFS directory creation failed");
    }
    for index in 0..190 {
        let path = alloc::format!("/tmp/jfs-dir/f{index:03}.txt");
        let file = match vfs::create(path.as_bytes()) {
            Ok(file) => file,
            Err(_) => fail_storage_self_test(b"JFS multi-block directory entry creation failed"),
        };
        drop(file);
    }
    let mut entries = 0usize;
    if vfs::list_directory(b"/tmp/jfs-dir", |_| entries += 1).is_err() || entries != 190 {
        fail_storage_self_test(b"JFS multi-block directory iteration failed");
    }
    let directory = match vfs::open_directory(b"/tmp/jfs-dir") {
        Ok(directory) => directory,
        Err(_) => fail_storage_self_test(b"JFS directory handle open failed"),
    };
    if vfs::remove_directory(b"/tmp/jfs-dir") != Err(vfs::VfsError::Busy) {
        fail_storage_self_test(b"JFS removed a directory with a live handle");
    }
    drop(directory);
    for index in 0..190 {
        let path = alloc::format!("/tmp/jfs-dir/f{index:03}.txt");
        if vfs::remove_file(path.as_bytes()).is_err() {
            fail_storage_self_test(b"JFS multi-block directory file cleanup failed");
        }
    }
    if vfs::remove_directory(b"/tmp/jfs-dir").is_err() {
        fail_storage_self_test(b"JFS empty multi-block directory removal failed");
    }
    serial_write(b"SHINU_VFS_JFS_DIRECTORY_GROWTH_OK\r\n");

    if vfs::create_directory(b"/tmp/jfs-from").is_err()
        || vfs::create_directory(b"/tmp/jfs-to").is_err()
    {
        fail_storage_self_test(b"JFS cross-directory setup failed");
    }
    let mut nested = match vfs::create(b"/tmp/jfs-from/nested.txt") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS nested file creation failed"),
    };
    if vfs::write(&mut nested, b"Jidaifs filesystem test").is_err() {
        fail_storage_self_test(b"JFS nested file write failed");
    }
    drop(nested);
    if vfs::rename(b"/tmp/jfs-from/nested.txt", b"/tmp/jfs-to/nested.txt").is_err()
        || vfs::remove_directory(b"/tmp/jfs-from").is_err()
    {
        fail_storage_self_test(b"JFS cross-directory move failed");
    }
    let mut nested = match vfs::open(b"/tmp/jfs-to/nested.txt") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS moved file could not be reopened"),
    };
    let mut moved = [0u8; 32];
    let expected = b"Jidaifs filesystem test";
    if vfs::read(&mut nested, &mut moved).ok() != Some(expected.len())
        || &moved[..expected.len()] != expected
    {
        fail_storage_self_test(b"JFS cross-directory move changed file contents");
    }
    drop(nested);
    if vfs::remove_file(b"/tmp/jfs-to/nested.txt").is_err()
        || vfs::remove_directory(b"/tmp/jfs-to").is_err()
    {
        fail_storage_self_test(b"JFS nested file cleanup failed");
    }
    serial_write(b"SHINU_VFS_JFS_MUTATIONS_OK\r\n");

    let unicode_path = "/tmp/résumé-資料.txt".as_bytes();
    let mut upper = match vfs::create(b"/tmp/Jfs-Case.txt") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS could not create the uppercase case-test name"),
    };
    let mut lower = match vfs::create(b"/tmp/jfs-case.txt") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS could not create the lowercase case-test name"),
    };
    let mut unicode = match vfs::create(unicode_path) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS could not create a UTF-8 filename"),
    };
    if vfs::write(&mut upper, b"UPPER").ok() != Some(5)
        || vfs::write(&mut lower, b"lower").ok() != Some(5)
        || vfs::write(&mut unicode, b"UTF-8").ok() != Some(5)
    {
        fail_storage_self_test(b"JFS case-sensitive or UTF-8 file writes failed");
    }
    drop(upper);
    drop(lower);
    drop(unicode);

    let mut upper = match vfs::open(b"/tmp/Jfs-Case.txt") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS uppercase filename lookup failed"),
    };
    let mut lower = match vfs::open(b"/tmp/jfs-case.txt") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS lowercase filename lookup failed"),
    };
    let mut unicode = match vfs::open(unicode_path) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"JFS UTF-8 filename lookup failed"),
    };
    let mut upper_bytes = [0u8; 5];
    let mut lower_bytes = [0u8; 5];
    let mut unicode_bytes = [0u8; 5];
    if vfs::read(&mut upper, &mut upper_bytes).ok() != Some(5)
        || vfs::read(&mut lower, &mut lower_bytes).ok() != Some(5)
        || vfs::read(&mut unicode, &mut unicode_bytes).ok() != Some(5)
        || &upper_bytes != b"UPPER"
        || &lower_bytes != b"lower"
        || &unicode_bytes != b"UTF-8"
    {
        fail_storage_self_test(b"JFS case-sensitive or UTF-8 file read-back failed");
    }
    drop(upper);
    drop(lower);
    drop(unicode);
    if !matches!(
        vfs::open(b"/tmp/JFS-CASE.txt"),
        Err(vfs::VfsError::Jfs(crate::jfs::Error::NotFound))
    ) {
        fail_storage_self_test(b"JFS incorrectly folded case during path lookup");
    }
    if vfs::remove_file(b"/tmp/Jfs-Case.txt").is_err()
        || vfs::remove_file(b"/tmp/jfs-case.txt").is_err()
        || vfs::remove_file(unicode_path).is_err()
    {
        fail_storage_self_test(b"JFS case-sensitive and UTF-8 test cleanup failed");
    }
    serial_write(b"SHINU_VFS_JFS_NAMES_OK\r\n");

    run_jfs_reboot_persistence_self_test();
    run_jfs_exec_fixture_self_test();
    serial_write(b"SHINU_VFS_JFS_TEST_OK\r\n");
}

fn build_jfs_exec_test_elf() -> Vec<u8> {
    const CODE: [u8; 30] = [
        0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, SYS_WRITE
        0x48, 0x8D, 0x3D, 0x12, 0x00, 0x00, 0x00, // lea rdi, [rip + message]
        0xBE, 0x13, 0x00, 0x00, 0x00, // mov esi, message length
        0xCD, 0x80, // int 0x80
        0xB8, 0x00, 0x00, 0x00, 0x00, // mov eax, SYS_EXIT
        0x31, 0xFF, // xor edi, edi
        0xCD, 0x80, // int 0x80
        0x0F, 0x0B, // ud2 if exit unexpectedly returns
    ];
    const MESSAGE: &[u8] = b"SHINU_JFS_EXEC_OK\r\n";
    fn put_u16(image: &mut [u8], offset: usize, value: u16) {
        image[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    fn put_u32(image: &mut [u8], offset: usize, value: u32) {
        image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn put_u64(image: &mut [u8], offset: usize, value: u64) {
        image[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    let segment_size = (CODE.len() + MESSAGE.len()) as u64;
    let mut image = alloc::vec![0u8; 0x1000 + segment_size as usize];
    image[..4].copy_from_slice(b"\x7FELF");
    image[4] = 2;
    image[5] = 1;
    image[6] = 1;
    put_u16(&mut image, 16, 2);
    put_u16(&mut image, 18, 0x3E);
    put_u32(&mut image, 20, 1);
    put_u64(&mut image, 24, 0x0040_0000);
    put_u64(&mut image, 32, 64);
    put_u32(&mut image, 48, 0);
    put_u16(&mut image, 52, 64);
    put_u16(&mut image, 54, 56);
    put_u16(&mut image, 56, 1);
    put_u16(&mut image, 58, 64);

    put_u32(&mut image, 64, 1);
    put_u32(&mut image, 68, 5);
    put_u64(&mut image, 72, 0x1000);
    put_u64(&mut image, 80, 0x0040_0000);
    put_u64(&mut image, 88, 0);
    put_u64(&mut image, 96, segment_size);
    put_u64(&mut image, 104, segment_size);
    put_u64(&mut image, 112, 4096);

    image[0x1000..0x1000 + CODE.len()].copy_from_slice(&CODE);
    image[0x1000 + CODE.len()..].copy_from_slice(MESSAGE);
    image
}

fn run_jfs_exec_fixture_self_test() {
    const PATH: &[u8] = b"/bin/sh.elf";
    let expected = build_jfs_exec_test_elf();
    match vfs::open(PATH) {
        Ok(mut file) => {
            if file.size() != expected.len() as u64 {
                fail_storage_self_test(b"JFS executable fixture size changed across reboot");
            }
            let mut actual = alloc::vec![0u8; expected.len()];
            if vfs::read(&mut file, &mut actual).ok() != Some(expected.len()) || actual != expected
            {
                fail_storage_self_test(b"JFS executable fixture changed across reboot");
            }
            serial_write(b"SHINU_VFS_JFS_EXEC_FIXTURE_PERSISTED\r\n");
        }
        Err(vfs::VfsError::Jfs(crate::jfs::Error::NotFound)) => {
            let mut file = match vfs::create(PATH) {
                Ok(file) => file,
                Err(_) => fail_storage_self_test(b"JFS executable fixture creation failed"),
            };
            if vfs::write(&mut file, &expected).ok() != Some(expected.len()) {
                fail_storage_self_test(b"JFS executable fixture write failed");
            }
            drop(file);
            serial_write(b"SHINU_VFS_JFS_EXEC_FIXTURE_CREATED\r\n");
        }
        Err(_) => fail_storage_self_test(b"JFS executable fixture lookup failed"),
    }
}

fn run_jfs_reboot_persistence_self_test() {
    const PATH: &[u8] = b"/var/.shinu-jfs-reboot-marker";
    const CONTENT: &[u8] = b"SHINU-JFS-REBOOT-PERSISTENCE-V1";
    match vfs::open(PATH) {
        Ok(mut file) => {
            let mut actual = [0u8; CONTENT.len()];
            if file.size() != CONTENT.len() as u64
                || vfs::read(&mut file, &mut actual).ok() != Some(CONTENT.len())
                || actual.as_slice() != CONTENT
            {
                fail_storage_self_test(b"JFS reboot persistence marker is invalid");
            }
            serial_write(b"SHINU_VFS_JFS_REBOOT_MOUNT_OK\r\n");
        }
        Err(vfs::VfsError::Jfs(crate::jfs::Error::NotFound)) => {
            let mut file = match vfs::create(PATH) {
                Ok(file) => file,
                Err(_) => fail_storage_self_test(b"JFS reboot persistence marker creation failed"),
            };
            if vfs::write(&mut file, CONTENT).ok() != Some(CONTENT.len()) {
                fail_storage_self_test(b"JFS reboot persistence marker write failed");
            }
            drop(file);
            serial_write(b"SHINU_VFS_JFS_REBOOT_MARKER_CREATED\r\n");
        }
        Err(_) => fail_storage_self_test(b"JFS reboot persistence marker lookup failed"),
    }
}

fn run_vfs_self_test() {
    if split_two_paths(b"\"old long name.txt\" \"new long name.txt\"").is_none_or(
        |(source, destination)| {
            source != b"old long name.txt" || destination != b"new long name.txt"
        },
    ) || split_two_paths(b"old.txt new.txt extra").is_some()
    {
        fail_storage_self_test(b"shell two-path parser mishandled quoted or trailing arguments");
    }
    if parse_path_argument(b"\"Long filename.txt\"") != Some(&b"Long filename.txt"[..]) {
        fail_storage_self_test(b"shell quoted path parsing failed");
    }
    if split_path_and_text(b"\"Long filename.txt\" sample text")
        .is_none_or(|(path, content)| path != b"Long filename.txt" || content != b"sample text")
    {
        fail_storage_self_test(b"shell quoted path and text parsing failed");
    }
    if !crate::fat32_lfn::self_test() {
        fail_storage_self_test(b"VFAT long-name codec self-test failed");
    }
    serial_write(b"SHINU_VFS_TEST_PARSER_OK\r\n");

    const EXPECTED: &[u8] = b"Shinu OS FAT32 VFS is online.\n";
    serial_write(b"SHINU_VFS_TEST_OPEN_BEGIN\r\n");
    let mut file = match vfs::open(b"/README.TXT") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open the FAT32 test file"),
    };
    serial_write(b"SHINU_VFS_TEST_OPEN_OK\r\n");

    if file.size() != EXPECTED.len() as u64 || file.position() != 0 {
        fail_storage_self_test(b"FAT32 file metadata did not match the test image");
    }

    let mut contents = [0u8; 64];
    serial_write(b"SHINU_VFS_TEST_READ_BEGIN\r\n");
    let bytes_read = match vfs::read(&mut file, &mut contents) {
        Ok(bytes_read) => bytes_read,
        Err(_) => fail_storage_self_test(b"FAT32 file read failed"),
    };
    serial_write(b"SHINU_VFS_TEST_READ_OK\r\n");
    if bytes_read != EXPECTED.len() || &contents[..bytes_read] != EXPECTED {
        fail_storage_self_test(b"FAT32 file contents did not match the test image");
    }
    if file.position() != EXPECTED.len() as u64 {
        fail_storage_self_test(b"FAT32 file cursor did not advance after reading");
    }

    serial_write(b"SHINU_VFS_TEST_EOF_BEGIN\r\n");
    if vfs::read(&mut file, &mut contents).ok() != Some(0) {
        fail_storage_self_test(b"FAT32 end-of-file handling failed");
    }
    serial_write(b"SHINU_VFS_TEST_EOF_OK\r\n");

    serial_write(b"SHINU_VFS_TEST_REWIND_BEGIN\r\n");
    file.rewind();
    if file.position() != 0 {
        fail_storage_self_test(b"FAT32 rewind did not reset the file cursor");
    }
    serial_write(b"SHINU_VFS_TEST_REWIND_OK\r\n");
    let mut prefix = [0u8; 6];
    serial_write(b"SHINU_VFS_TEST_PREFIX_READ_BEGIN\r\n");
    let prefix_length = match vfs::read(&mut file, &mut prefix) {
        Ok(prefix_length) => prefix_length,
        Err(_) => fail_storage_self_test(b"FAT32 rewind/read failed"),
    };
    serial_write(b"SHINU_VFS_TEST_PREFIX_READ_OK\r\n");
    if prefix_length != prefix.len() || &prefix != b"Shinu " {
        fail_storage_self_test(b"FAT32 rewind returned unexpected data");
    }
    if file.position() != prefix.len() as u64 {
        fail_storage_self_test(b"FAT32 cursor was incorrect after the rewound read");
    }

    serial_write(b"SHINU_VFS_TEST_LFN_OPEN_BEGIN\r\n");
    let mut existing_long_file = match vfs::open("Existing long filename.txt".as_bytes()) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not resolve a pre-existing VFAT long filename"),
    };
    serial_write(b"SHINU_VFS_TEST_LFN_OPEN_OK\r\n");
    const EXISTING_LONG_CONTENT: &[u8] = b"Pre-existing VFAT long filename is readable.\n";
    let mut existing_long_contents = [0u8; 64];
    serial_write(b"SHINU_VFS_TEST_LFN_READ_BEGIN\r\n");
    let existing_long_length = match vfs::read(&mut existing_long_file, &mut existing_long_contents)
    {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read a pre-existing VFAT long filename"),
    };
    serial_write(b"SHINU_VFS_TEST_LFN_READ_OK\r\n");
    if existing_long_length != EXISTING_LONG_CONTENT.len()
        || &existing_long_contents[..existing_long_length] != EXISTING_LONG_CONTENT
    {
        fail_storage_self_test(b"pre-existing VFAT long filename contents were incorrect");
    }
    serial_write(b"SHINU_VFS_TEST_LFN_DROP_BEGIN\r\n");
    drop(existing_long_file);
    serial_write(b"SHINU_VFS_TEST_LFN_DROP_OK\r\n");

    serial_write(b"SHINU_VFS_TEST_MISSING_OPEN_BEGIN\r\n");
    if vfs::open(b"/MISSING.TXT").is_ok() {
        fail_storage_self_test(b"FAT32 lookup accepted a missing file");
    }
    serial_write(b"SHINU_VFS_TEST_MISSING_OPEN_OK\r\n");

    const WRITTEN: [u8; 700] = [b'W'; 700];
    serial_write(b"SHINU_VFS_TEST_CREATE_BEGIN\r\n");
    let mut created = match vfs::create(b"/WRITE.TXT") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a FAT32 test file"),
    };
    serial_write(b"SHINU_VFS_TEST_CREATE_OK\r\n");
    serial_write(b"SHINU_VFS_TEST_WRITE_BEGIN\r\n");
    if vfs::write(&mut created, &WRITTEN).ok() != Some(WRITTEN.len()) {
        fail_storage_self_test(b"FAT32 file write failed");
    }
    serial_write(b"SHINU_VFS_TEST_WRITE_OK\r\n");
    created.rewind();
    let mut written_contents = [0u8; 700];
    serial_write(b"SHINU_VFS_TEST_READBACK_BEGIN\r\n");
    let written_length = match vfs::read(&mut created, &mut written_contents) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read back the FAT32 test file"),
    };
    serial_write(b"SHINU_VFS_TEST_READBACK_OK\r\n");
    if written_length != WRITTEN.len()
        || written_contents != WRITTEN
        || created.size() != WRITTEN.len() as u64
    {
        fail_storage_self_test(b"FAT32 write/read contents or file size were incorrect");
    }
    serial_write(b"SHINU_VFS_TEST_READBACK_VALIDATED\r\n");

    if created.seek(10).is_err() || created.position() != 10 {
        fail_storage_self_test(b"FAT32 seek within an existing file failed");
    }
    if created.seek(WRITTEN.len() as u64 + 1).is_ok() {
        fail_storage_self_test(b"FAT32 seek accepted a position beyond EOF");
    }

    let mut append_file = match vfs::open(b"/WRITE.TXT") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not reopen an existing FAT32 file"),
    };
    if append_file.seek(append_file.size()).is_err() {
        fail_storage_self_test(b"could not seek to EOF for FAT32 append");
    }
    const APPENDED: &[u8] = b"-APPENDED";
    if vfs::write(&mut append_file, APPENDED).ok() != Some(APPENDED.len()) {
        fail_storage_self_test(b"FAT32 append write failed");
    }

    let mut appended_file = match vfs::open(b"/WRITE.TXT") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not reopen the appended FAT32 file"),
    };
    if appended_file.size() != (WRITTEN.len() + APPENDED.len()) as u64
        || appended_file.seek(WRITTEN.len() as u64).is_err()
    {
        fail_storage_self_test(b"FAT32 append size or seek was incorrect");
    }
    let mut appended_contents = [0u8; 16];
    let appended_length = match vfs::read(&mut appended_file, &mut appended_contents) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read appended FAT32 bytes"),
    };
    if appended_length != APPENDED.len() || &appended_contents[..appended_length] != APPENDED {
        fail_storage_self_test(b"FAT32 append read-back contents were incorrect");
    }

    if !matches!(
        vfs::remove_file(b"/WRITE.TXT"),
        Err(crate::vfs::VfsError::Busy)
    ) {
        fail_storage_self_test(b"VFS allowed deletion while a file handle was open");
    }

    if vfs::create(b"/WRITE.TXT").is_ok() {
        fail_storage_self_test(b"FAT32 create accepted an existing file");
    }

    drop(created);
    drop(append_file);
    drop(appended_file);
    if vfs::remove_file(b"/WRITE.TXT").is_err() {
        fail_storage_self_test(b"VFS did not release a file after its final handle was dropped");
    }
    serial_write(b"SHINU_VFS_APPEND_STAGE_OK\r\n");

    let recreated = match vfs::create(b"/WRITE.TXT") {
        Ok(file) => file,
        Err(_) => {
            fail_storage_self_test(b"VFS did not permit a new file after releasing old handles")
        }
    };
    drop(recreated);
    if vfs::remove_file(b"/WRITE.TXT").is_err() {
        fail_storage_self_test(b"VFS retained a stale open-file registry entry after handle drop");
    }

    const TRUNCATE_PATH: &[u8] = b"/TRUNCATE.TXT";
    let mut truncate_file = match vfs::create(TRUNCATE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a file-size test file"),
    };
    const TRUNCATE_INITIAL: [u8; 700] = [b'R'; 700];
    if vfs::write(&mut truncate_file, &TRUNCATE_INITIAL).ok() != Some(TRUNCATE_INITIAL.len()) {
        fail_storage_self_test(b"could not write the initial file-size test contents");
    }
    let mut stale_truncate_handle = match vfs::open(TRUNCATE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open a second file-size test handle"),
    };

    if truncate_file.set_len(100).is_err()
        || truncate_file.size() != 100
        || stale_truncate_handle.refresh().is_err()
        || stale_truncate_handle.size() != 100
    {
        fail_storage_self_test(b"FAT32 shrinking did not update file size across handles");
    }
    truncate_file.rewind();
    let mut truncated_prefix = [0u8; 128];
    let truncated_prefix_length = match vfs::read(&mut truncate_file, &mut truncated_prefix) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read a shrunken FAT32 file"),
    };
    if truncated_prefix_length != 100 || truncated_prefix[..100] != [b'R'; 100] {
        fail_storage_self_test(b"FAT32 shrinking changed data before the new EOF");
    }

    if truncate_file.set_len(700).is_err()
        || stale_truncate_handle.refresh().is_err()
        || stale_truncate_handle.size() != 700
        || stale_truncate_handle.seek(100).is_err()
    {
        fail_storage_self_test(b"FAT32 extension did not refresh the independent handle");
    }
    let mut extended_gap = [0xA5u8; 600];
    let extended_gap_length = match vfs::read(&mut stale_truncate_handle, &mut extended_gap) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read the extended FAT32 file gap"),
    };
    if extended_gap_length != 600 || extended_gap != [0u8; 600] {
        fail_storage_self_test(b"FAT32 extension exposed stale data instead of zero-filled bytes");
    }

    if truncate_file.set_len(0).is_err()
        || truncate_file.size() != 0
        || stale_truncate_handle.refresh().is_err()
        || stale_truncate_handle.size() != 0
    {
        fail_storage_self_test(b"FAT32 zero-length truncation failed");
    }
    if vfs::read(&mut stale_truncate_handle, &mut extended_gap).ok() != Some(0) {
        fail_storage_self_test(b"FAT32 zero-length file did not report EOF");
    }

    if truncate_file.set_len(700).is_err() {
        fail_storage_self_test(b"FAT32 could not extend an empty file");
    }
    truncate_file.rewind();
    let mut zero_extended_file = [0xA5u8; 700];
    let zero_extended_length = match vfs::read(&mut truncate_file, &mut zero_extended_file) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read a zero-extended empty file"),
    };
    if zero_extended_length != 700 || zero_extended_file != [0u8; 700] {
        fail_storage_self_test(
            b"FAT32 extending an empty file did not allocate zero-filled clusters",
        );
    }

    if truncate_file.seek(0).is_err()
        || vfs::write(&mut truncate_file, b"XYZ").ok() != Some(3)
        || truncate_file.set_len(500).is_err()
        || truncate_file.set_len(700).is_err()
    {
        fail_storage_self_test(b"FAT32 truncate/write/re-extend sequence failed");
    }
    truncate_file.rewind();
    let mut rewritten_file = [0xA5u8; 700];
    let rewritten_length = match vfs::read(&mut truncate_file, &mut rewritten_file) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read the truncate/write/re-extend result"),
    };
    if rewritten_length != 700
        || &rewritten_file[..3] != b"XYZ"
        || rewritten_file[3..] != [0u8; 697]
    {
        fail_storage_self_test(b"FAT32 re-extension exposed data from before a previous EOF");
    }

    if !matches!(
        truncate_file.set_len(u64::from(u32::MAX) + 1),
        Err(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::FileTooLarge
        ))
    ) {
        fail_storage_self_test(b"FAT32 accepted a file length beyond the 32-bit size field");
    }

    if truncate_file.set_len(0).is_err() {
        fail_storage_self_test(b"FAT32 final zero-length truncation failed");
    }
    drop(truncate_file);
    drop(stale_truncate_handle);
    if vfs::remove_file(TRUNCATE_PATH).is_err() {
        fail_storage_self_test(b"could not remove the file-size test file");
    }
    serial_write(b"SHINU_VFS_TRUNCATE_STAGE_OK\r\n");

    const SHARED_FILE_PATH: &[u8] = b"/SHARED.TXT";
    let mut shared_writer = match vfs::create(SHARED_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a shared-handle test file"),
    };
    let mut stale_writer = match vfs::open(SHARED_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open a second handle to the same file"),
    };
    let mut stale_reader = match vfs::open(SHARED_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open a third handle to the same file"),
    };

    const SHARED_INITIAL: [u8; 700] = [b'S'; 700];
    if vfs::write(&mut shared_writer, &SHARED_INITIAL).ok() != Some(SHARED_INITIAL.len()) {
        fail_storage_self_test(b"first open handle could not allocate a multi-cluster chain");
    }
    if stale_writer.seek(SHARED_INITIAL.len() as u64).is_err() {
        fail_storage_self_test(b"second open handle did not refresh the file size before seeking");
    }

    const SHARED_EXTENSION_A: [u8; 100] = [b'A'; 100];
    if vfs::write(&mut shared_writer, &SHARED_EXTENSION_A).ok() != Some(SHARED_EXTENSION_A.len()) {
        fail_storage_self_test(b"first open handle could not extend the file");
    }

    const SHARED_EXTENSION_B: [u8; 50] = [b'B'; 50];
    if vfs::write(&mut stale_writer, &SHARED_EXTENSION_B).ok() != Some(SHARED_EXTENSION_B.len()) {
        fail_storage_self_test(b"second open handle could not use the refreshed cluster chain");
    }
    if stale_writer.size() != 800 {
        fail_storage_self_test(b"second open handle overwrote a newer file size");
    }

    if !matches!(
        vfs::remove_file(SHARED_FILE_PATH),
        Err(crate::vfs::VfsError::Busy)
    ) {
        fail_storage_self_test(b"VFS deleted a file that had multiple open handles");
    }

    if stale_reader.refresh().is_err() || stale_reader.size() != 800 {
        fail_storage_self_test(b"third open handle did not refresh the extended file size");
    }
    if stale_reader.seek(700).is_err() {
        fail_storage_self_test(b"third open handle could not seek in the refreshed file");
    }
    let mut shared_tail = [0u8; 100];
    let shared_tail_length = match vfs::read(&mut stale_reader, &mut shared_tail) {
        Ok(length) => length,
        Err(_) => {
            fail_storage_self_test(b"third open handle could not read the extended cluster chain")
        }
    };
    let mut expected_shared_tail = [b'A'; 100];
    expected_shared_tail[..50].fill(b'B');
    if shared_tail_length != expected_shared_tail.len() || shared_tail != expected_shared_tail {
        fail_storage_self_test(b"multiple open handles lost data or used stale file metadata");
    }

    let mut append_first = match vfs::open(SHARED_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open first concurrent-append handle"),
    };
    let mut append_second = match vfs::open(SHARED_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open second concurrent-append handle"),
    };
    if vfs::append(&mut append_first, b"+A").ok() != Some(2)
        || vfs::append(&mut append_second, b"+B").ok() != Some(2)
    {
        fail_storage_self_test(b"VFS append operation failed with multiple open handles");
    }
    let mut appended_tail = [0u8; 4];
    let appended_tail_length = match vfs::read(&mut stale_reader, &mut appended_tail) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read back serialized append operations"),
    };
    if appended_tail_length != 4 || &appended_tail != b"+A+B" {
        fail_storage_self_test(b"append operations did not serialize at the latest EOF");
    }

    drop(shared_writer);
    drop(stale_writer);
    drop(stale_reader);
    drop(append_first);
    drop(append_second);
    if vfs::remove_file(SHARED_FILE_PATH).is_err() {
        fail_storage_self_test(b"VFS did not release the file after all handles were dropped");
    }
    serial_write(b"SHINU_VFS_OPEN_FILES_STAGE_OK\r\n");

    if vfs::create_directory(b"/TESTDIR").is_err() {
        fail_storage_self_test(b"could not create a FAT32 subdirectory");
    }
    let mut saw_nested_directory = false;
    if vfs::list_directory(b"/", |entry| {
        if entry.name == "TESTDIR" && entry.is_directory() {
            saw_nested_directory = true;
        }
    })
    .is_err()
        || !saw_nested_directory
    {
        fail_storage_self_test(b"FAT32 directory listing omitted a created directory");
    }
    let mut nested = match vfs::create(b"/TESTDIR/CHILD.TXT") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a file in a subdirectory"),
    };
    const NESTED_CONTENT: &[u8] = b"Nested FAT32 file.";
    if vfs::write(&mut nested, NESTED_CONTENT).ok() != Some(NESTED_CONTENT.len()) {
        fail_storage_self_test(b"could not write a file in a subdirectory");
    }
    let mut saw_nested_file = false;
    if vfs::list_directory(b"/TESTDIR", |entry| {
        if entry.name == "CHILD.TXT"
            && !entry.is_directory()
            && entry.size == NESTED_CONTENT.len() as u32
        {
            saw_nested_file = true;
        }
    })
    .is_err()
        || !saw_nested_file
    {
        fail_storage_self_test(b"FAT32 subdirectory listing omitted its file");
    }
    if vfs::remove_directory(b"/TESTDIR").is_ok() {
        fail_storage_self_test(b"FAT32 removed a non-empty directory");
    }
    drop(nested);
    if vfs::remove_file(b"/TESTDIR/CHILD.TXT").is_err() {
        fail_storage_self_test(b"could not remove a FAT32 file");
    }
    if vfs::open(b"/TESTDIR/CHILD.TXT").is_ok() {
        fail_storage_self_test(b"FAT32 file lookup found a deleted file");
    }
    if vfs::remove_directory(b"/TESTDIR").is_err() {
        fail_storage_self_test(b"could not remove an empty FAT32 directory");
    }
    if vfs::create(b"/TESTDIR/CHILD.TXT").is_ok() {
        fail_storage_self_test(b"FAT32 lookup accepted a removed directory");
    }
    serial_write(b"SHINU_VFS_DIRECTORY_STAGE_OK\r\n");

    const LONG_FILE_PATH: &[u8] = b"/Long file name with spaces.txt";
    const LONG_FILE_CONTENT: &[u8] = b"Created through VFAT long-name support.";
    serial_write(b"SHINU_VFS_LFN_CREATE_BEGIN\r\n");
    let mut long_file = match vfs::create(LONG_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a file with a long VFAT name"),
    };
    serial_write(b"SHINU_VFS_LFN_CREATE_OK\r\n");
    if vfs::write(&mut long_file, LONG_FILE_CONTENT).ok() != Some(LONG_FILE_CONTENT.len()) {
        fail_storage_self_test(b"could not write a file with a long VFAT name");
    }
    serial_write(b"SHINU_VFS_LFN_WRITE_OK\r\n");

    let mut reopened_long_file = match vfs::open(LONG_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not reopen a file by its VFAT long name"),
    };
    serial_write(b"SHINU_VFS_LFN_OPEN_OK\r\n");
    let mut long_contents = [0u8; 64];
    let long_length = match vfs::read(&mut reopened_long_file, &mut long_contents) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read a file by its VFAT long name"),
    };
    if long_length != LONG_FILE_CONTENT.len() || &long_contents[..long_length] != LONG_FILE_CONTENT
    {
        fail_storage_self_test(b"VFAT long-name file read-back did not match");
    }
    serial_write(b"SHINU_VFS_LFN_READ_OK\r\n");

    let mut saw_long_file = false;
    if vfs::list_directory(b"/", |entry| {
        if entry.name == "Long file name with spaces.txt" && !entry.is_directory() {
            saw_long_file = true;
        }
    })
    .is_err()
        || !saw_long_file
    {
        fail_storage_self_test(b"directory listing did not expose a VFAT long filename");
    }
    serial_write(b"SHINU_VFS_LFN_LIST_OK\r\n");
    drop(long_file);
    drop(reopened_long_file);

    const SECOND_LONG_FILE_PATH: &[u8] = b"/Long file name other.txt";
    serial_write(b"SHINU_VFS_LFN_ALIAS_CREATE_BEGIN\r\n");
    let mut second_long_file = match vfs::create(SECOND_LONG_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a second colliding long-name alias"),
    };
    serial_write(b"SHINU_VFS_LFN_ALIAS_CREATE_OK\r\n");
    const SECOND_LONG_CONTENT: &[u8] = b"Alias collision test.";
    if vfs::write(&mut second_long_file, SECOND_LONG_CONTENT).ok()
        != Some(SECOND_LONG_CONTENT.len())
    {
        fail_storage_self_test(b"could not write a second colliding long-name alias");
    }
    serial_write(b"SHINU_VFS_LFN_ALIAS_WRITE_OK\r\n");
    if vfs::open(b"/LONGFI~1.TXT").is_err() || vfs::open(b"/LONGFI~2.TXT").is_err() {
        fail_storage_self_test(b"VFAT short-name alias collision handling failed");
    }
    serial_write(b"SHINU_VFS_LFN_ALIAS_LOOKUP_OK\r\n");

    let mut saw_second_long_file = false;
    if vfs::list_directory(b"/", |entry| {
        if entry.name == "Long file name other.txt" && entry.short_name == *b"LONGFI~2TXT" {
            saw_second_long_file = true;
        }
    })
    .is_err()
        || !saw_second_long_file
    {
        fail_storage_self_test(b"directory listing lost the generated VFAT short-name alias");
    }
    serial_write(b"SHINU_VFS_LFN_ALIAS_LIST_OK\r\n");
    drop(second_long_file);

    const CROSS_CLUSTER_FILE_PATH: &[u8] = b"/Cross boundary long filename fixture.txt";
    const CROSS_CLUSTER_CONTENT: &[u8] = b"LFN directory-cluster boundary read-back.";
    serial_write(b"SHINU_VFS_LFN_CROSS_CREATE_BEGIN\r\n");
    let mut cross_cluster_file = match vfs::create(CROSS_CLUSTER_FILE_PATH) {
        Ok(file) => file,
        Err(_) => {
            fail_storage_self_test(b"could not create an LFN sequence across directory clusters")
        }
    };
    serial_write(b"SHINU_VFS_LFN_CROSS_CREATE_OK\r\n");
    if vfs::write(&mut cross_cluster_file, CROSS_CLUSTER_CONTENT).ok()
        != Some(CROSS_CLUSTER_CONTENT.len())
    {
        fail_storage_self_test(b"could not write an LFN sequence across directory clusters");
    }
    serial_write(b"SHINU_VFS_LFN_CROSS_WRITE_OK\r\n");
    let mut reopened_cross_cluster_file = match vfs::open(CROSS_CLUSTER_FILE_PATH) {
        Ok(file) => file,
        Err(_) => {
            fail_storage_self_test(b"could not reopen an LFN sequence across directory clusters")
        }
    };
    serial_write(b"SHINU_VFS_LFN_CROSS_OPEN_OK\r\n");
    let mut cross_cluster_contents = [0u8; 64];
    let cross_cluster_length = match vfs::read(
        &mut reopened_cross_cluster_file,
        &mut cross_cluster_contents,
    ) {
        Ok(length) => length,
        Err(_) => {
            fail_storage_self_test(b"could not read an LFN sequence across directory clusters")
        }
    };
    if cross_cluster_length != CROSS_CLUSTER_CONTENT.len()
        || &cross_cluster_contents[..cross_cluster_length] != CROSS_CLUSTER_CONTENT
    {
        fail_storage_self_test(b"LFN directory-cluster boundary read-back did not match");
    }
    serial_write(b"SHINU_VFS_LFN_CROSS_READ_OK\r\n");
    let mut saw_cross_cluster_file = false;
    if vfs::list_directory(b"/", |entry| {
        if entry.name == "Cross boundary long filename fixture.txt" {
            saw_cross_cluster_file = true;
        }
    })
    .is_err()
        || !saw_cross_cluster_file
    {
        fail_storage_self_test(b"directory listing lost an LFN sequence across directory clusters");
    }
    serial_write(b"SHINU_VFS_LFN_CROSS_LIST_OK\r\n");
    drop(cross_cluster_file);
    drop(reopened_cross_cluster_file);

    const RENAMED_CROSS_CLUSTER_PATH: &[u8] = b"/Renamed boundary fixture long filename.txt";
    if vfs::rename(CROSS_CLUSTER_FILE_PATH, RENAMED_CROSS_CLUSTER_PATH).is_err()
        || vfs::open(CROSS_CLUSTER_FILE_PATH).is_ok()
    {
        fail_storage_self_test(b"could not rename an LFN sequence across directory clusters");
    }
    serial_write(b"SHINU_VFS_LFN_CROSS_RENAME_OK\r\n");
    let mut renamed_cross_file = match vfs::open(RENAMED_CROSS_CLUSTER_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not reopen a renamed cross-cluster LFN file"),
    };
    let mut renamed_cross_contents = [0u8; 64];
    let renamed_cross_length = match vfs::read(&mut renamed_cross_file, &mut renamed_cross_contents)
    {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read a renamed cross-cluster LFN file"),
    };
    if renamed_cross_length != CROSS_CLUSTER_CONTENT.len()
        || &renamed_cross_contents[..renamed_cross_length] != CROSS_CLUSTER_CONTENT
    {
        fail_storage_self_test(b"renaming a cross-cluster LFN changed file contents");
    }
    drop(renamed_cross_file);
    serial_write(b"SHINU_VFS_LFN_CROSS_RENAME_READ_OK\r\n");

    const LONG_DIRECTORY_PATH: &[u8] = b"/Long Directory Example";
    if vfs::create_directory(LONG_DIRECTORY_PATH).is_err() {
        fail_storage_self_test(b"could not create a directory with a VFAT long name");
    }
    serial_write(b"SHINU_VFS_UNICODE_DIRECTORY_OK\r\n");

    const UNICODE_FILE_PATH: &[u8] = "/Long Directory Example/Пример документа.txt".as_bytes();
    const UNICODE_FILE_CONTENT: &[u8] = b"Unicode VFAT filename.";
    serial_write(b"SHINU_VFS_UNICODE_CREATE_BEGIN\r\n");
    let mut unicode_file = match vfs::create(UNICODE_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a Unicode VFAT filename"),
    };
    serial_write(b"SHINU_VFS_UNICODE_CREATE_OK\r\n");
    if vfs::write(&mut unicode_file, UNICODE_FILE_CONTENT).ok() != Some(UNICODE_FILE_CONTENT.len())
    {
        fail_storage_self_test(b"could not write a Unicode VFAT filename");
    }
    serial_write(b"SHINU_VFS_UNICODE_WRITE_OK\r\n");

    let mut reopened_unicode_file = match vfs::open(UNICODE_FILE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not reopen a Unicode VFAT filename"),
    };
    serial_write(b"SHINU_VFS_UNICODE_OPEN_OK\r\n");
    let mut unicode_contents = [0u8; 64];
    let unicode_length = match vfs::read(&mut reopened_unicode_file, &mut unicode_contents) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read a Unicode VFAT filename"),
    };
    if unicode_length != UNICODE_FILE_CONTENT.len()
        || &unicode_contents[..unicode_length] != UNICODE_FILE_CONTENT
    {
        fail_storage_self_test(b"Unicode VFAT filename read-back did not match");
    }
    serial_write(b"SHINU_VFS_UNICODE_READ_OK\r\n");

    let mut saw_unicode_file = false;
    if vfs::list_directory(LONG_DIRECTORY_PATH, |entry| {
        if entry.name == "Пример документа.txt" && !entry.is_directory() {
            saw_unicode_file = true;
        }
    })
    .is_err()
        || !saw_unicode_file
    {
        fail_storage_self_test(b"directory listing did not expose a Unicode VFAT filename");
    }
    serial_write(b"SHINU_VFS_UNICODE_LIST_OK\r\n");
    drop(unicode_file);
    drop(reopened_unicode_file);

    if vfs::remove_file(UNICODE_FILE_PATH).is_err()
        || vfs::remove_directory(LONG_DIRECTORY_PATH).is_err()
        || vfs::remove_file(RENAMED_CROSS_CLUSTER_PATH).is_err()
        || vfs::remove_file(SECOND_LONG_FILE_PATH).is_err()
        || vfs::remove_file(LONG_FILE_PATH).is_err()
    {
        fail_storage_self_test(b"could not delete VFAT long-name entries");
    }
    serial_write(b"SHINU_VFS_UNICODE_DELETE_OK\r\n");
    if vfs::open(LONG_FILE_PATH).is_ok() {
        fail_storage_self_test(b"VFAT long-name lookup found a deleted file");
    }
    serial_write(b"SHINU_VFS_LFN_STAGE_OK\r\n");

    const RENAME_SOURCE_PATH: &[u8] = b"/Rename source name.txt";
    const RENAME_DESTINATION_PATH: &[u8] = b"/Renamed long document.txt";
    const RENAME_CONFLICT_PATH: &[u8] = b"/Existing destination.txt";
    const RENAME_CONTENT: &[u8] = b"Rename preserves the FAT32 file contents.";

    let mut rename_source = match vfs::create(RENAME_SOURCE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a file-rename test source"),
    };
    if vfs::write(&mut rename_source, RENAME_CONTENT).ok() != Some(RENAME_CONTENT.len()) {
        fail_storage_self_test(b"could not write the file-rename test source");
    }
    if !matches!(
        vfs::rename(RENAME_SOURCE_PATH, RENAME_DESTINATION_PATH),
        Err(crate::vfs::VfsError::Busy)
    ) {
        fail_storage_self_test(b"VFS allowed renaming a file with an open handle");
    }
    drop(rename_source);

    let rename_conflict = match vfs::create(RENAME_CONFLICT_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create the rename-conflict file"),
    };
    drop(rename_conflict);
    if !matches!(
        vfs::rename(RENAME_SOURCE_PATH, RENAME_CONFLICT_PATH),
        Err(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::AlreadyExists
        ))
    ) {
        fail_storage_self_test(b"VFS allowed renaming over an existing entry");
    }

    if vfs::rename(RENAME_SOURCE_PATH, RENAME_DESTINATION_PATH).is_err()
        || vfs::open(RENAME_SOURCE_PATH).is_ok()
    {
        fail_storage_self_test(b"could not rename a regular file to a VFAT long name");
    }
    let mut renamed_file = match vfs::open(RENAME_DESTINATION_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open a file by its new VFAT long name"),
    };
    let mut renamed_contents = [0u8; 64];
    let renamed_length = match vfs::read(&mut renamed_file, &mut renamed_contents) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read a renamed VFAT long-name file"),
    };
    if renamed_length != RENAME_CONTENT.len()
        || &renamed_contents[..renamed_length] != RENAME_CONTENT
    {
        fail_storage_self_test(b"renaming a file changed its data or size");
    }
    drop(renamed_file);

    if vfs::rename(RENAME_DESTINATION_PATH, b"/RENAMED.TXT").is_err() {
        fail_storage_self_test(b"could not rename a VFAT long name to an 8.3 short name");
    }
    let mut renamed_short_file = match vfs::open(b"/RENAMED.TXT") {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open the renamed 8.3 short-name file"),
    };
    let mut renamed_short_contents = [0u8; 64];
    let renamed_short_length = match vfs::read(&mut renamed_short_file, &mut renamed_short_contents)
    {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read the renamed 8.3 short-name file"),
    };
    if renamed_short_length != RENAME_CONTENT.len()
        || &renamed_short_contents[..renamed_short_length] != RENAME_CONTENT
    {
        fail_storage_self_test(b"renaming to an 8.3 name changed file contents");
    }
    drop(renamed_short_file);
    if vfs::remove_file(b"/RENAMED.TXT").is_err() || vfs::remove_file(RENAME_CONFLICT_PATH).is_err()
    {
        fail_storage_self_test(b"could not remove the file-rename test entries");
    }
    serial_write(b"SHINU_VFS_RENAME_STAGE_OK\r\n");

    serial_write(b"SHINU_VFS_ALIAS_STAGE_BEGIN\r\n");
    const ALIAS_LFN_PATH: &[u8] = b"/collis~1.txt";
    const ALIAS_RENAME_SOURCE: &[u8] = b"/Rename alias candidate source.txt";
    const ALIAS_RENAME_TARGET: &[u8] = b"/Collision second file.txt";

    // This valid fixture represents a long name whose COLLIS~1 alias became
    // free after an earlier file was deleted; its existing alias is COLLIS~2.
    let alias_lfn = match vfs::open(ALIAS_LFN_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open the short-alias versus LFN fixture"),
    };
    drop(alias_lfn);

    let alias_rename_source = match vfs::create(ALIAS_RENAME_SOURCE) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create the alias-rename source file"),
    };
    drop(alias_rename_source);
    if vfs::rename(ALIAS_RENAME_SOURCE, ALIAS_RENAME_TARGET).is_err() {
        fail_storage_self_test(b"rename did not avoid a short-name alias matching an existing LFN");
    }

    let mut saw_alias_safe_rename = false;
    if vfs::list_directory(b"/", |entry| {
        if entry.name == "Collision second file.txt" && entry.short_name == *b"COLLIS~3TXT" {
            saw_alias_safe_rename = true;
        }
    })
    .is_err()
        || !saw_alias_safe_rename
    {
        fail_storage_self_test(
            b"rename generated a short alias colliding with an existing long name",
        );
    }
    if vfs::remove_file(ALIAS_LFN_PATH).is_err() || vfs::remove_file(ALIAS_RENAME_TARGET).is_err() {
        fail_storage_self_test(b"could not remove the short-alias collision fixtures");
    }

    serial_write(b"SHINU_VFS_DIRECTORY_STAGE_BEGIN\r\n");
    const RENAME_DIRECTORY_SOURCE: &[u8] = b"/Rename source folder";
    const RENAME_DIRECTORY_DESTINATION: &[u8] = b"/Renamed folder with long name";
    const RENAME_CHILD_SOURCE: &[u8] = b"/Rename source folder/Inside file.txt";
    const RENAME_CHILD_DESTINATION: &[u8] = b"/Renamed folder with long name/Inside file.txt";
    const RENAME_CHILD_CONTENT: &[u8] = b"Open child handles survive a parent directory rename.";

    if vfs::create_directory(RENAME_DIRECTORY_SOURCE).is_err() {
        fail_storage_self_test(b"could not create a directory-rename test source");
    }
    let mut rename_child = match vfs::create(RENAME_CHILD_SOURCE) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create a child in the directory-rename test"),
    };
    if vfs::write(&mut rename_child, RENAME_CHILD_CONTENT).ok() != Some(RENAME_CHILD_CONTENT.len())
    {
        fail_storage_self_test(b"could not write the directory-rename test child");
    }
    drop(rename_child);

    let mut open_rename_child = match vfs::open(RENAME_CHILD_SOURCE) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open a child before renaming its directory"),
    };
    if vfs::rename(RENAME_DIRECTORY_SOURCE, RENAME_DIRECTORY_DESTINATION).is_err()
        || vfs::open(RENAME_CHILD_SOURCE).is_ok()
    {
        fail_storage_self_test(b"could not rename a directory containing an open file");
    }
    let mut open_child_contents = [0u8; 64];
    let open_child_length = match vfs::read(&mut open_rename_child, &mut open_child_contents) {
        Ok(length) => length,
        Err(_) => {
            fail_storage_self_test(b"open child handle stopped working after directory rename")
        }
    };
    if open_child_length != RENAME_CHILD_CONTENT.len()
        || &open_child_contents[..open_child_length] != RENAME_CHILD_CONTENT
    {
        fail_storage_self_test(
            b"directory rename changed data accessed through an open child handle",
        );
    }
    drop(open_rename_child);

    let renamed_child = match vfs::open(RENAME_CHILD_DESTINATION) {
        Ok(file) => file,
        Err(_) => {
            fail_storage_self_test(b"could not open a child through the renamed directory path")
        }
    };
    drop(renamed_child);
    serial_write(b"SHINU_VFS_CROSS_MOVE_STAGE_BEGIN\r\n");
    const RENAME_OTHER_PARENT: &[u8] = b"/Rename other parent";
    const MOVED_DIRECTORY_PATH: &[u8] = b"/Rename other parent/Renamed folder";
    const MOVED_CHILD_PATH: &[u8] = b"/Rename other parent/Renamed folder/Inside file.txt";
    const NESTED_DIRECTORY_PATH: &[u8] = b"/Rename other parent/Renamed folder/Nested";
    if vfs::create_directory(RENAME_OTHER_PARENT).is_err() {
        fail_storage_self_test(
            b"could not create the second parent for a cross-directory move test",
        );
    }

    // Existing child handles point into the moved directory's unchanged data
    // clusters and must remain usable after the parent directory is moved.
    let mut open_before_move = match vfs::open(RENAME_CHILD_DESTINATION) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not reopen a child before moving its directory"),
    };
    if vfs::rename(RENAME_DIRECTORY_DESTINATION, MOVED_DIRECTORY_PATH).is_err()
        || vfs::open(RENAME_DIRECTORY_DESTINATION).is_ok()
        || vfs::open(MOVED_CHILD_PATH).is_err()
    {
        fail_storage_self_test(b"could not move a directory between parent directories");
    }
    let mut moved_child_contents = [0u8; 64];
    let moved_child_length = match vfs::read(&mut open_before_move, &mut moved_child_contents) {
        Ok(length) => length,
        Err(_) => {
            fail_storage_self_test(b"an open child handle stopped working after a directory move")
        }
    };
    if moved_child_length != RENAME_CHILD_CONTENT.len()
        || &moved_child_contents[..moved_child_length] != RENAME_CHILD_CONTENT
    {
        fail_storage_self_test(
            b"moving a directory changed data accessed through an open child handle",
        );
    }
    drop(open_before_move);
    let moved_child = match vfs::open(MOVED_CHILD_PATH) {
        Ok(file) => file,
        Err(_) => {
            fail_storage_self_test(b"could not open a child through the moved directory path")
        }
    };
    drop(moved_child);

    // Creating a nested directory and trying to move its ancestor into it
    // proves that ".." was updated and that ancestry checks prevent cycles.
    if vfs::create_directory(NESTED_DIRECTORY_PATH).is_err() {
        fail_storage_self_test(b"could not create the nested directory for the move-cycle test");
    }
    if !matches!(
        vfs::rename(
            RENAME_OTHER_PARENT,
            b"/Rename other parent/Renamed folder/Nested/Parent"
        ),
        Err(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::InvalidPath
        ))
    ) {
        fail_storage_self_test(
            b"directory move did not reject a destination inside its own subtree",
        );
    }
    if vfs::open(MOVED_CHILD_PATH).is_err() {
        fail_storage_self_test(b"cycle rejection changed the existing moved directory");
    }

    // Move a populated file to a different directory and verify both its new
    // long name and contents without copying the underlying cluster chain.
    const MOVE_FILE_SOURCE: &[u8] = b"/Rename other parent/Move source.txt";
    const MOVE_FILE_DESTINATION: &[u8] =
        b"/Rename other parent/Renamed folder/Moved file with long name.txt";
    const MOVE_FILE_CONTENT: &[u8] =
        b"Cross-directory FAT32 file move preserves the cluster chain.";
    let mut move_file = match vfs::create(MOVE_FILE_SOURCE) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create the cross-directory file-move source"),
    };
    if vfs::write(&mut move_file, MOVE_FILE_CONTENT).ok() != Some(MOVE_FILE_CONTENT.len()) {
        fail_storage_self_test(b"could not write the cross-directory file-move source");
    }
    drop(move_file);
    if vfs::rename(MOVE_FILE_SOURCE, MOVE_FILE_DESTINATION).is_err()
        || vfs::open(MOVE_FILE_SOURCE).is_ok()
    {
        fail_storage_self_test(b"could not move a file between parent directories");
    }
    let mut moved_file = match vfs::open(MOVE_FILE_DESTINATION) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open a file by its moved VFAT long name"),
    };
    let mut moved_file_contents = [0u8; 96];
    let moved_file_length = match vfs::read(&mut moved_file, &mut moved_file_contents) {
        Ok(length) => length,
        Err(_) => fail_storage_self_test(b"could not read the moved cross-directory file"),
    };
    if moved_file_length != MOVE_FILE_CONTENT.len()
        || &moved_file_contents[..moved_file_length] != MOVE_FILE_CONTENT
    {
        fail_storage_self_test(b"cross-directory file move changed file contents");
    }
    drop(moved_file);

    if vfs::remove_file(MOVE_FILE_DESTINATION).is_err()
        || vfs::remove_file(MOVED_CHILD_PATH).is_err()
        || vfs::remove_directory(NESTED_DIRECTORY_PATH).is_err()
        || vfs::remove_directory(MOVED_DIRECTORY_PATH).is_err()
        || vfs::remove_directory(RENAME_OTHER_PARENT).is_err()
    {
        fail_storage_self_test(b"could not remove the cross-directory move test entries");
    }
    serial_write(b"SHINU_VFS_FAT32_CROSS_DIRECTORY_MOVE_OK\r\n");

    serial_write(b"SHINU_VFS_COPY_STAGE_BEGIN\r\n");
    const COPY_SOURCE_PATH: &[u8] = b"/Copy source long document.bin";
    const COPY_DESTINATION_PATH: &[u8] = b"/Copied long document.bin";
    const COPY_EXISTING_PATH: &[u8] = b"/Existing copy target.bin";
    const COPY_EMPTY_SOURCE_PATH: &[u8] = b"/Empty copy source.bin";
    const COPY_EMPTY_DESTINATION_PATH: &[u8] = b"/Empty copy destination.bin";
    const COPY_CONTENT: [u8; 1300] = [b'C'; 1300];

    serial_write(b"SHINU_VFS_COPY_SOURCE_CREATE_BEGIN\r\n");
    let mut copy_source = match vfs::create(COPY_SOURCE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create the file-copy source"),
    };
    serial_write(b"SHINU_VFS_COPY_SOURCE_CREATE_OK\r\n");
    serial_write(b"SHINU_VFS_COPY_SOURCE_WRITE_BEGIN\r\n");
    if vfs::write(&mut copy_source, &COPY_CONTENT).ok() != Some(COPY_CONTENT.len()) {
        fail_storage_self_test(b"could not write the file-copy source");
    }
    serial_write(b"SHINU_VFS_COPY_SOURCE_WRITE_OK\r\n");
    drop(copy_source);

    let mut existing_copy_target = match vfs::create(COPY_EXISTING_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create the existing copy destination"),
    };
    if vfs::write(&mut existing_copy_target, b"preserve").ok() != Some(8) {
        fail_storage_self_test(b"could not write the existing copy destination");
    }
    drop(existing_copy_target);

    if !matches!(
        vfs::copy(COPY_SOURCE_PATH, COPY_EXISTING_PATH),
        Err(crate::vfs::VfsError::Fat32(
            crate::fat32::Fat32Error::AlreadyExists
        ))
    ) {
        fail_storage_self_test(b"file copy overwrote an existing destination");
    }

    if vfs::copy(COPY_SOURCE_PATH, COPY_DESTINATION_PATH).ok() != Some(COPY_CONTENT.len() as u64) {
        fail_storage_self_test(b"could not copy a multi-cluster file to a long destination name");
    }

    let mut copied_file = match vfs::open(COPY_DESTINATION_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open the copied file by its long name"),
    };
    if copied_file.size() != COPY_CONTENT.len() as u64 {
        fail_storage_self_test(b"copied file size did not match the source");
    }
    let mut copied_contents = [0u8; 1300];
    let mut copied_total = 0usize;
    while copied_total < copied_contents.len() {
        let bytes_read = match vfs::read(&mut copied_file, &mut copied_contents[copied_total..]) {
            Ok(length) => length,
            Err(_) => fail_storage_self_test(b"could not read back the copied file"),
        };
        if bytes_read == 0 {
            fail_storage_self_test(b"copied file ended before its expected size");
        }
        copied_total += bytes_read;
    }
    if copied_contents != COPY_CONTENT {
        fail_storage_self_test(b"copied file data did not match the source");
    }
    drop(copied_file);

    let mut preserved_target = match vfs::open(COPY_EXISTING_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not reopen the existing copy destination"),
    };
    let mut preserved_contents = [0u8; 8];
    if vfs::read(&mut preserved_target, &mut preserved_contents).ok() != Some(8)
        || &preserved_contents != b"preserve"
    {
        fail_storage_self_test(b"failed copy modified an existing destination");
    }
    drop(preserved_target);

    let empty_source = match vfs::create(COPY_EMPTY_SOURCE_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not create the empty copy source"),
    };
    drop(empty_source);
    if vfs::copy(COPY_EMPTY_SOURCE_PATH, COPY_EMPTY_DESTINATION_PATH).ok() != Some(0) {
        fail_storage_self_test(b"could not copy an empty file");
    }
    let empty_copy = match vfs::open(COPY_EMPTY_DESTINATION_PATH) {
        Ok(file) => file,
        Err(_) => fail_storage_self_test(b"could not open the copied empty file"),
    };
    if empty_copy.size() != 0 {
        fail_storage_self_test(b"empty-file copy unexpectedly created data");
    }
    drop(empty_copy);

    if vfs::remove_file(COPY_DESTINATION_PATH).is_err()
        || vfs::remove_file(COPY_EXISTING_PATH).is_err()
        || vfs::remove_file(COPY_SOURCE_PATH).is_err()
        || vfs::remove_file(COPY_EMPTY_DESTINATION_PATH).is_err()
        || vfs::remove_file(COPY_EMPTY_SOURCE_PATH).is_err()
    {
        fail_storage_self_test(b"could not remove the file-copy test entries");
    }

    serial_write(b"FAT32 VFS read/write, nested directory, deletion, rename, copy, and VFAT long names verified\r\n");
    serial_write(b"SHINU_VFS_FAT32_READ_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_WRITE_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_DIRS_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_LS_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_APPEND_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_LFN_OK\r\n");
    serial_write(b"SHINU_VFS_OPEN_FILES_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_TRUNCATE_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_RENAME_OK\r\n");
    serial_write(b"SHINU_VFS_FAT32_COPY_OK\r\n");
}

fn take_path_argument(input: &[u8]) -> Option<(&[u8], &[u8])> {
    let input = input
        .iter()
        .position(|byte| *byte != b' ' && *byte != b'\t')
        .map(|start| &input[start..])?;

    if input.first() == Some(&b'"') {
        let closing_quote = input[1..].iter().position(|byte| *byte == b'"')? + 1;
        let path = &input[1..closing_quote];
        if path.is_empty() || path.contains(&b'"') {
            return None;
        }
        Some((path, &input[closing_quote + 1..]))
    } else {
        if input.contains(&b'"') {
            return None;
        }
        let end = input
            .iter()
            .position(|byte| *byte == b' ' || *byte == b'\t')
            .unwrap_or(input.len());
        (end > 0).then_some((&input[..end], &input[end..]))
    }
}

fn split_two_paths(argument: &[u8]) -> Option<(&[u8], &[u8])> {
    let (source, remaining) = take_path_argument(argument)?;
    let (destination, trailing) = take_path_argument(remaining)?;
    if trailing.iter().all(|byte| *byte == b' ' || *byte == b'\t') {
        Some((source, destination))
    } else {
        None
    }
}

fn parse_path_argument(argument: &[u8]) -> Option<&[u8]> {
    if argument.first() == Some(&b'"') {
        if argument.len() < 2 || argument.last() != Some(&b'"') {
            return None;
        }
        let path = &argument[1..argument.len() - 1];
        if path.contains(&b'"') {
            return None;
        }
        Some(path)
    } else if argument.contains(&b'"') {
        None
    } else {
        Some(argument)
    }
}

fn execute_ls(argument: &[u8]) {
    let Some(path) = parse_path_argument(argument) else {
        serial_write(b"Usage: ls <path> (quote paths containing spaces)\r\n");
        return;
    };
    let path = if path.is_empty() { &b"/"[..] } else { path };
    let mut count = 0usize;

    match vfs::list_directory(path, |entry| {
        serial_write(b"  ");
        serial_write(entry.name.as_bytes());
        if entry.is_directory() {
            serial_write(b"/");
        } else {
            serial_write(b"  ");
            serial_write_u64(u64::from(entry.size));
            serial_write(b" bytes");
        }
        serial_write(b"\r\n");
        count = count.saturating_add(1);
    }) {
        Ok(()) => {
            serial_write(b"");
            serial_write(b"SHINU_SHELL_LS_OK entries=");
            serial_write_u64(count as u64);
            serial_write(b"\r\n");
        }
        Err(_) => serial_write(b"Unable to list directory. Check the path and mounted volume.\r\n"),
    }
}

fn execute_cat(argument: &[u8]) {
    let Some(path) = parse_path_argument(argument) else {
        serial_write(b"Usage: cat <path> (quote paths containing spaces)\r\n");
        return;
    };
    if path.is_empty() {
        serial_write(b"Usage: cat <path>\r\n");
        return;
    }

    let mut file = match vfs::open(path) {
        Ok(file) => file,
        Err(_) => {
            serial_write(b"Unable to open file on the mounted root volume\r\n");
            return;
        }
    };

    let mut buffer = [0u8; 128];
    loop {
        match vfs::read(&mut file, &mut buffer) {
            Ok(0) => break,
            Ok(bytes_read) => serial_write(&buffer[..bytes_read]),
            Err(_) => {
                serial_write(b"\r\nError while reading file\r\n");
                return;
            }
        }
    }

    serial_write(b"\r\nSHINU_SHELL_CAT_OK\r\n");
}

fn execute_exec(argument: &[u8]) {
    let Some(path) = parse_path_argument(argument) else {
        serial_write(b"Usage: exec <path> (quote paths containing spaces)\r\n");
        return;
    };
    if path.is_empty() {
        serial_write(b"Usage: exec <path>\r\n");
        return;
    }

    let mut file = match vfs::open(path) {
        Ok(file) => file,
        Err(_) => {
            serial_write(b"Unable to open executable from the mounted root volume.\r\n");
            return;
        }
    };

    let file_size = file.size();
    let Ok(file_size) = usize::try_from(file_size) else {
        serial_write(b"Executable is too large to load.\r\n");
        return;
    };
    if !(64..=MAX_EXECUTABLE_FILE_SIZE).contains(&file_size) {
        serial_write(b"Executable size is outside the supported range.\r\n");
        return;
    }

    let mut image = Vec::new();
    if image.try_reserve_exact(file_size).is_err() {
        serial_write(b"Not enough kernel heap memory to read the executable.\r\n");
        return;
    }
    image.resize(file_size, 0);

    let mut offset = 0usize;
    while offset < image.len() {
        let remaining = &mut image[offset..];
        match vfs::read(&mut file, remaining) {
            Ok(0) => {
                serial_write(b"Executable ended before its recorded file size.\r\n");
                return;
            }
            Ok(read) if read <= remaining.len() => offset += read,
            Ok(_) | Err(_) => {
                serial_write(b"Could not read the complete executable.\r\n");
                return;
            }
        }
    }
    drop(file);

    scheduler::reset_input_wait_verification();
    let arguments = [path];
    let task = match scheduler::spawn_elf(&image, &arguments) {
        Ok(task) => task,
        Err(scheduler::SchedulerError::Elf(_)) => {
            serial_write(b"File is not a supported static ELF64 executable.\r\n");
            serial_write(b"SHINU_SHELL_EXEC_INVALID\r\n");
            return;
        }
        Err(_) => {
            serial_write(b"Could not create the ELF64 process (memory or task capacity).\r\n");
            return;
        }
    };

    serial_write(b"ELF64 process started.\r\n");
    let wait_result = scheduler::wait_for(task);
    match wait_result {
        Ok(0) => {
            serial_write(b"ELF64 process exited successfully.\r\n");
            serial_write(b"SHINU_SHELL_EXEC_OK\r\n");
        }
        Ok(status) => {
            serial_write(b"ELF64 process exited with status ");
            if status < 0 {
                serial_write(b"-");
                serial_write_u64(status.unsigned_abs());
            } else {
                serial_write_u64(status as u64);
            }
            serial_write(b".\r\nSHINU_SHELL_EXEC_NONZERO\r\n");
        }
        Err(_) => serial_write(b"Unable to wait for the ELF64 process to exit.\r\n"),
    }

    match scheduler::input_wait_verification() {
        Some(true) => serial_write(b"SHINU_TTY_SCHEDULER_WAIT_OK\r\n"),
        Some(false) => serial_write(b"SHINU_TTY_SCHEDULER_WAIT_FAILED\r\n"),
        None => {}
    }
}

fn execute_touch(argument: &[u8]) {
    let Some(path) = parse_path_argument(argument) else {
        serial_write(b"Usage: touch <path> (quote paths containing spaces)\r\n");
        return;
    };
    if path.is_empty() {
        serial_write(b"Usage: touch <path>\r\n");
        return;
    }

    match vfs::create(path) {
        Ok(_) => serial_write(b"File created.\r\nSHINU_SHELL_TOUCH_OK\r\n"),
        Err(_) => {
            serial_write(b"Unable to create file. Check the path, name, and mounted volume.\r\n")
        }
    }
}

fn split_path_and_text(argument: &[u8]) -> Option<(&[u8], &[u8])> {
    if argument.first() == Some(&b'"') {
        let closing_quote = argument[1..].iter().position(|byte| *byte == b'"')? + 1;
        let path = &argument[1..closing_quote];
        let mut content = &argument[closing_quote + 1..];
        while content
            .first()
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            content = &content[1..];
        }
        (!path.is_empty() && !content.is_empty()).then_some((path, content))
    } else {
        let separator = argument
            .iter()
            .position(|byte| *byte == b' ' || *byte == b'\t')?;
        let path = &argument[..separator];
        let mut content = &argument[separator + 1..];
        while content
            .first()
            .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
        {
            content = &content[1..];
        }
        (!path.is_empty() && !content.is_empty()).then_some((path, content))
    }
}

fn execute_write(argument: &[u8]) {
    let Some((path, content)) = split_path_and_text(argument) else {
        serial_write(b"Usage: write <path> <text> (quote paths containing spaces)\r\n");
        return;
    };

    let mut file = match vfs::create(path) {
        Ok(file) => file,
        Err(_) => {
            serial_write(
                b"Unable to create file; it may already exist or the path is invalid.\r\n",
            );
            return;
        }
    };
    match vfs::write(&mut file, content) {
        Ok(written) if written == content.len() => {
            serial_write(b"File written.\r\nSHINU_SHELL_WRITE_OK\r\n");
        }
        _ => serial_write(b"File write failed.\r\n"),
    }
}

fn execute_append(argument: &[u8]) {
    let Some((path, content)) = split_path_and_text(argument) else {
        serial_write(b"Usage: append <path> <text> (quote paths containing spaces)\r\n");
        return;
    };

    let mut file = match vfs::open(path) {
        Ok(file) => file,
        Err(_) => {
            serial_write(b"Unable to open file for appending.\r\n");
            return;
        }
    };
    match vfs::append(&mut file, content) {
        Ok(written) if written == content.len() => {
            serial_write(b"File appended.\r\nSHINU_SHELL_APPEND_OK\r\n");
        }
        _ => serial_write(b"File append failed.\r\n"),
    }
}

fn execute_truncate(argument: &[u8]) {
    let Some((path, length)) = split_path_and_text(argument) else {
        serial_write(b"Usage: truncate <path> <size>\r\n");
        return;
    };
    let Some(new_size) = parse_decimal_u64(length) else {
        serial_write(b"Usage: truncate <path> <size> (size must be decimal)\r\n");
        return;
    };

    let mut file = match vfs::open(path) {
        Ok(file) => file,
        Err(_) => {
            serial_write(b"Unable to open file for truncation.\r\n");
            return;
        }
    };
    match file.set_len(new_size) {
        Ok(()) => serial_write(b"File length updated.\r\nSHINU_SHELL_TRUNCATE_OK\r\n"),
        Err(crate::vfs::VfsError::Fat32(crate::fat32::Fat32Error::FileTooLarge))
        | Err(crate::vfs::VfsError::Jfs(crate::jfs::Error::FileTooLarge)) => {
            serial_write(b"Requested file length exceeds the filesystem limit.\r\n");
        }
        Err(_) => serial_write(b"Unable to change file length.\r\n"),
    }
}

fn execute_cp(argument: &[u8]) {
    let Some((source, destination)) = split_two_paths(argument) else {
        serial_write(b"Usage: cp <source> <destination> (quote paths containing spaces)\r\n");
        return;
    };

    match vfs::copy(source, destination) {
        Ok(bytes) => {
            serial_write(b"File copied: ");
            serial_write_u64(bytes);
            serial_write(b" bytes.\r\nSHINU_SHELL_CP_OK\r\n");
        }
        Err(crate::vfs::VfsError::Fat32(crate::fat32::Fat32Error::AlreadyExists))
        | Err(crate::vfs::VfsError::Jfs(crate::jfs::Error::AlreadyExists)) => {
            serial_write(b"Copy destination already exists; it was not overwritten.\r\n");
        }
        Err(_) => serial_write(
            b"Unable to copy the file. Check the source, destination, and free space.\r\n",
        ),
    }
}

fn execute_mv(argument: &[u8]) {
    let Some((source, destination)) = split_two_paths(argument) else {
        serial_write(b"Usage: mv <source> <destination> (quote paths containing spaces)\r\n");
        return;
    };

    match vfs::rename(source, destination) {
        Ok(()) => serial_write(b"Entry renamed.\r\nSHINU_SHELL_MV_OK\r\n"),
        Err(crate::vfs::VfsError::Busy) => {
            serial_write(b"Close all open handles before renaming a file.\r\n");
        }
        Err(_) => {
            serial_write(b"Unable to rename the entry. Check the source and destination.\r\n")
        }
    }
}

fn execute_mkdir(argument: &[u8]) {
    let Some(path) = parse_path_argument(argument) else {
        serial_write(b"Usage: mkdir <path> (quote paths containing spaces)\r\n");
        return;
    };
    if path.is_empty() {
        serial_write(b"Usage: mkdir <path>\r\n");
        return;
    }

    match vfs::create_directory(path) {
        Ok(()) => serial_write(b"Directory created.\r\nSHINU_SHELL_MKDIR_OK\r\n"),
        Err(_) => serial_write(
            b"Unable to create directory. Check its path, name, and the mounted volume.\r\n",
        ),
    }
}

fn execute_rm(argument: &[u8]) {
    let Some(path) = parse_path_argument(argument) else {
        serial_write(b"Usage: rm <path> (quote paths containing spaces)\r\n");
        return;
    };
    if path.is_empty() {
        serial_write(b"Usage: rm <path>\r\n");
        return;
    }

    match vfs::remove_file(path) {
        Ok(()) => serial_write(b"File removed.\r\nSHINU_SHELL_RM_OK\r\n"),
        Err(crate::vfs::VfsError::Busy) => {
            serial_write(b"Close all open handles before removing the file.\r\n");
        }
        Err(_) => serial_write(b"Unable to remove file. Directories require rmdir.\r\n"),
    }
}

fn execute_rmdir(argument: &[u8]) {
    let Some(path) = parse_path_argument(argument) else {
        serial_write(b"Usage: rmdir <path> (quote paths containing spaces)\r\n");
        return;
    };
    if path.is_empty() {
        serial_write(b"Usage: rmdir <path>\r\n");
        return;
    }

    match vfs::remove_directory(path) {
        Ok(()) => serial_write(b"Directory removed.\r\nSHINU_SHELL_RMDIR_OK\r\n"),
        Err(_) => serial_write(b"Unable to remove directory. It must be empty.\r\n"),
    }
}

fn print_task_info() {
    let (active, terminated, capacity) = scheduler::task_counts();
    let (records, count) = scheduler::task_snapshot();

    serial_write(b"Kernel tasks: ");
    serial_write_u64(active as u64);
    serial_write(b" active, ");
    serial_write_u64(terminated as u64);
    serial_write(b" terminated, ");
    serial_write_u64(capacity as u64);
    serial_write(b" slots\r\n");
    serial_write(b"SHINU_SHELL_TASKS_BEGIN\r\n");

    for record in records.iter().take(count) {
        if record.user_mode {
            serial_write(b"  PID ");
            serial_write_u64(record.process_id);
        } else {
            serial_write(b"  KERNEL");
        }
        serial_write(b" CPU ");
        serial_write_u64(record.owner_cpu as u64);
        serial_write(b" ");
        let state: &[u8] = match record.state {
            scheduler::TaskSnapshotState::Ready => b"Ready",
            scheduler::TaskSnapshotState::Running => b"Running",
            scheduler::TaskSnapshotState::Sleeping => b"Sleeping",
            scheduler::TaskSnapshotState::Blocked => b"Blocked",
            scheduler::TaskSnapshotState::Terminating => b"Terminating",
            scheduler::TaskSnapshotState::Terminated => b"Terminated",
        };
        serial_write(state);
        serial_write(b"\r\n");
    }
    serial_write(b"SHINU_SHELL_TASKS_END\r\n");
    serial_write(b"SHINU_SHELL_TASKS_OK\r\n");
}

fn execute_kill(argument: &[u8]) {
    let Some(raw_pid) = parse_decimal_u64(argument) else {
        serial_write(b"Usage: kill <PID> (PID must be a positive decimal integer)\r\n");
        return;
    };
    let Some(process_id) = scheduler::ProcessId::from_raw(raw_pid) else {
        serial_write(b"Usage: kill <PID> (PID must be a positive decimal integer)\r\n");
        return;
    };

    match scheduler::request_process_termination(process_id) {
        Ok(()) => {
            serial_write(b"Termination requested for PID ");
            serial_write_u64(raw_pid);
            serial_write(b"\r\n");
            serial_write(b"SHINU_SHELL_KILL_OK\r\n");
        }
        Err(scheduler::WaitError::InvalidTaskId) => {
            serial_write(b"No such live user process.\r\n");
        }
        Err(_) => {
            serial_write(b"Unable to request process termination.\r\n");
        }
    }
}

fn parse_decimal_u64(value: &[u8]) -> Option<u64> {
    if value.is_empty() {
        return None;
    }

    let mut result = 0u64;
    for &byte in value {
        if !byte.is_ascii_digit() {
            return None;
        }
        result = result.checked_mul(10)?.checked_add((byte - b'0') as u64)?;
    }

    Some(result)
}

fn execute_sleep(argument: &[u8]) {
    let Some(milliseconds) = parse_decimal_u64(argument) else {
        serial_write(b"Usage: sleep <milliseconds>\r\n");
        serial_write(b"SHINU_SHELL_SLEEP_USAGE\r\n");
        return;
    };

    let start_tick = clock::ticks();
    if scheduler::sleep_millis(milliseconds).is_err() {
        serial_write(b"Unable to sleep: scheduler is not ready or interrupts are disabled.\r\n");
        return;
    }

    let elapsed_ticks = clock::ticks().saturating_sub(start_tick);
    serial_write(b"Slept for ");
    serial_write_u64(milliseconds);
    serial_write(b" ms; elapsed time: ");
    serial_write_u64(clock::ticks_to_millis(elapsed_ticks));
    serial_write(b" ms\r\n");
    serial_write(b"SHINU_SHELL_SLEEP_OK\r\n");
}

fn execute_command(command: &[u8]) {
    if command.is_empty() {
        return;
    }

    serial_write(b"SHINU_SHELL_COMMAND=");
    serial_write(command);
    serial_write(b"\r\n");

    let separator = command
        .iter()
        .position(|byte| *byte == b' ' || *byte == b'\t')
        .unwrap_or(command.len());
    let name = &command[..separator];
    let mut argument = &command[separator..];
    while argument
        .first()
        .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
    {
        argument = &argument[1..];
    }
    while argument
        .last()
        .is_some_and(|byte| *byte == b' ' || *byte == b'\t')
    {
        argument = &argument[..argument.len() - 1];
    }

    match name {
        b"help" => {
            print_help();
            serial_write(b"SHINU_SHELL_HELP_OK\r\n");
        }
        b"clear" => {
            let _ = terminal::clear();
            serial_write(b"Console cleared.\r\n");
        }
        b"info" => print_cpu_info(),
        b"memory" | b"mem" => print_memory_info(),
        b"pci" => print_pci_devices(),
        b"block" => print_block_info(),
        b"cat" => execute_cat(argument),
        b"exec" => execute_exec(argument),
        b"ls" | b"dir" => execute_ls(argument),
        b"touch" => execute_touch(argument),
        b"write" => execute_write(argument),
        b"append" => execute_append(argument),
        b"truncate" => execute_truncate(argument),
        b"mv" | b"rename" => execute_mv(argument),
        b"cp" => execute_cp(argument),
        b"mkdir" => execute_mkdir(argument),
        b"rm" => execute_rm(argument),
        b"rmdir" => execute_rmdir(argument),
        b"uptime" => print_uptime(),
        b"sleep" => execute_sleep(argument),
        b"tasks" | b"ps" => print_task_info(),
        b"kill" => execute_kill(argument),
        b"reboot" => {
            if argument.is_empty() {
                if let Err(error) = crate::power::request_kernel(true) {
                    serial_write(b"Power transition failed: ");
                    serial_write(error.message());
                    serial_write(b"\r\n");
                }
            } else {
                serial_write(b"Usage: reboot\r\n");
            }
        }
        b"poweroff" => {
            if argument.is_empty() {
                if let Err(error) = crate::power::request_kernel(false) {
                    serial_write(b"Power transition failed: ");
                    serial_write(error.message());
                    serial_write(b"\r\n");
                }
            } else {
                serial_write(b"Usage: poweroff\r\n");
            }
        }
        b"version" => serial_write(b"Shinu OS 0.1.0-dev (x86_64)\r\n"),
        _ => {
            serial_write(b"Unknown command: ");
            serial_write(command);
            serial_write(b"\r\nType 'help' for available commands.\r\n");
        }
    }
}

fn serial_write_i64(value: i64) {
    if value < 0 {
        serial_write(b"-");
        serial_write_u64(value.unsigned_abs());
    } else {
        serial_write_u64(value as u64);
    }
}

/// Attempts to run the installed ring-3 shell. Every failure returns to the
/// privileged kernel shell; no user executable is a boot requirement.
#[cfg(feature = "smp-test-hooks")]
fn report_scheduler_active(stage: &[u8]) {
    let (initialized, active, task_count, current_task, guards_intact) =
        scheduler::diagnostic_state_for_test();
    serial_write(b"SHINU_SCHEDULER_ACTIVE_");
    serial_write(stage);
    serial_write(b"=");
    serial_write(if active { b"1" } else { b"0" });
    serial_write(b"\r\nSHINU_SCHEDULER_INITIALIZED_");
    serial_write(stage);
    serial_write(b"=");
    serial_write(if initialized { b"1" } else { b"0" });
    serial_write(b"\r\nSHINU_SCHEDULER_TASK_COUNT_");
    serial_write(stage);
    serial_write(b"=");
    serial_write_u64(task_count as u64);
    serial_write(b"\r\nSHINU_SCHEDULER_CURRENT_TASK_");
    serial_write(stage);
    serial_write(b"=");
    serial_write_u64(current_task as u64);
    serial_write(b"\r\nSHINU_SCHEDULER_STACK_GUARDS_");
    serial_write(stage);
    serial_write(b"=");
    serial_write(if guards_intact { b"1" } else { b"0" });
    serial_write(b"\r\n");
}

fn run_user_shell_if_available() -> UserShellOutcome {
    let _kernel_lock = match crate::kernel_lock::acquire() {
        Ok(guard) => guard,
        Err(_) => crate::halt(),
    };
    crate::scheduler::reap_terminated_tasks();
    let mut file = match vfs::open(b"/bin/sh.elf") {
        Ok(file) => file,
        Err(vfs::VfsError::Jfs(crate::jfs::Error::NotFound))
        | Err(vfs::VfsError::Fat32(crate::fat32::Fat32Error::NotFound)) => {
            serial_write(b"User shell /bin/sh.elf is missing; using kernel shell.\r\n");
            return UserShellOutcome::Missing;
        }
        Err(_) => {
            serial_write(b"User shell /bin/sh.elf could not be opened; using kernel shell.\r\n");
            return UserShellOutcome::LoadFailed;
        }
    };
    let file_size = match usize::try_from(file.size()) {
        Ok(size) if (64..=MAX_EXECUTABLE_FILE_SIZE).contains(&size) => size,
        _ => {
            serial_write(b"User shell has an unsupported executable size; using kernel shell.\r\n");
            return UserShellOutcome::Invalid;
        }
    };
    let mut image = Vec::new();
    if image.try_reserve_exact(file_size).is_err() {
        serial_write(b"Not enough memory to load user shell; using kernel shell.\r\n");
        return UserShellOutcome::LoadFailed;
    }
    image.resize(file_size, 0);
    let mut offset = 0usize;
    while offset < image.len() {
        let remaining = &mut image[offset..];
        match vfs::read(&mut file, remaining) {
            Ok(0) | Err(_) => {
                serial_write(b"Unable to read user shell; using kernel shell.\r\n");
                return UserShellOutcome::LoadFailed;
            }
            Ok(count) if count <= remaining.len() => offset += count,
            Ok(_) => {
                serial_write(b"Invalid user shell read result; using kernel shell.\r\n");
                return UserShellOutcome::LoadFailed;
            }
        }
    }
    drop(file);
    scheduler::reset_input_wait_verification();
    scheduler::reset_ipc_wait_verification();
    let arguments: [&[u8]; 1] = [b"/bin/sh.elf"];
    let task = match scheduler::spawn_initial_shell_elf(&image, &arguments) {
        Ok(task) => task,
        Err(error) => {
            serial_write(b"SHINU_USER_SHELL_START_ERROR=");
            serial_write(scheduler_error_name(error));
            serial_write(b"\r\n");
            let (active, terminated, capacity) = scheduler::task_counts();
            serial_write(b"SHINU_USER_SHELL_TASK_COUNTS=");
            serial_write_u64(active as u64);
            serial_write(b",");
            serial_write_u64(terminated as u64);
            serial_write(b",");
            serial_write_u64(capacity as u64);
            serial_write(b"\r\n");
            serial_write(b"User shell ELF validation or startup failed; using kernel shell.\r\n");
            return UserShellOutcome::StartFailed;
        }
    };
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"AFTER_USER_SHELL_SPAWN");
    serial_write(b"SHINU_USER_SHELL_STARTED\r\n");
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"BEFORE_USER_SHELL_WAIT");
    let outcome = match scheduler::wait_for(task) {
        Ok(status) => {
            serial_write(b"User shell exited with status ");
            serial_write_i64(status);
            serial_write(b".\r\n");
            serial_write(b"SHINU_USER_SHELL_EXIT_STATUS=");
            serial_write_i64(status);
            serial_write(b"\r\n");
            UserShellOutcome::Exited
        }
        Err(error) => {
            serial_write(b"SHINU_USER_SHELL_WAIT_ERROR=");
            serial_write(wait_error_name(error));
            serial_write(b"\r\n");
            serial_write(b"User shell wait failed; using kernel shell.\r\n");
            UserShellOutcome::WaitFailed
        }
    };
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"AFTER_USER_SHELL_WAIT");

    let mut ap_user_execution = false;
    for cpu in 0..crate::smp::MAX_CPUS {
        let count = scheduler::user_execution_count(cpu);
        if count != 0 && cpu != 0 {
            ap_user_execution = true;
        }
        if crate::smp::scheduler_online(cpu) {
            serial_write(b"SHINU_SMP_USER_EXECUTION_CPU_");
            serial_write_u64(cpu as u64);
            serial_write(b"=");
            serial_write_u64(count);
            serial_write(b"\r\n");
        }
    }
    serial_write(b"SHINU_SMP_USER_EXECUTION_AP=");
    serial_write_u64(u64::from(ap_user_execution));
    serial_write(b"\r\nSHINU_SMP_TLB_SHOOTDOWN_ACKS=");
    serial_write_u64(crate::smp::tlb_shootdown_acknowledgements());
    serial_write(b"\r\n");

    if scheduler::ipc_wait_spurious_resumes() == 0 {
        serial_write(b"SHINU_IPC_WAIT_WAKEUP_OK\r\n");
    } else {
        serial_write(b"SHINU_IPC_WAIT_WAKEUP_FAILED\r\n");
    }
    if scheduler::input_wait_spurious_resumes() == 0 {
        serial_write(b"SHINU_TTY_UNRELATED_WAKE_OK\r\n");
    } else {
        serial_write(b"SHINU_TTY_UNRELATED_WAKE_FAILED\r\n");
    }

    outcome
}

/// Starts the early interactive shell. Input is read through the shared
/// canonical TTY backed by PS/2 IRQ1; output is mirrored to the framebuffer
/// and COM1 serial console.
pub fn run(block_test: bool, vfs_test: bool, provisioning_test: bool) -> ! {
    print_banner();
    let mut input = [0u8; INPUT_CAPACITY];
    interrupts::enable();
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"BEFORE_VFS");
    let storage_outcome = initialize_vfs(vfs_test, provisioning_test);
    if !crate::bootstrap_stack_guard_intact() {
        serial_write(b"SHINU_BOOTSTRAP_STACK_GUARD_FAILED_AFTER_VFS\r\n");
        crate::halt();
    }
    serial_write(b"SHINU_BOOTSTRAP_STACK_GUARD_OK_AFTER_VFS\r\n");
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"AFTER_VFS");
    if block_test {
        run_block_self_test();
    }
    if vfs_test {
        match vfs::mounted_info().map(|info| info.filesystem) {
            Some(vfs::FilesystemType::Jfs) => run_jfs_vfs_self_test(),
            Some(vfs::FilesystemType::Fat32) => run_vfs_self_test(),
            None => fail_storage_self_test(b"VFS test requested without a mounted filesystem"),
        }
    }
    let bootstrap_outcome = if !vfs_test
        && matches!(
            storage_outcome,
            StorageStartupOutcome::ExistingRoot | StorageStartupOutcome::ProvisionedRoot
        )
        && matches!(
            vfs::mounted_info().map(|info| info.filesystem),
            Some(vfs::FilesystemType::Jfs)
        ) {
        match crate::userland_bootstrap::install() {
            Ok(crate::userland_bootstrap::InstallOutcome::Installed) => {
                serial_write(b"SHINU_USERLAND_BOOTSTRAP_INSTALLED\r\n");
                BootstrapStartupOutcome::Ready
            }
            Ok(crate::userland_bootstrap::InstallOutcome::AlreadyInstalled) => {
                serial_write(b"SHINU_USERLAND_BOOTSTRAP_ALREADY_INSTALLED\r\n");
                BootstrapStartupOutcome::Ready
            }
            Err(crate::userland_bootstrap::InstallError::Conflict(path)) => {
                serial_write(b"Userland bootstrap conflict at ");
                serial_write(path);
                serial_write(b"; existing data preserved. The user shell will be validated independently.\r\n");
                serial_write(b"SHINU_USERLAND_BOOTSTRAP_CONFLICT\r\n");
                BootstrapStartupOutcome::ConflictPreserved
            }
            Err(crate::userland_bootstrap::InstallError::Verification(path)) => {
                serial_write(b"Userland bootstrap verification failed at ");
                serial_write(path);
                serial_write(b"; entering kernel recovery shell.\r\n");
                serial_write(b"SHINU_USERLAND_BOOTSTRAP_FAILED\r\n");
                BootstrapStartupOutcome::Failed
            }
            Err(crate::userland_bootstrap::InstallError::WriteFailed(path)) => {
                serial_write(b"Userland bootstrap write failed at ");
                serial_write(path);
                serial_write(b"; entering kernel recovery shell.\r\n");
                serial_write(b"SHINU_USERLAND_BOOTSTRAP_FAILED\r\n");
                BootstrapStartupOutcome::Failed
            }
            Err(crate::userland_bootstrap::InstallError::Filesystem) => {
                serial_write(b"Userland bootstrap filesystem operation failed; entering kernel recovery shell.\r\n");
                serial_write(b"SHINU_USERLAND_BOOTSTRAP_FAILED\r\n");
                BootstrapStartupOutcome::Failed
            }
        }
    } else {
        BootstrapStartupOutcome::NotRequired
    };

    if !crate::bootstrap_stack_guard_intact() {
        serial_write(b"SHINU_BOOTSTRAP_STACK_GUARD_FAILED_AFTER_BOOTSTRAP\r\n");
        crate::halt();
    }
    serial_write(b"SHINU_BOOTSTRAP_STACK_GUARD_OK_AFTER_BOOTSTRAP\r\n");
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"AFTER_BOOTSTRAP");
    let calibrated_aps = crate::smp::prepare_scheduler_aps();
    let scheduler_online_cpus = crate::smp::start_scheduler_aps();
    serial_write(b"SMP scheduler-online CPUs: ");
    serial_write_u64(scheduler_online_cpus as u64);
    serial_write(b" (AP timer-calibrated CPUs including BSP: ");
    serial_write_u64(calibrated_aps as u64);
    serial_write(b")\r\nSHINU_SMP_SCHEDULER_ONLINE_CPUS=");
    serial_write_u64(scheduler_online_cpus as u64);
    serial_write(b"\r\n");
    #[cfg(feature = "smp-test-hooks")]
    report_scheduler_active(b"AFTER_AP_START");
    if let Some(passed) = crate::smp::finish_ap_timer_failure_test() {
        serial_write(b"SHINU_SMP_AP_TIMER_FAILURE_RESULT=");
        serial_write(if passed { b"PASS" } else { b"FAIL" });
        serial_write(b"\r\n");
    }

    #[cfg(feature = "smp-test-hooks")]
    if crate::power::initialize_test_ap_tasks().is_err() {
        fail_storage_self_test(b"could not initialize AP power safe-point test tasks");
    }

    let user_shell_outcome = match storage_outcome {
        StorageStartupOutcome::ExistingRoot | StorageStartupOutcome::ProvisionedRoot
            if bootstrap_outcome != BootstrapStartupOutcome::Failed =>
        {
            Some(run_user_shell_if_available())
        }
        _ => None,
    };
    let recovery_reason = match storage_outcome {
        StorageStartupOutcome::ExistingRoot | StorageStartupOutcome::ProvisionedRoot => {
            if bootstrap_outcome == BootstrapStartupOutcome::Failed {
                RecoveryReason::BootstrapFailed
            } else {
                match user_shell_outcome {
                    Some(UserShellOutcome::Missing) => RecoveryReason::UserShellMissing,
                    Some(UserShellOutcome::Invalid) => RecoveryReason::UserShellInvalid,
                    Some(UserShellOutcome::LoadFailed) => RecoveryReason::UserShellLoadFailed,
                    Some(UserShellOutcome::StartFailed) => RecoveryReason::UserShellStartFailed,
                    Some(UserShellOutcome::WaitFailed) => RecoveryReason::UserShellWaitFailed,
                    Some(UserShellOutcome::Exited) | None => RecoveryReason::UserShellExited,
                }
            }
        }
        StorageStartupOutcome::NoRootVolume => RecoveryReason::NoRootVolume,
        StorageStartupOutcome::DeviceUnavailable => RecoveryReason::BlockDeviceUnavailable,
        StorageStartupOutcome::RecoveryRequired(reason) => reason,
    };

    match crate::kernel_lock::acquire() {
        Ok(_kernel_lock) => {
            crate::scheduler::reap_terminated_tasks();
            serial_write(b"SHINU_RECOVERY_REASON=");
            serial_write(recovery_reason.marker());
            serial_write(b"\r\n");
            serial_write(recovery_reason.description());
            serial_write(b"\r\n");
            serial_write(b"SHINU_SHELL_READY\r\n");
            print_prompt();
            serial_write(b"SHINU_RECOVERY_CONSOLE_READY\r\n");
        }
        Err(_) => crate::halt(),
    }

    loop {
        match tty::read(&mut input) {
            Ok(0) => {}
            Ok(length) => {
                let command_length = length.saturating_sub(1);
                let command_end = input[..command_length]
                    .iter()
                    .position(|byte| *byte == b' ' || *byte == b'\t')
                    .unwrap_or(command_length);
                for character in &mut input[..command_end] {
                    *character = character.to_ascii_lowercase();
                }
                match crate::kernel_lock::acquire() {
                    Ok(_kernel_lock) => {
                        crate::scheduler::reap_terminated_tasks();
                        execute_command(&input[..command_length]);
                        print_prompt();
                    }
                    Err(_) => crate::halt(),
                }
            }
            Err(tty::TtyError::DeviceUnavailable) => {
                {
                    let _kernel_lock =
                        crate::kernel_lock::acquire().unwrap_or_else(|_| crate::halt());
                    serial_write(b"ERROR: keyboard input is unavailable; shell halted.\r\n");
                }
                loop {
                    unsafe {
                        core::arch::asm!("hlt", options(nomem, nostack));
                    }
                }
            }
            Err(tty::TtyError::ReaderBusy | tty::TtyError::SchedulerUnavailable) => {
                let _kernel_lock = crate::kernel_lock::acquire().unwrap_or_else(|_| crate::halt());
                serial_write(b"ERROR: console input is temporarily unavailable.\r\n");
                print_prompt();
            }
        }
    }
}
