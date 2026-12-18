# ADR 0017: Refresh the embedded system bundle on every JFS-root boot

- **Status:** accepted
- **Date:** 2026-12-18
- **Supersedes:** [ADR 0004](0004-userland-bootstrap.md)

## Context

ADR 0004 introduced a kernel-embedded userland bundle and installed it on first boot. Its non-overwriting policy deliberately preserved any existing file whose bytes differed from the embedded payload. That policy prevented accidental replacement of user data, but it also meant that a persistent JFS root could keep running an old or locally modified shell after the machine booted a newer kernel image. In particular, booting a new ISO did not refresh the userland already stored on the persistent root.

The running kernel already contains the validated normal userland artifacts. The kernel can therefore identify the exact bundle belonging to the boot image without reading the ISO, accessing the ESP, or introducing a network update mechanism.

## Decision

For every normal boot with a mounted JFS root, the kernel treats the explicitly enumerated embedded system bundle as authoritative for its managed destination paths. Dedicated VFS self-test boots continue to bypass normal bootstrap.

The managed bundle currently consists of:

- /etc/os-release
- /bin/sh.elf
- /bin/test.elf
- /bin/capacity.elf
- /bin/fault.elf
- /bin/edit.elf

The boot-time refresh follows these rules:

1. Validate the bundle payload lengths and the existing destination/staging path types before making changes.
2. Compare each managed destination byte-for-byte with the embedded payload. Leave identical files untouched.
3. For each missing or different managed file, create or reopen a reserved staging file in the same directory as its destination, write the complete payload, read it back, and verify it byte-for-byte.
4. Publish the verified staging file through the VFS publication state machine. Existing destinations are moved to a unique recovery backup before the new file is published; the publication state machine attempts to restore the old destination if the new file cannot be published. If rollback cannot be verified, the boot fails closed and retains the surviving recovery artifacts.
5. Publish the versioned bundle manifest last, after all managed payload files have been verified and published; then complete a bounded VFS/device durability flush before reporting success.
6. Complete bootstrap before launching the user shell. A fatal filesystem, verification, or publication error returns to the kernel recovery console.

The refresh runs only for a mounted JFS root. FAT32 compatibility roots retain their existing behavior.

The ownership boundary is explicit: files listed in the embedded bundle are system-owned and may be replaced on every boot, including locally modified copies. The bootstrap never enumerates or recursively rewrites /bin, /etc, /var, or any other directory; it touches only the fixed managed paths and their reserved staging/recovery siblings. The reserved bootstrap metadata files are /var/lib/shinu/installer/manifest and /var/lib/shinu/installer/manifest.stage. Other user-created files outside those fixed payload, metadata, staging, and recovery paths—including persistent data such as /var/lib/shinu/persist—are preserved.

The booted kernel image is the source of truth. Booting an older kernel image intentionally restores that image's older managed userland payload. This mechanism does not update the kernel, firmware boot files, or any other image artifact, and it does not download updates from a network.

## Alternatives considered

1. **Keep first-boot-only, non-overwriting installation:** rejected because persistent roots remain stale when the user boots a newer image.
2. **Overwrite managed files in place:** rejected because truncating a destination before the new payload is verified can destroy the last working copy after a write failure or interruption.
3. **Copy all files from the ISO or ESP at runtime:** rejected because the kernel has no ISO9660 reader or ESP-to-JFS system-file transport contract, and the booted kernel already contains the validated bundle.
4. **Replace only the bundle manifest:** rejected because a manifest update without replacing the actual binaries would falsely claim that the root matches the booted image.
5. **Stage beside each destination and use VFS publication:** selected because it reuses the existing identity-checked rename/rollback state machine and keeps publication within the same filesystem directory.

## Consequences

- A persistent JFS root converges to the userland embedded in the kernel image on every successful boot.
- The bundle is updated one file at a time, not as one all-or-nothing multi-file transaction. Every boot compares every managed file independently, so a later boot repairs any partial refresh left by an interrupted boot.
- Locally modified files at managed system paths are intentionally overwritten. Users must keep personal data outside the managed bundle paths.
- Byte-identical files are not rewritten, so ordinary boots avoid unnecessary filesystem mutations.
- A changed bundle is not reported as successfully installed until its manifest and payload writes pass the bounded durability flush.
- A failure before publication leaves the previous destination intact. A failed or ambiguous publication enters the established recovery path and retains candidates rather than silently discarding them.
- The kernel image remains larger by the size of the embedded userland artifacts; no new boot protocol or filesystem format is introduced.
- FAT32 compatibility roots and network-based updates remain outside this decision.
