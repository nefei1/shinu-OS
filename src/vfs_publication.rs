#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathState {
    Present,
    Absent,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PublicationOutcome {
    Published,
    PublishedWithBackup,
    NotPublished,
    RecoveryRequired,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicationReport {
    pub outcome: PublicationOutcome,
    pub staged: PathState,
    pub target: PathState,
    pub backup: PathState,
}

pub trait PublicationOps {
    fn path_state(&mut self, path: &[u8]) -> PathState;
    fn rename(&mut self, source: &[u8], destination: &[u8]) -> Result<(), ()>;
    fn remove_file(&mut self, path: &[u8]) -> Result<(), ()>;
}

fn report<Ops: PublicationOps>(
    ops: &mut Ops,
    temporary_path: &[u8],
    target_path: &[u8],
    backup_path: Option<&[u8]>,
    outcome: PublicationOutcome,
) -> PublicationReport {
    PublicationReport {
        outcome,
        staged: ops.path_state(temporary_path),
        target: ops.path_state(target_path),
        backup: backup_path.map_or(PathState::Absent, |path| ops.path_state(path)),
    }
}

/// Publishes a closed staged file while classifying every namespace transition.
///
/// Backend return codes are advisory: after each rename/removal, the observed
/// namespace decides whether the operation committed, rolled back, or needs
/// manual recovery.
pub fn publish<Ops: PublicationOps>(
    ops: &mut Ops,
    temporary_path: &[u8],
    target_path: &[u8],
    backup_path: Option<&[u8]>,
    target_was_present: bool,
) -> PublicationReport {
    if !target_was_present {
        let _ = ops.rename(temporary_path, target_path);
        let staged = ops.path_state(temporary_path);
        let target = ops.path_state(target_path);
        let outcome = match (staged, target) {
            (PathState::Absent, PathState::Present) => PublicationOutcome::Published,
            (PathState::Present, PathState::Absent) => PublicationOutcome::NotPublished,
            _ => PublicationOutcome::RecoveryRequired,
        };
        return PublicationReport {
            outcome,
            staged,
            target,
            backup: PathState::Absent,
        };
    }

    let Some(backup_path) = backup_path else {
        return report(
            ops,
            temporary_path,
            target_path,
            None,
            PublicationOutcome::RecoveryRequired,
        );
    };

    let _ = ops.rename(target_path, backup_path);
    let target_after_backup = ops.path_state(target_path);
    let backup_after_backup = ops.path_state(backup_path);
    let staged_after_backup = ops.path_state(temporary_path);
    match (
        target_after_backup,
        backup_after_backup,
        staged_after_backup,
    ) {
        (PathState::Present, PathState::Absent, PathState::Present) => {
            return PublicationReport {
                outcome: PublicationOutcome::NotPublished,
                staged: staged_after_backup,
                target: target_after_backup,
                backup: backup_after_backup,
            };
        }
        (PathState::Absent, PathState::Present, PathState::Present) => {}
        _ => {
            return PublicationReport {
                outcome: PublicationOutcome::RecoveryRequired,
                staged: staged_after_backup,
                target: target_after_backup,
                backup: backup_after_backup,
            };
        }
    }

    let _ = ops.rename(temporary_path, target_path);
    let staged_after_publish = ops.path_state(temporary_path);
    let target_after_publish = ops.path_state(target_path);
    let backup_after_publish = ops.path_state(backup_path);
    match (
        staged_after_publish,
        target_after_publish,
        backup_after_publish,
    ) {
        (PathState::Absent, PathState::Present, PathState::Present) => {
            let _ = ops.remove_file(backup_path);
            let backup_after_cleanup = ops.path_state(backup_path);
            PublicationReport {
                outcome: if backup_after_cleanup == PathState::Absent {
                    PublicationOutcome::Published
                } else {
                    PublicationOutcome::PublishedWithBackup
                },
                staged: staged_after_publish,
                target: target_after_publish,
                backup: backup_after_cleanup,
            }
        }
        (PathState::Present, PathState::Absent, PathState::Present) => {
            let _ = ops.rename(backup_path, target_path);
            let staged_after_rollback = ops.path_state(temporary_path);
            let target_after_rollback = ops.path_state(target_path);
            let backup_after_rollback = ops.path_state(backup_path);
            let outcome = if (
                staged_after_rollback,
                target_after_rollback,
                backup_after_rollback,
            ) == (
                PathState::Present,
                PathState::Present,
                PathState::Absent,
            ) {
                PublicationOutcome::NotPublished
            } else {
                PublicationOutcome::RecoveryRequired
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
        fn path_state(&mut self, path: &[u8]) -> PathState {
            self.lookup_calls += 1;
            if self.unknown_lookup_at == Some(self.lookup_calls) {
                return PathState::Unknown;
            }
            if self.file(path).is_some() {
                PathState::Present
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

    #[test]
    fn new_target_publication_is_classified_for_both_backends() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, false);
            let result = publish(&mut backend, b"stage", b"target", None, false);
            assert_eq!(result.outcome, PublicationOutcome::Published);
            assert_eq!(backend.file(b"stage"), None);
            assert_eq!(backend.file(b"target").unwrap().object_id, 2);
        });
    }

    #[test]
    fn existing_target_is_replaced_and_backup_removed_for_both_backends() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            let result = publish(&mut backend, b"stage", b"target", Some(b"backup"), true);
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
            let result = publish(&mut backend, b"stage", b"target", Some(b"backup"), true);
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
            let result = publish(&mut backend, b"stage", b"target", Some(b"backup"), true);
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
            let result = publish(&mut backend, b"stage", b"target", Some(b"backup"), true);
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
            let result = publish(&mut backend, b"stage", b"target", Some(b"backup"), true);
            assert_eq!(result.outcome, PublicationOutcome::RecoveryRequired);
            assert_eq!(result.staged, PathState::Present);
            assert_eq!(result.target, PathState::Present);
            assert_eq!(result.backup, PathState::Present);
        });
    }

    #[test]
    fn backup_cleanup_failure_reports_published_with_backup() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, true);
            backend.remove_fault = RemoveFault::KeepThenError;
            let result = publish(&mut backend, b"stage", b"target", Some(b"backup"), true);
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
            let result = publish(&mut backend, b"stage", b"target", Some(b"backup"), true);
            assert_eq!(result.outcome, PublicationOutcome::Published);
            assert_eq!(backend.file(b"backup"), None);
        });
    }

    #[test]
    fn unknown_namespace_observation_requires_recovery() {
        for_backends(|kind| {
            let mut backend = FakeBackend::new(kind, false);
            backend.unknown_lookup_at = Some(1);
            let result = publish(&mut backend, b"stage", b"target", None, false);
            assert_eq!(result.outcome, PublicationOutcome::RecoveryRequired);
        });
    }
}
