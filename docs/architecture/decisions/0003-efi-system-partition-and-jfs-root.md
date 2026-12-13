# EFI System Partition and native JFS root

- **Status:** accepted
- **Date:** 2026-12-13

## Context

A GPT disk may contain an EFI System Partition (ESP) formatted with FAT32 alongside Shinu's native JFS root. Both can contain valid filesystem metadata, but they serve different system roles. UEFI firmware uses the ESP as a firmware-readable FAT filesystem from which EFI applications are loaded. It is not a general-purpose root volume for the running kernel.

## Decision

- Keep the ESP identified by the standard GPT EFI System Partition type GUID.
- Never return a GPT ESP from FAT32 root discovery, even when its FAT32 BPB and filesystem are valid.
- Continue discovering GPT Basic Data FAT32 partitions and existing MBR FAT32 partitions as compatibility roots.
- Discover and mount JFS before considering a FAT32 compatibility root.
- Treat the ESP as occupied partition metadata during inventory and provisioning. Never reinterpret it as free space, reformat it, or mount it as /.
- Keep disk-based bootloader installation and copying EFI applications onto the ESP outside this decision; development continues to boot the ISO.

## Consequences

A disk containing only an ESP can enter the explicit JFS first-run provisioning flow without accidentally mounting the ESP as /. Future installation work may populate the ESP with the Shinu EFI loader and boot configuration while keeping JFS as the root filesystem. Cross-OS shared-data partitions and additional VFS mount points remain separate decisions.
