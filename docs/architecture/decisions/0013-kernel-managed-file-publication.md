# ADR 0013: Kernel-managed file publication

- **Status:** accepted
- **Date:** 2026-12-14
- **Depends on:** [ADR 0012 — Process-owned temporary files](0012-process-owned-temporary-files.md)

## Context

A userland sequence of two independent rename calls is not a safe replacement protocol. If the process is terminated after moving the old target aside but before moving the staged file into place, the original target is no longer at its public path. A userland rollback has the same problem: the process can be terminated before it runs.

The VFS must also account for backend operations that return an error after changing on-disk state. The return code alone cannot establish whether a rename or removal took effect.

## Decision

- Expose one kernel-managed publication operation for a closed, registered temporary file and a target in the same parent directory.
- Validate the owner PID, registered temporary-file identity, descriptor closure, target state, open-handle state, path bounds, and same-parent constraint before changing the namespace.
- Execute the namespace transition while holding the VFS namespace lock so other VFS operations cannot observe the intermediate target/backup sequence.
- If the target does not exist, rename the staged file to the target and inspect both paths.
- If the target exists, generate a unique same-directory backup path, move the target to that backup, move the staged file to the target, then remove the backup.
- If the staged-file rename fails while the original is safely held in the backup, attempt rollback. Report NotPublished only after observing the staged file and restored original target at their expected paths.
- Classify every transition from observed path state rather than trusting the backend return code. The shared state machine is in src/vfs_publication.rs.
- Return one of four outcomes:
  - Published: the new target is present and the backup is absent.
  - PublishedWithBackup: the new target is present, but the old target's backup remains or its removal cannot be verified.
  - NotPublished: the original target is preserved (or remains absent) and the staged file remains registered for retry or discard.
  - RecoveryRequired: the observed state is ambiguous or rollback cannot be verified. Preserve candidate paths, disarm automatic deletion of the uncertain staged object, and report the target, staged, and backup paths for manual recovery.
- Do not claim power-loss atomicity. The operation serializes concurrent VFS namespace access and handles process termination during the call, but a device reset, kernel crash, power loss, or storage failure can interrupt the underlying filesystem metadata updates. JFS journaling and FAT32's non-journaled semantics remain backend-specific.

## Verification

- tools/publication-tests exercises the shared state machine with JFS-style stable object identities and FAT32-style directory-entry identity changes.
- Fault injection covers failed-before-mutation renames, errors after a completed rename, duplicate/ambiguous namespace states, failed rollback, unknown path observations, and backup removal failures.
- QEMU userland tests exercise temporary-file owner isolation, alias-path denial on FAT32, explicit discard, process-exit cleanup with an open descriptor, new-file publication, and replacement of an existing target through the line editor.
- The state-machine tests validate namespace outcomes; they do not simulate actual power removal or claim that a multi-operation FAT32 update is crash-atomic.

## Consequences

- Userland no longer implements replacement by renaming the target and staged file independently.
- The kernel is responsible for rollback and for distinguishing safe retry from manual recovery.
- A retained backup is visible to the caller and must not be deleted automatically when the publication result is uncertain.
- The same publication state machine is shared by the JFS and FAT32 VFS backends.

## References

- [ADR 0012 — Process-owned temporary files](0012-process-owned-temporary-files.md)
- src/vfs.rs
- src/vfs_publication.rs
- abi/temporary_file.rs
- userland/src/bin/edit.rs
