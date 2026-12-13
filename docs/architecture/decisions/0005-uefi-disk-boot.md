# ADR 0005: UEFI disk boot through the EFI System Partition

- **Status:** accepted
- **Date:** 2026-12-13

## Context

Shinu's persistent QEMU disk already uses GPT with a dedicated FAT32 EFI System Partition (ESP) and a separate JFS root partition. The kernel supports the Limine boot protocol, and the Limine distribution used by the project supplies an x86-64 UEFI application. The development workflow previously booted the kernel from a hybrid ISO while attaching the persistent disk only as a data device.

The system now needs to boot independently from that persistent disk without changing the JFS format, root-mount contract, or existing ISO recovery workflow.

## Decision

- Install Limine's x86-64 EFI application at the standard fallback path /EFI/BOOT/BOOTX64.EFI on the Shinu ESP.
- Store the Limine configuration at /boot/limine/limine.conf and the kernel at /boot/shinu-kernel. The configuration resolves the kernel through boot():/boot/shinu-kernel.
- Keep the ESP as a firmware boot volume only. It is not mounted as / and does not transport userland files.
- Keep JFS as the separate persistent root partition. The kernel continues to discover, provision, and mount JFS using the existing JFS v1 contract.
- Support direct disk boot through UEFI x86-64 only. BIOS disk boot, Secure Boot, physical-disk installation, and firmware key management are not part of this milestone.
- Retain the hybrid ISO as the development and recovery boot path. make run remains ISO-first; make run-disk installs/updates the ESP and boots the persistent disk without an ISO.
- Manage boot artifacts only in the configured regular-file QEMU image. The host installer validates GPT and FAT32 geometry, accesses the ESP with mtools, stages and reads back boot files, records hashes in a versioned manifest, and retains the previous managed artifacts during updates.
- Treat FAT32 as non-journaled storage. The installer uses a transaction record and recoverable staged/backup files, but does not claim that a multi-file update is power-loss atomic.

## Update and recovery behavior

The installer owns only the exact Shinu boot paths and its manifest, staging, transaction, and backup paths. Unknown files at active boot paths cause a conflict rather than an overwrite. Unmarked files at the reserved staging paths are also conflicts; a valid staging ownership marker names the exact temporary files that may be completed or discarded. Existing managed files must match the manifest before an update is allowed. New files are staged and read back before publication; the configuration is published after the loader and kernel, and the manifest is written only after active files pass read-back hash verification. The transaction record and staging marker allow interrupted staging, backup, publication, and manifest updates to be resumed or safely discarded while the previous active files remain verifiable.

The writable OVMF variable store is separate from the packaged read-only VARS template. It is initialized only when the configured writable file does not exist and is preserved across make clean. The standard UEFI fallback path is authoritative for boot-file discovery; an NVRAM boot entry is not required.

## Consequences

- A fresh GPT disk can boot Shinu directly from its ESP, then use the existing explicit first-run flow to create JFS in unallocated space.
- Subsequent boots load the kernel from the ESP and mount the existing JFS root without repeating provisioning.
- The ESP/JFS boundary from ADR 0003 remains intact. This decision supersedes ADR 0003's earlier statement that direct disk boot is out of scope; it does not supersede its filesystem-role and root-discovery constraints.
- The JFS v1 on-disk format and mount contract from ADR 0002 are unchanged.
- The normal userland bootstrap from ADR 0004 remains embedded in the kernel and installs its files on JFS, never on the ESP.
- The installer is intentionally limited to the configured QEMU image and is not a general-purpose OS or physical-disk installer.