# ADR 0013: Process-owned temporary files and VFS publication

- **Status:** accepted
- **Date:** 2026-12-14
- **Depends on:** ADR 0012 — Canonical TTY line editing and history (0012-tty-canonical-line-editing-and-history.md)

## Context

A normal file descriptor close does not remove a file created by the process. That is correct for permanent user data, but it leaves abandoned staging files when an editor process exits before publication. Userland also cannot safely replace an existing target with two independent rename syscalls: process termination or another VFS caller can observe the intermediate state.

JFS and FAT32 have different object-identity and metadata-update semantics. A safe runtime contract must be enforced inside the kernel and must distinguish a completed publication, a verified rollback, and an ambiguous backend state.

## Decision

### Process-owned temporary files

- Add a fixed 16-entry VFS registry. Each record stores the creating monotonic process ID, normalized absolute path, backend-specific file identity, a bounded retry counter, and quarantine state. The path capacity is 256 bytes.
- Temporary creation is an explicit kernel/runtime operation. The scheduler reserves a process descriptor slot; the VFS reserves both a temporary-registry slot and an open-file slot before performing the exclusive backend create. Existing paths are never truncated or adopted.
- The registry entry is published only after the backend has created the new regular file and its identity has been captured. If a registry or descriptor slot is unavailable, creation fails before leaving an unregistered on-disk object.
- Normal OPEN_CREATE remains a permanent-file operation and is never registered for automatic deletion.
- Only the owner process may open a registered temporary file. The VFS checks both the normalized path and backend file identity so aliases such as case-folded FAT32 paths cannot bypass ownership.
- Ordinary copy, rename, unlink, and directory moves that would relocate a registered object are rejected while the registration is active. The dedicated publication operation is the only supported rename-out transition.
- The owner may explicitly discard a registered temporary file. Discard requires a closed handle and exact identity verification before unlinking it.
- Process-exit cleanup runs in the deferred process-context reaper. It occurs after descriptors have been closed and the task is safe to reap on its owner CPU. The VFS verifies that the registered path still resolves to the recorded identity before removal.
- Cleanup makes three bounded attempts. A missing file releases its registry slot; an identity mismatch or repeated storage failure is quarantined rather than risking deletion of a replacement object. Quarantined entries remain visible in the registry and consume capacity until a future recovery mechanism can establish safe ownership.
- A quarantined entry no longer needs its former process task slot; process IDs are monotonic and are not reused.

### Kernel-managed publication

- Expose one publication syscall for a closed registered temporary file and a target in the same parent directory. Userland supplies paths, not an owner PID; the kernel derives the owner from the running process.
- Before changing the namespace, verify temporary registration and ownership, current staged-file identity, staged descriptor closure, same-parent directory identity, target type, and target open-handle state.
- Hold the VFS namespace lock across the complete runtime operation so other VFS callers cannot observe the intermediate backup/target sequence.
- When the target is absent, rename the staged file to the target and classify the outcome from observed namespace state.
- When the target exists, generate a unique same-directory backup path, move the original target to it, move the staged file into the target name, and remove the backup only after the new target has been observed.
- If the staged rename fails while the original is safely held in the backup, attempt rollback. Report NotPublished only after observing the staged file and restored original at their expected paths.
- Backend return codes are advisory when a storage operation may have completed before reporting an error. Reinspect the namespace after each operation; do not blindly repeat a rename or delete an unverified path.
- Return one of four outcomes:
  - Published: the new target is present and the old target backup is absent.
  - PublishedWithBackup: the new target is active, but the old version's backup remains or its removal cannot be verified.
  - NotPublished: the original target is preserved (or remains absent) and the staged file remains registered for retry or explicit discard.
  - RecoveryRequired: the state is ambiguous or rollback cannot be verified. Return the target, staged, and backup candidate paths with observed present/absent/unknown state. Disarm process-exit deletion of every surviving candidate before returning.
