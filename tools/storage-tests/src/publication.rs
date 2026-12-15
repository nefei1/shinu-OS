use super::{fat32, jfs, partition, vfs_publication, vfs_temporary, MemoryDisk};
use vfs_publication::{PathState, PublicationOps, PublicationOutcome, PublicationReport};
use vfs_temporary::{
    cleanup_identity_matches, cleanup_retry_exhausted, TemporaryFileEntry,
};
use std::vec::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Backend {
    Jfs,
    Fat32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Identity {
    Jfs(jfs::ObjectIdentity),
    Fat32(u64, usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Operation {
    Rename,
    Remove,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Io {
    Write,
    Flush,
}

#[derive(Clone, Copy)]
struct Fault {
    operation: Operation,
    call: usize,
    io: Io,
    offset: usize,
}

#[derive(Clone, Copy, Default)]
struct Trace {
    rename_calls: usize,
    rename_writes: [usize; 3],
    rename_flushes: [usize; 3],
    remove_writes: usize,
    remove_flushes: usize,
}

enum Volume<'a> {
    Jfs(&'a mut jfs::Volume),
    Fat32(&'a mut fat32::Volume),
}

struct RealOps<'a> {
    volume: Volume<'a>,
    disk: &'a mut MemoryDisk,
    faults: [Option<Fault>; 2],
    trace: Trace,
}

fn arm_faults(
    disk: &mut MemoryDisk,
    faults: &[Option<Fault>; 2],
    operation: Operation,
    call: usize,
) {
    for fault in faults
        .iter()
        .flatten()
        .filter(|fault| fault.operation == operation && fault.call == call)
    {
        match fault.io {
            Io::Write => disk.fail_write_at = Some(disk.write_attempts + fault.offset),
            Io::Flush => disk.fail_flush_at = Some(disk.flush_attempts + fault.offset),
        }
    }
}

impl PublicationOps for RealOps<'_> {
    type Identity = Identity;

    fn path_state(&mut self, path: &[u8]) -> PathState<Self::Identity> {
        match &mut self.volume {
            Volume::Jfs(volume) => {
                if volume.is_read_only() {
                    PathState::Unknown
                } else {
                    match volume.file_identity(self.disk, path) {
                        Ok(identity) => PathState::Present(Identity::Jfs(identity)),
                        Err(jfs::Error::NotFound) => PathState::Absent,
                        Err(_) => PathState::Unknown,
                    }
                }
            }
            Volume::Fat32(volume) => match volume.file_identity(self.disk, path) {
                Ok((sector, offset)) => PathState::Present(Identity::Fat32(sector, offset)),
                Err(fat32::Fat32Error::NotFound) => PathState::Absent,
                Err(_) => PathState::Unknown,
            },
        }
    }

    fn rename(&mut self, source: &[u8], destination: &[u8]) -> Result<(), ()> {
        self.trace.rename_calls += 1;
        let call = self.trace.rename_calls;
        arm_faults(self.disk, &self.faults, Operation::Rename, call);
        let writes_before = self.disk.write_attempts;
        let flushes_before = self.disk.flush_attempts;
        let result = match &mut self.volume {
            Volume::Jfs(volume) => volume.rename(self.disk, source, destination).map_err(|_| ()),
            Volume::Fat32(volume) => volume.rename(self.disk, source, destination).map_err(|_| ()),
        };
        if call <= 3 {
            self.trace.rename_writes[call - 1] = self.disk.write_attempts - writes_before;
            self.trace.rename_flushes[call - 1] = self.disk.flush_attempts - flushes_before;
        }
        result
    }

    fn remove_file(&mut self, path: &[u8]) -> Result<(), ()> {
        arm_faults(self.disk, &self.faults, Operation::Remove, 1);
        let writes_before = self.disk.write_attempts;
        let flushes_before = self.disk.flush_attempts;
        let result = match &mut self.volume {
            Volume::Jfs(volume) => volume.remove_file(self.disk, path).map_err(|_| ()),
            Volume::Fat32(volume) => volume.remove_file(self.disk, path).map_err(|_| ()),
        };
        self.trace.remove_writes += self.disk.write_attempts - writes_before;
        self.trace.remove_flushes += self.disk.flush_attempts - flushes_before;
        result
    }
}

const STAGE: &[u8] = b"/STAGE.TXT";
const TARGET: &[u8] = b"/TARGET.TXT";
const BACKUP: &[u8] = b"/BACKUP.TXT";
const OLD: &[u8] = b"old-target-version";
const NEW: &[u8] = b"new-staged-version";

fn partition() -> partition::Partition {
    partition::Partition {
        start_lba: 8,
        sector_count: 70_000,
        kind: partition::PartitionType::Mbr(0x0C),
    }
}

fn fixture(backend: Backend, target_exists: bool) -> MemoryDisk {
    match backend {
        Backend::Jfs => {
            let mut disk = MemoryDisk::new(66_700);
            let mut volume = jfs::Volume::format(&mut disk, 8, 66_600, [0x62; 16]).unwrap();
            let mut stage = volume.create(&mut disk, STAGE).unwrap();
            assert_eq!(volume.write(&mut disk, &mut stage, NEW), Ok(NEW.len()));
            drop(stage);
            if target_exists {
                let mut target = volume.create(&mut disk, TARGET).unwrap();
                assert_eq!(volume.write(&mut disk, &mut target, OLD), Ok(OLD.len()));
            }
            disk
        }
        Backend::Fat32 => {
            let mut disk = MemoryDisk::new(70_008);
            let mut volume = fat32::format(&mut disk, partition()).unwrap();
            let mut stage = volume.create(&mut disk, STAGE).unwrap();
            assert_eq!(volume.write(&mut disk, &mut stage, NEW), Ok(NEW.len()));
            drop(stage);
            if target_exists {
                let mut target = volume.create(&mut disk, TARGET).unwrap();
                assert_eq!(volume.write(&mut disk, &mut target, OLD), Ok(OLD.len()));
            }
            disk
        }
    }
}

fn run(
    backend: Backend,
    disk: &mut MemoryDisk,
    faults: [Option<Fault>; 2],
    target_exists: bool,
) -> (PublicationReport<Identity>, Trace) {
    match backend {
        Backend::Jfs => {
            let mut volume = jfs::Volume::mount(disk, 8, 66_600).unwrap();
            let mut ops = RealOps {
                volume: Volume::Jfs(&mut volume),
                disk,
                faults,
                trace: Trace::default(),
            };
            let staged = ops.path_state(STAGE).identity().expect("stage identity");
            let target = ops.path_state(TARGET).identity();
            let report = vfs_publication::publish(
                &mut ops,
                STAGE,
                TARGET,
                target_exists.then_some(BACKUP),
                staged,
                target,
            );
            (report, ops.trace)
        }
        Backend::Fat32 => {
            let mut volume = fat32::Volume::mount(disk, partition()).unwrap();
            let mut ops = RealOps {
                volume: Volume::Fat32(&mut volume),
                disk,
                faults,
                trace: Trace::default(),
            };
            let staged = ops.path_state(STAGE).identity().expect("stage identity");
            let target = ops.path_state(TARGET).identity();
            let report = vfs_publication::publish(
                &mut ops,
                STAGE,
                TARGET,
                target_exists.then_some(BACKUP),
                staged,
                target,
            );
            (report, ops.trace)
        }
    }
}

fn read_candidate(backend: Backend, disk: &mut MemoryDisk, path: &[u8]) -> Option<Vec<u8>> {
    match backend {
        Backend::Jfs => {
            let volume = jfs::Volume::mount(disk, 8, 66_600).unwrap();
            let mut file = match volume.open(disk, path) {
                Ok(file) => file,
                Err(jfs::Error::NotFound) => return None,
                Err(error) => panic!("JFS open failed: {error:?}"),
            };
            let mut output = [0u8; 64];
            let length = volume.read(disk, &mut file, &mut output).unwrap();
            Some(output[..length].to_vec())
        }
        Backend::Fat32 => {
            let volume = fat32::Volume::mount(disk, partition()).unwrap();
            let mut file = match volume.open(disk, path) {
                Ok(file) => file,
                Err(fat32::Fat32Error::NotFound) => return None,
                Err(error) => panic!("FAT32 open failed: {error:?}"),
            };
            let mut output = [0u8; 64];
            let length = volume.read(disk, &mut file, &mut output).unwrap();
            Some(output[..length].to_vec())
        }
    }
}

fn identity_for_path(backend: Backend, disk: &mut MemoryDisk, path: &[u8]) -> Option<Identity> {
    match backend {
        Backend::Jfs => {
            let volume = jfs::Volume::mount(disk, 8, 66_600).unwrap();
            volume.file_identity(disk, path).ok().map(Identity::Jfs)
        }
        Backend::Fat32 => {
            let volume = fat32::Volume::mount(disk, partition()).unwrap();
            volume.file_identity(disk, path).ok().map(|(sector, offset)| Identity::Fat32(sector, offset))
        }
    }
}

fn assert_report_matches_disk(backend: Backend, disk: &mut MemoryDisk, report: PublicationReport<Identity>) {
    let actual_staged = identity_for_path(backend, disk, STAGE);
    let actual_target = identity_for_path(backend, disk, TARGET);
    let actual_backup = identity_for_path(backend, disk, BACKUP);
    match report.staged {
        PathState::Present(identity) => assert_eq!(actual_staged, Some(identity)),
        PathState::Absent => assert_eq!(actual_staged, None),
        PathState::Unknown => {}
    }
    match report.target {
        PathState::Present(identity) => assert_eq!(actual_target, Some(identity)),
        PathState::Absent => assert_eq!(actual_target, None),
        PathState::Unknown => {}
    }
    match report.backup {
        PathState::Present(identity) => assert_eq!(actual_backup, Some(identity)),
        PathState::Absent => assert_eq!(actual_backup, None),
        PathState::Unknown => {}
    }
}

fn assert_existing_outcome(backend: Backend, disk: &mut MemoryDisk, report: PublicationReport<Identity>) {
    assert_report_matches_disk(backend, disk, report);
    let outcome = report.outcome;
    let target = read_candidate(backend, disk, TARGET);
    let stage = read_candidate(backend, disk, STAGE);
    let backup = read_candidate(backend, disk, BACKUP);
    match outcome {
        PublicationOutcome::Published => {
            assert_eq!(target.as_deref(), Some(NEW));
            assert_eq!(stage, None);
            assert_eq!(backup, None);
        }
        PublicationOutcome::PublishedWithBackup => {
            assert_eq!(target.as_deref(), Some(NEW));
            assert_eq!(stage, None);
            assert_eq!(backup.as_deref(), Some(OLD));
        }
        PublicationOutcome::NotPublished => {
            assert_eq!(target.as_deref(), Some(OLD));
            assert_eq!(stage.as_deref(), Some(NEW));
            assert_eq!(backup, None);
        }
        PublicationOutcome::RecoveryRequired => {
            let candidates = [target, stage, backup];
            assert!(
                candidates.iter().any(|candidate| candidate.as_deref() == Some(OLD)),
                "lost original candidate on {backend:?}"
            );
            assert!(
                candidates.iter().any(|candidate| candidate.as_deref() == Some(NEW)),
                "lost staged candidate on {backend:?}"
            );
        }
    }
}

fn assert_backup_cleanup_outcome(
    backend: Backend,
    disk: &mut MemoryDisk,
    report: PublicationReport<Identity>,
) {
    assert_report_matches_disk(backend, disk, report);
    assert!(
        matches!(
            report.outcome,
            PublicationOutcome::Published
                | PublicationOutcome::PublishedWithBackup
                | PublicationOutcome::RecoveryRequired
        ),
        "backup cleanup failure unexpectedly rolled publication back: {:?}",
        report.outcome
    );
    assert_eq!(
        read_candidate(backend, disk, TARGET).as_deref(),
        Some(NEW),
        "published target was lost on {backend:?}"
    );
    assert_eq!(
        read_candidate(backend, disk, STAGE),
        None,
        "staged path unexpectedly survived completed target rename on {backend:?}"
    );
    if let Some(backup) = read_candidate(backend, disk, BACKUP) {
        assert_eq!(
            backup.as_slice(),
            OLD,
            "backup path contains an unexpected candidate on {backend:?}"
        );
    }
}

fn assert_new_target_outcome(backend: Backend, disk: &mut MemoryDisk, report: PublicationReport<Identity>) {
    assert_report_matches_disk(backend, disk, report);
    let outcome = report.outcome;
    let target = read_candidate(backend, disk, TARGET);
    let stage = read_candidate(backend, disk, STAGE);
    match outcome {
        PublicationOutcome::Published => {
            assert_eq!(target.as_deref(), Some(NEW));
            assert_eq!(stage, None);
        }
        PublicationOutcome::NotPublished => {
            assert_eq!(target, None);
            assert_eq!(stage.as_deref(), Some(NEW));
        }
        PublicationOutcome::RecoveryRequired => {
            assert!(target.as_deref() == Some(NEW) || stage.as_deref() == Some(NEW));
        }
        PublicationOutcome::PublishedWithBackup => panic!("unexpected backup outcome"),
    }
}

fn for_backends(mut test: impl FnMut(Backend)) {
    test(Backend::Jfs);
    test(Backend::Fat32);
}

#[test]
fn jfs_and_fat32_publication_cover_every_rename_remove_and_flush_failure_boundary() {
    for_backends(|backend| {
        let base = fixture(backend, true);
        let mut successful_disk = base.clone();
        let (successful, trace) = run(backend, &mut successful_disk, [None, None], true);
        assert_eq!(successful.outcome, PublicationOutcome::Published);
        assert_existing_outcome(backend, &mut successful_disk, successful);

        for call in 1..=2 {
            for offset in 1..=trace.rename_writes[call - 1] {
                let mut disk = base.clone();
                let fault = Fault { operation: Operation::Rename, call, io: Io::Write, offset };
                let (report, _) = run(backend, &mut disk, [Some(fault), None], true);
                assert_existing_outcome(backend, &mut disk, report);
            }
            for offset in 1..=trace.rename_flushes[call - 1] {
                let mut disk = base.clone();
                let fault = Fault { operation: Operation::Rename, call, io: Io::Flush, offset };
                let (report, _) = run(backend, &mut disk, [Some(fault), None], true);
                assert_existing_outcome(backend, &mut disk, report);
            }
        }

        for offset in 1..=trace.remove_writes {
            let mut disk = base.clone();
            let fault = Fault { operation: Operation::Remove, call: 1, io: Io::Write, offset };
            let (report, _) = run(backend, &mut disk, [Some(fault), None], true);
            assert_backup_cleanup_outcome(backend, &mut disk, report);
        }
        for offset in 1..=trace.remove_flushes {
            let mut disk = base.clone();
            let fault = Fault { operation: Operation::Remove, call: 1, io: Io::Flush, offset };
            let (report, _) = run(backend, &mut disk, [Some(fault), None], true);
            assert_backup_cleanup_outcome(backend, &mut disk, report);
        }

        let stage_fault = Fault { operation: Operation::Rename, call: 2, io: Io::Write, offset: 1 };
        let mut probe = base.clone();
        let (probe_report, rollback_trace) =
            run(backend, &mut probe, [Some(stage_fault), None], true);
        if rollback_trace.rename_calls == 3 {
            for io in [Io::Write, Io::Flush] {
                let count = match io {
                    Io::Write => rollback_trace.rename_writes[2],
                    Io::Flush => rollback_trace.rename_flushes[2],
                };
                for offset in 1..=count {
                    let mut disk = base.clone();
                    let rollback_fault = Fault { operation: Operation::Rename, call: 3, io, offset };
                    let (report, _) =
                        run(backend, &mut disk, [Some(stage_fault), Some(rollback_fault)], true);
                    assert_existing_outcome(backend, &mut disk, report);
                }
            }
        } else {
            // JFS becomes read-only after an uncertain metadata commit. Its path
            // observations are intentionally Unknown, so publication retains all
            // candidates instead of attempting a rollback from stale metadata.
            assert_eq!(backend, Backend::Jfs);
            assert_existing_outcome(backend, &mut probe, probe_report);
        }
    });
}

#[test]
fn jfs_and_fat32_new_target_publication_cover_every_rename_write_and_flush_boundary() {
    for_backends(|backend| {
        let base = fixture(backend, false);
        let mut successful_disk = base.clone();
        let (successful, trace) = run(backend, &mut successful_disk, [None, None], false);
        assert_eq!(successful.outcome, PublicationOutcome::Published);
        assert_new_target_outcome(backend, &mut successful_disk, successful);

        for io in [Io::Write, Io::Flush] {
            let count = match io {
                Io::Write => trace.rename_writes[0],
                Io::Flush => trace.rename_flushes[0],
            };
            for offset in 1..=count {
                let mut disk = base.clone();
                let fault = Fault { operation: Operation::Rename, call: 1, io, offset };
                let (report, _) = run(backend, &mut disk, [Some(fault), None], false);
                assert_new_target_outcome(backend, &mut disk, report);
            }
        }
    });
}

fn temporary_fixture(backend: Backend) -> MemoryDisk {
    fixture(backend, false)
}

fn temporary_identity(backend: Backend, disk: &mut MemoryDisk) -> Identity {
    match backend {
        Backend::Jfs => {
            let volume = jfs::Volume::mount(disk, 8, 66_600).unwrap();
            Identity::Jfs(volume.file_identity(disk, STAGE).unwrap())
        }
        Backend::Fat32 => {
            let volume = fat32::Volume::mount(disk, partition()).unwrap();
            let (sector, offset) = volume.file_identity(disk, STAGE).unwrap();
            Identity::Fat32(sector, offset)
        }
    }
}

fn fail_first_remove_write(backend: Backend, disk: &mut MemoryDisk) -> Result<(), ()> {
    match backend {
        Backend::Jfs => {
            let mut volume = jfs::Volume::mount(disk, 8, 66_600).unwrap();
            disk.fail_write_at = Some(disk.write_attempts + 1);
            volume.remove_file(disk, STAGE).map_err(|_| ())
        }
        Backend::Fat32 => {
            let mut volume = fat32::Volume::mount(disk, partition()).unwrap();
            disk.fail_write_at = Some(disk.write_attempts + 1);
            volume.remove_file(disk, STAGE).map_err(|_| ())
        }
    }
}

fn observed_temporary_identity(backend: Backend, disk: &mut MemoryDisk) -> Option<Identity> {
    match backend {
        Backend::Jfs => {
            let volume = jfs::Volume::mount(disk, 8, 66_600).unwrap();
            volume.file_identity(disk, STAGE).ok().map(Identity::Jfs)
        }
        Backend::Fat32 => {
            let volume = fat32::Volume::mount(disk, partition()).unwrap();
            volume.file_identity(disk, STAGE).ok().map(|(sector, offset)| Identity::Fat32(sector, offset))
        }
    }
}

#[test]
fn jfs_and_fat32_temporary_cleanup_failures_retain_and_quarantine_the_owned_entry() {
    for_backends(|backend| {
        let mut disk = temporary_fixture(backend);
        let identity = temporary_identity(backend, &mut disk);
        let mut entry = TemporaryFileEntry::<Identity>::EMPTY;
        entry.active = true;
        entry.owner_pid = 42;
        entry.path[..STAGE.len()].copy_from_slice(STAGE);
        entry.path_length = STAGE.len();
        entry.identity = Some(identity);

        for attempt in 0..3 {
            let before = observed_temporary_identity(backend, &mut disk);
            assert!(cleanup_identity_matches(Some(identity), before));
            assert!(fail_first_remove_write(backend, &mut disk).is_err());
            let after = observed_temporary_identity(backend, &mut disk);
            if after.is_none() {
                entry.active = false;
                break;
            }
            if !cleanup_identity_matches(Some(identity), after) {
                entry.quarantined = true;
                break;
            }
            let exhausted = cleanup_retry_exhausted(&mut entry, 3);
            assert_eq!(exhausted, attempt == 2);
        }

        assert!(entry.active, "failed cleanup must retain its registry entry");
        assert!(entry.quarantined, "repeated storage failure must quarantine the entry");
        assert_eq!(entry.owner_pid, 42);
        assert_eq!(entry.identity, Some(identity));
        assert_eq!(observed_temporary_identity(backend, &mut disk), Some(identity));
    });
}
