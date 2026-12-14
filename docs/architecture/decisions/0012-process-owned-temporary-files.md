# ADR 0012: Process-owned temporary files

- **Status:** accepted
- **Date:** 2026-12-14

## Context

The interactive line editor needs to replace an existing file without exposing a half-written target. Closing a file descriptor on process exit is not sufficient: the filesystem object created for staging survives descriptor closure. A process can also be terminated while it is between writing the staged file and publishing it.

The VFS supports both JFS and FAT32, so temporary-file ownership and cleanup must not depend on one backend's path or inode representation.

## Decision

- The kernel owns a fixed registry of 16 temporary-file records. Registration is bounded and does not allocate memory.
- A record contains the creating PID, normalized path, backend-neutral file identity, and bounded cleanup state.
- The kernel registers the record as part of temporary-file creation. A process cannot claim an arbitrary pre-existing file as its temporary file.
- Only the owning process may open a registered temporary file. The VFS also checks backend file identity so case-folded or otherwise aliased paths cannot bypass ownership on FAT32.
- Registered temporary objects cannot be renamed, unlinked, copied over, or moved indirectly by renaming a containing directory while the registration is active.
- The owner may explicitly discard its staged file. Successful discard removes the file and releases the registry slot.
- On process termination, the scheduler closes the process's file descriptors before asking the VFS to clean its registered temporary files.
- Cleanup verifies that the current path still resolves to the registered identity. Missing files release the slot; identity mismatches are quarantined rather than deleting an unrelated replacement.
- Cleanup makes three bounded attempts. Entries that cannot be safely removed remain quarantined and are not silently forgotten or reused.
- Temporary-file cleanup is a process-lifecycle guarantee, not a crash-recovery guarantee. A kernel panic, reset, power loss, or storage failure can leave an unregistered-on-reboot staging file behind; no boot-time scavenger is promised by this ADR.

## Consequences

- Descriptor closure and file-object cleanup are separate responsibilities. Process teardown must close descriptors first so the VFS can safely remove the registered file.
- The registry has a hard capacity of 16 concurrent staged files. Creation fails closed when the registry is full.
- Backend identity is part of the ownership contract; path-string equality alone is insufficient.
- Quarantined entries intentionally consume registry capacity until a future recovery mechanism can establish safe ownership.
- The ABI exposes create, discard, and publication operations without requiring userland to manipulate kernel registry metadata.

## References

- [ADR 0013 — Kernel-managed file publication](0013-kernel-managed-file-publication.md)
- src/vfs.rs
- src/scheduler.rs
- abi/temporary_file.rs