- A RecoveryRequired result promotes surviving candidates to retained recovery artifacts. The reaper must not remove them when the editor exits.

### Durability boundary

- The guarantee is runtime namespace serialization plus best-effort rollback for reported failures whose state can be verified.
- The multi-operation replacement is not one persistent transaction. Do not claim power-loss, reset, kernel-panic, or storage-failure atomicity, and do not claim automatic post-reboot reconciliation.
- JFS journaling and FAT32 ordered directory-entry updates remain backend-specific. A separate future storage protocol is required before automatic crash recovery can be promised.

## Alternatives considered

1. **Userland-managed temporary names and two separate rename syscalls.** Rejected because termination and concurrent VFS callers can observe the intermediate namespace state, while userland cannot enforce ownership or identity-safe cleanup.
2. **Delete/truncate the target and write the new bytes in place.** Rejected because a failed write destroys the old contents.
3. **A broad POSIX-style overwrite-existing rename for all paths.** Rejected for this milestone because it changes the general rename contract and does not provide the required temporary ownership, lifecycle cleanup, or recovery outcomes.
4. **A narrow VFS-managed publication operation for registered temporary files.** Selected because it reuses process/VFS ownership, keeps the ABI bounded, and serializes the whole runtime operation without claiming persistent transaction guarantees.

## Consequences

- Permanent files remain permanent unless explicitly unlinked.
- Temporary registry exhaustion is deterministic and fails closed.
- JFS and FAT32 retain their own identity and rename implementation; the VFS and shared publication state machine define the common runtime contract.
- Recovery artifacts can remain after an uncertain operation and require manual inspection. This is preferable to silently deleting a potentially only surviving copy.
- Persistent operation-intent/recovery remains deferred as TD-005.

## Verification

- Host tests exercise the shared publication state machine with JFS-style stable object identities and FAT32-style directory-entry identity changes.
- Fault injection covers failed-before-mutation renames, errors after a completed rename, duplicate/ambiguous namespace states, failed rollback, unknown path observations, and backup-removal failures.
- Fresh-JFS QEMU tests use the bootstrap-installed editor to create a new file, replace an existing file, and verify both contents after reboot.
- FAT32 ring-3 QEMU tests cover owner-only temporary access, explicit discard, process-exit cleanup with an open descriptor, survival of ordinary OPEN_CREATE files after creator exit, new-file publication, existing-target replacement, and editor preservation of CRLF/final-newline content.
- These tests validate runtime outcomes. They do not simulate actual power removal or claim crash-atomic filesystem metadata updates.

## References

- src/vfs.rs
- src/vfs_publication.rs
- src/scheduler.rs
- src/syscall.rs
- abi/temporary_file.rs
- userland/src/bin/edit.rs


### Retained recovery artifacts

A publication that returns `RecoveryRequired`, or a successful publication whose backup cannot be removed, promotes every surviving staged, target, and backup candidate into the retained recovery-artifact set. These entries are not process-owned and are never removed by the process reaper. When their file identity can be established, they remain readable but are opened read-only; path and identity checks prevent ordinary overwrite, rename, unlink, or removal of a containing directory. If identity is unknown, the path remains reserved and cannot be opened until the state can be resolved. This protection is in-memory for the current kernel session only and is not a crash-recovery mechanism.


### Recovery-artifact ownership and manual copying

A candidate promoted to a retained recovery artifact is disowned from the initiating process (`owner_pid = 0`) before that process can exit or its task slot can be reused. It remains readable by any process only while its recorded file identity still matches; writes, rename, unlink, and parent-directory removal remain blocked. A verified recovery artifact may be used as the source of `cp` to a new ordinary destination, but never as a destination. An artifact with unknown identity remains reserved and cannot be opened or copied.

Host policy tests cover owner-independent read-only access, identity mismatch, copy-source eligibility, mutation denial, and disowning. The storage integration tests inject metadata-write and flush failures through the real JFS and FAT32 implementations.
