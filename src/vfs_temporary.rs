pub const TEMPORARY_FILE_CAPACITY: usize = 16;
pub const TEMPORARY_PATH_CAPACITY: usize = 256;
pub const TEMPORARY_CLEANUP_RETRIES: u8 = 3;

#[derive(Clone, Copy)]
pub struct TemporaryFileEntry<Identity: Copy> {
    pub active: bool,
    pub owner_pid: u64,
    pub path: [u8; TEMPORARY_PATH_CAPACITY],
    pub path_length: usize,
    pub identity: Option<Identity>,
    pub cleanup_retries: u8,
    pub quarantined: bool,
    pub recovery_artifact: bool,
}

impl<Identity: Copy> TemporaryFileEntry<Identity> {
    pub const EMPTY: Self = Self {
        active: false,
        owner_pid: 0,
        path: [0; TEMPORARY_PATH_CAPACITY],
        path_length: 0,
        identity: None,
        cleanup_retries: 0,
        quarantined: false,
        recovery_artifact: false,
    };

    pub fn recovery_artifact(path: &[u8], identity: Option<Identity>) -> Option<Self> {
        if path.is_empty()
            || path.len() >= TEMPORARY_PATH_CAPACITY
            || path[0] != b'/'
            || path.contains(&0)
        {
            return None;
        }
        let mut entry = Self::EMPTY;
        entry.active = true;
        entry.owner_pid = 0;
        entry.path[..path.len()].copy_from_slice(path);
        entry.path_length = path.len();
        entry.identity = identity;
        entry.quarantined = true;
        entry.recovery_artifact = true;
        Some(entry)
    }
}

pub fn find_path<Identity: Copy>(
    entries: &[TemporaryFileEntry<Identity>],
    path: &[u8],
) -> Option<usize> {
    entries.iter().position(|entry| {
        entry.active && entry.path_length == path.len() && &entry.path[..entry.path_length] == path
    })
}

pub fn find_identity<Identity: Copy + PartialEq>(
    entries: &[TemporaryFileEntry<Identity>],
    identity: Identity,
) -> Option<usize> {
    entries
        .iter()
        .position(|entry| entry.active && entry.identity == Some(identity))
}

pub fn reserve_slot<Identity: Copy>(entries: &[TemporaryFileEntry<Identity>]) -> Option<usize> {
    entries.iter().position(|entry| !entry.active)
}

pub fn reserve_slot_except<Identity: Copy>(
    entries: &[TemporaryFileEntry<Identity>],
    excluded: &[usize],
) -> Option<usize> {
    entries
        .iter()
        .enumerate()
        .position(|(index, entry)| !excluded.contains(&index) && !entry.active)
}

#[cfg(test)]
pub fn blocks_file_mutation<Identity: Copy + PartialEq>(
    entries: &[TemporaryFileEntry<Identity>],
    path: &[u8],
    identity: Option<Identity>,
) -> bool {
    find_path(entries, path).is_some()
        || identity.is_some_and(|identity| find_identity(entries, identity).is_some())
}

pub fn allows_open<Identity: Copy + PartialEq>(
    entry: &TemporaryFileEntry<Identity>,
    requester_pid: u64,
    identity_matches: bool,
    write_access: bool,
) -> bool {
    if !entry.active || !identity_matches {
        return false;
    }
    if entry.recovery_artifact {
        return !write_access;
    }
    !entry.quarantined && requester_pid == entry.owner_pid
}

pub fn allows_copy_source<Identity: Copy + PartialEq>(
    entry: &TemporaryFileEntry<Identity>,
    identity_matches: bool,
) -> bool {
    entry.active && entry.recovery_artifact && identity_matches
}

pub fn cleanup_identity_matches<Identity: Copy + PartialEq>(
    expected: Option<Identity>,
    observed: Option<Identity>,
) -> bool {
    matches!((expected, observed), (Some(expected), Some(observed)) if expected == observed)
}

