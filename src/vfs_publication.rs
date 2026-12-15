#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathState<Identity> {
    Present(Identity),
    Absent,
    Unknown,
}

impl<Identity: Copy> PathState<Identity> {
    pub fn identity(self) -> Option<Identity> {
        match self {
            Self::Present(identity) => Some(identity),
            Self::Absent | Self::Unknown => None,
        }
    }

    pub fn is_absent(self) -> bool {
        matches!(self, Self::Absent)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationOutcome {
    Published,
    PublishedWithBackup,
    NotPublished,
    RecoveryRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicationReport<Identity> {
    pub outcome: PublicationOutcome,
    pub staged: PathState<Identity>,
    pub target: PathState<Identity>,
    pub backup: PathState<Identity>,
}

pub trait PublicationOps {
    type Identity: Copy + Eq;

    fn path_state(&mut self, path: &[u8]) -> PathState<Self::Identity>;
    fn rename(&mut self, source: &[u8], destination: &[u8]) -> Result<(), ()>;
    fn remove_file(&mut self, path: &[u8]) -> Result<(), ()>;
}

fn report<Ops: PublicationOps>(
    ops: &mut Ops,
    temporary_path: &[u8],
    target_path: &[u8],
    backup_path: Option<&[u8]>,
    outcome: PublicationOutcome,
) -> PublicationReport<Ops::Identity> {
    PublicationReport {
        outcome,
        staged: ops.path_state(temporary_path),
        target: ops.path_state(target_path),
        backup: backup_path.map_or(PathState::Absent, |path| ops.path_state(path)),
    }
}

/// Publishes a closed staged file while classifying every namespace transition.
///
/// The caller supplies the identities verified while holding the VFS namespace
/// lock. Backend return codes are advisory: after each operation, the observed
/// path identities decide whether the move committed, rolled back, or needs
/// manual recovery. FAT32 may issue a new directory-entry identity on rename;
/// the identity observed at each destination becomes the expected identity for
/// the next transition.
pub fn publish<Ops: PublicationOps>(
    ops: &mut Ops,
    temporary_path: &[u8],
    target_path: &[u8],
    backup_path: Option<&[u8]>,
    staged_identity: Ops::Identity,
    original_target_identity: Option<Ops::Identity>,
) -> PublicationReport<Ops::Identity> {
    let staged_before = ops.path_state(temporary_path);
    let target_before = ops.path_state(target_path);
    let expected_target = original_target_identity
        .map_or(PathState::Absent, PathState::Present);

    if staged_before != PathState::Present(staged_identity)
        || target_before != expected_target
        || original_target_identity == Some(staged_identity)
    {
        return report(
            ops,
            temporary_path,
            target_path,
            backup_path,
            PublicationOutcome::RecoveryRequired,
        );
    }

    let Some(original_target_identity) = original_target_identity else {
        let _ = ops.rename(temporary_path, target_path);
        let staged = ops.path_state(temporary_path);
        let target = ops.path_state(target_path);
        let outcome = match (staged, target) {
            (PathState::Absent, PathState::Present(_)) => PublicationOutcome::Published,
            (PathState::Present(identity), PathState::Absent)
                if identity == staged_identity =>
            {
                PublicationOutcome::NotPublished
            }
            _ => PublicationOutcome::RecoveryRequired,
        };
        return PublicationReport {
            outcome,
            staged,
            target,
            backup: PathState::Absent,
        };
    };

    let Some(backup_path) = backup_path else {
        return report(
            ops,
            temporary_path,
            target_path,
            None,
            PublicationOutcome::RecoveryRequired,
        );
    };
    if !ops.path_state(backup_path).is_absent() {
        return report(
            ops,
            temporary_path,
            target_path,
            Some(backup_path),
            PublicationOutcome::RecoveryRequired,
        );
    }

    let _ = ops.rename(target_path, backup_path);
    let staged_after_backup = ops.path_state(temporary_path);
    let target_after_backup = ops.path_state(target_path);
    let backup_after_backup = ops.path_state(backup_path);
    let backup_identity = match (
        staged_after_backup,
        target_after_backup,
        backup_after_backup,
    ) {
        (
            PathState::Present(identity),
            PathState::Present(target_identity),
            PathState::Absent,
        ) if identity == staged_identity && target_identity == original_target_identity => {
            return PublicationReport {
                outcome: PublicationOutcome::NotPublished,
                staged: staged_after_backup,
                target: target_after_backup,
                backup: backup_after_backup,
            };
        }
        (PathState::Present(identity), PathState::Absent, PathState::Present(backup_identity))
            if identity == staged_identity && backup_identity != staged_identity =>
        {
            backup_identity
        }
        _ => {
            return PublicationReport {
                outcome: PublicationOutcome::RecoveryRequired,
                staged: staged_after_backup,
                target: target_after_backup,
                backup: backup_after_backup,
            };
        }
    };

    let _ = ops.rename(temporary_path, target_path);
    let staged_after_publish = ops.path_state(temporary_path);
    let target_after_publish = ops.path_state(target_path);
    let backup_after_publish = ops.path_state(backup_path);
    match (
        staged_after_publish,
        target_after_publish,
        backup_after_publish,
    ) {
        (
            PathState::Absent,
            PathState::Present(target_identity),
            PathState::Present(current_backup_identity),
        ) if current_backup_identity == backup_identity
            && target_identity != backup_identity =>
        {
            let backup_before_cleanup = ops.path_state(backup_path);
            if backup_before_cleanup != PathState::Present(backup_identity) {
                return PublicationReport {
                    outcome: PublicationOutcome::RecoveryRequired,
                    staged: staged_after_publish,
                    target: target_after_publish,
                    backup: backup_before_cleanup,
                };
            }
            let _ = ops.remove_file(backup_path);
            let backup_after_cleanup = ops.path_state(backup_path);
            let outcome = match backup_after_cleanup {
                PathState::Absent => PublicationOutcome::Published,
                PathState::Present(identity) if identity == backup_identity => {
                    PublicationOutcome::PublishedWithBackup
                }
                _ => PublicationOutcome::RecoveryRequired,
            };
            PublicationReport {
                outcome,
                staged: staged_after_publish,
                target: target_after_publish,
                backup: backup_after_cleanup,
            }
        }
        (
            PathState::Present(identity),
            PathState::Absent,
            PathState::Present(current_backup_identity),
        ) if identity == staged_identity && current_backup_identity == backup_identity => {
            let _ = ops.rename(backup_path, target_path);
            let staged_after_rollback = ops.path_state(temporary_path);
            let target_after_rollback = ops.path_state(target_path);
            let backup_after_rollback = ops.path_state(backup_path);
            let outcome = match (
                staged_after_rollback,
                target_after_rollback,
                backup_after_rollback,
            ) {
                (
                    PathState::Present(staged_identity_after),
                    PathState::Present(restored_identity),
                    PathState::Absent,
                ) if staged_identity_after == staged_identity
                    && restored_identity != staged_identity =>
                {
                    PublicationOutcome::NotPublished
                }
                _ => PublicationOutcome::RecoveryRequired,
            };
            PublicationReport {
                outcome,
                staged: staged_after_rollback,
                target: target_after_rollback,
                backup: backup_after_rollback,
            }
        }
        _ => PublicationReport {
            outcome: PublicationOutcome::RecoveryRequired,
            staged: staged_after_publish,
            target: target_after_publish,
            backup: backup_after_publish,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    enum BackendKind {
        Jfs,
        Fat32,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct FileRecord {
        object_id: u64,
        directory_entry_id: u64,
    }

    #[derive(Clone, Copy)]
    enum RenameFault {
        Noop,
        MoveThenError,
        DuplicateThenError,
    }

    #[derive(Clone, Copy)]
    enum RemoveFault {
        None,
        KeepThenError,
        RemoveThenError,
    }

    struct FakeBackend {
        kind: BackendKind,
        files: [Option<FileRecord>; 3],
        rename_faults: [Option<RenameFault>; 3],
        rename_calls: usize,
        remove_fault: RemoveFault,
        lookup_calls: usize,
        unknown_lookup_at: Option<usize>,
        next_entry_id: u64,
    }

    impl FakeBackend {
        fn new(kind: BackendKind, target_exists: bool) -> Self {
            Self {
                kind,
                files: [
                    Some(FileRecord {
                        object_id: 2,
                        directory_entry_id: 20,
                    }),
                    target_exists.then_some(FileRecord {
                        object_id: 1,
                        directory_entry_id: 10,
                    }),
                    None,
                ],
                rename_faults: [None; 3],
                rename_calls: 0,
                remove_fault: RemoveFault::None,
                lookup_calls: 0,
                unknown_lookup_at: None,
                next_entry_id: 30,
            }
        }

        fn path_index(path: &[u8]) -> Option<usize> {
            match path {
                b"stage" => Some(0),
                b"target" => Some(1),
                b"backup" => Some(2),
                _ => None,
            }
        }

        fn file(&self, path: &[u8]) -> Option<FileRecord> {
            Self::path_index(path).and_then(|index| self.files[index])
        }

        fn move_file(&mut self, source: usize, destination: usize) {
            if self.files[destination].is_some() {
                return;
            }
            if let Some(mut file) = self.files[source].take() {
                if self.kind == BackendKind::Fat32 {
                    file.directory_entry_id = self.next_entry_id;
                    self.next_entry_id += 1;
                }
                self.files[destination] = Some(file);
            }
        }
    }

    impl PublicationOps for FakeBackend {
        type Identity = FileRecord;

        fn path_state(&mut self, path: &[u8]) -> PathState<Self::Identity> {
            self.lookup_calls += 1;
            if self.unknown_lookup_at == Some(self.lookup_calls) {
                return PathState::Unknown;
            }
            if let Some(file) = self.file(path) {
                PathState::Present(file)
            } else {
                PathState::Absent
            }
        }

        fn rename(&mut self, source: &[u8], destination: &[u8]) -> Result<(), ()> {
            self.rename_calls += 1;
            let source = Self::path_index(source).ok_or(())?;
            let destination = Self::path_index(destination).ok_or(())?;
            let fault = self
                .rename_faults
                .get(self.rename_calls - 1)
                .copied()
                .flatten();
            match fault {
                Some(RenameFault::Noop) => Err(()),
                Some(RenameFault::MoveThenError) => {
                    self.move_file(source, destination);
                    Err(())
                }
                Some(RenameFault::DuplicateThenError) => {
                    if self.files[destination].is_none() {
                        self.files[destination] = self.files[source];
                    }
                    Err(())
                }
                None => {
                    self.move_file(source, destination);
                    Ok(())
                }
            }
        }

        fn remove_file(&mut self, path: &[u8]) -> Result<(), ()> {
            let index = Self::path_index(path).ok_or(())?;
            match self.remove_fault {
                RemoveFault::KeepThenError => Err(()),
                RemoveFault::RemoveThenError => {
                    self.files[index] = None;
                    Err(())
                }
                RemoveFault::None => {
                    self.files[index] = None;
                    Ok(())
                }
            }
        }
    }

    fn for_backends(mut test: impl FnMut(BackendKind)) {
        test(BackendKind::Jfs);
        test(BackendKind::Fat32);
    }

    fn publish_fixture(backend: &mut FakeBackend) -> PublicationReport<FileRecord> {
        let staged = backend.file(b"stage").expect("fixture stage exists");
        let target = backend.file(b"target");
        publish(backend, b"stage", b"target", Some(b"backup"), staged, target)
    }

    #[test]
    fn existing_backup_candidate_is_never_overwritten_or_removed() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            let staged = backend.file(b"stage").unwrap();
            let target = backend.file(b"target").unwrap();
            let collision = FileRecord {
                object_id: 99,
                directory_entry_id: 99,
            };
            backend.files[2] = Some(collision);

            let report = publish(
                &mut backend,
                b"stage",
                b"target",
                Some(b"backup"),
                staged,
                Some(target),
            );
            assert_eq!(report.outcome, PublicationOutcome::RecoveryRequired);
            assert_eq!(backend.rename_calls, 0);
            assert_eq!(backend.file(b"stage"), Some(staged));
            assert_eq!(backend.file(b"target"), Some(target));
            assert_eq!(backend.file(b"backup"), Some(collision));
        });
    }

    #[test]
    fn new_target_publication_is_classified_for_both_backends() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, false);
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::Published);
            assert_eq!(backend.file(b"stage"), None);
            assert_eq!(backend.file(b"target").unwrap().object_id, 2);
        });
    }

    #[test]
    fn existing_target_is_replaced_and_backup_removed_for_both_backends() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::Published);
            let published = backend.file(b"target").unwrap();
            assert_eq!(published.object_id, 2);
            match kind {
                BackendKind::Jfs => assert_eq!(published.directory_entry_id, 20),
                BackendKind::Fat32 => assert_ne!(published.directory_entry_id, 20),
            }
            assert_eq!(backend.file(b"backup"), None);
            assert_eq!(backend.file(b"stage"), None);
        });
    }

    #[test]
    fn backend_error_after_a_completed_rename_is_resolved_from_state() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            backend.rename_faults[0] = Some(RenameFault::MoveThenError);
            backend.rename_faults[1] = Some(RenameFault::MoveThenError);
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::Published);
            assert_eq!(backend.file(b"target").unwrap().object_id, 2);
            assert_eq!(backend.file(b"backup"), None);
        });
    }

    #[test]
    fn failed_stage_rename_rolls_back_the_original_target() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            backend.rename_faults[1] = Some(RenameFault::Noop);
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::NotPublished);
            assert_eq!(backend.file(b"target").unwrap().object_id, 1);
            assert_eq!(backend.file(b"stage").unwrap().object_id, 2);
            assert_eq!(backend.file(b"backup"), None);
        });
    }

    #[test]
    fn failed_rollback_preserves_all_candidates_for_recovery() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            backend.rename_faults[1] = Some(RenameFault::Noop);
            backend.rename_faults[2] = Some(RenameFault::Noop);
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::RecoveryRequired);
            assert_eq!(backend.file(b"target"), None);
            assert_eq!(backend.file(b"stage").unwrap().object_id, 2);
            assert_eq!(backend.file(b"backup").unwrap().object_id, 1);
        });
    }

    #[test]
    fn ambiguous_namespace_state_is_never_reported_as_success() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            backend.rename_faults[1] = Some(RenameFault::DuplicateThenError);
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::RecoveryRequired);
            assert!(matches!(result.staged, PathState::Present(_)));
            assert!(matches!(result.target, PathState::Present(_)));
            assert!(matches!(result.backup, PathState::Present(_)));
        });
    }

    #[test]
    fn backup_cleanup_failure_reports_published_with_backup() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            backend.remove_fault = RemoveFault::KeepThenError;
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::PublishedWithBackup);
            assert_eq!(backend.file(b"target").unwrap().object_id, 2);
            assert_eq!(backend.file(b"backup").unwrap().object_id, 1);
        });
    }

    #[test]
    fn cleanup_error_after_removal_is_still_reported_as_published() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            backend.remove_fault = RemoveFault::RemoveThenError;
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::Published);
            assert_eq!(backend.file(b"backup"), None);
        });
    }

    #[test]
    fn unknown_namespace_observation_requires_recovery() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, false);
            backend.unknown_lookup_at = Some(1);
            let result = publish_fixture(&mut backend);
            assert_eq!(result.outcome, PublicationOutcome::RecoveryRequired);
        });
    }
}