pub fn cleanup_retry_exhausted<Identity: Copy>(
    entry: &mut TemporaryFileEntry<Identity>,
    retry_limit: u8,
) -> bool {
    if !entry.active || entry.recovery_artifact || entry.quarantined {
        return entry.quarantined;
    }
    entry.cleanup_retries = entry.cleanup_retries.saturating_add(1);
    if entry.cleanup_retries >= retry_limit {
        entry.quarantined = true;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_fixed_capacity_and_path_lookup_is_exact() {
        let mut entries = [TemporaryFileEntry::<u64>::EMPTY; 2];
        assert_eq!(reserve_slot(&entries), Some(0));
        entries[0].active = true;
        entries[0].path[..4].copy_from_slice(b"/one");
        entries[0].path_length = 4;
        assert_eq!(find_path(&entries, b"/one"), Some(0));
        assert_eq!(find_path(&entries, b"/ONE"), None);
        assert_eq!(reserve_slot(&entries), Some(1));
        entries[1].active = true;
        assert_eq!(reserve_slot(&entries), None);
        assert_eq!(reserve_slot_except(&entries, &[0]), None);
    }

    #[test]
    fn ordinary_temporary_files_are_owner_only_and_quarantine_is_fail_closed() {
        let mut entry = TemporaryFileEntry::<u64>::EMPTY;
        entry.active = true;
        entry.owner_pid = 42;
        entry.identity = Some(7);
        assert!(allows_open(&entry, 42, true, false));
        assert!(allows_open(&entry, 42, true, true));
        assert!(!allows_open(&entry, 43, true, false));
        assert!(!allows_open(&entry, 42, false, false));
        entry.quarantined = true;
        assert!(!allows_open(&entry, 42, true, false));
    }

    #[test]
    fn kernel_owned_temporary_files_are_not_accessible_to_user_processes() {
        let mut entry = TemporaryFileEntry::<u64>::EMPTY;
        entry.active = true;
        entry.owner_pid = 0;
        entry.identity = Some(7);

        assert!(allows_open(&entry, 0, true, true));
        assert!(!allows_open(&entry, 1, true, false));
        assert!(!allows_open(&entry, 1, true, true));
        assert!(!allows_open(&entry, 0, false, true));
    }

    #[test]
    fn recovery_artifacts_are_disowned_read_only_and_copyable_only_by_identity() {
        let entry = TemporaryFileEntry::recovery_artifact(b"/backup", Some(9)).unwrap();
        assert_eq!(entry.owner_pid, 0);
        assert!(entry.quarantined);
        assert!(entry.recovery_artifact);
        assert!(allows_open(&entry, 42, true, false));
        assert!(allows_open(&entry, 99, true, false));
        assert!(!allows_open(&entry, 42, true, true));
        assert!(!allows_open(&entry, 42, false, false));
        assert!(allows_copy_source(&entry, true));
        assert!(!allows_copy_source(&entry, false));
        assert!(blocks_file_mutation(&[entry], b"/backup", Some(9)));
        assert!(blocks_file_mutation(&[entry], b"/alias", Some(9)));
        assert!(!blocks_file_mutation(&[entry], b"/other", Some(10)));
    }

    #[test]
    fn unresolved_recovery_artifact_cannot_be_opened_or_copied() {
        let entry = TemporaryFileEntry::<u64>::recovery_artifact(b"/uncertain", None).unwrap();
        assert!(!allows_open(&entry, 42, false, false));
        assert!(!allows_copy_source(&entry, false));
        assert!(blocks_file_mutation(&[entry], b"/uncertain", None));
    }

    #[test]
    fn cleanup_requires_the_same_object_identity() {
        assert!(cleanup_identity_matches(Some(7), Some(7)));
        assert!(!cleanup_identity_matches(Some(7), Some(8)));
        assert!(!cleanup_identity_matches(Some(7), None));
        assert!(!cleanup_identity_matches(None, Some(7)));
    }

    #[test]
    fn repeated_cleanup_failure_quarantines_without_discarding_the_entry() {
        let mut entry = TemporaryFileEntry::<u64>::EMPTY;
        entry.active = true;
        entry.owner_pid = 42;
        entry.identity = Some(7);
        assert!(!cleanup_retry_exhausted(&mut entry, 3));
        assert!(!cleanup_retry_exhausted(&mut entry, 3));
        assert!(cleanup_retry_exhausted(&mut entry, 3));
        assert!(entry.active);
        assert!(entry.quarantined);
        assert_eq!(entry.owner_pid, 42);
        assert_eq!(entry.identity, Some(7));
    }
}
