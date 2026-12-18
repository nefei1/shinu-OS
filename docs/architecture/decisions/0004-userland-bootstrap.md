# ADR 0004: Built-in userland bundle and first-boot JFS installation

- **Status:** superseded by [ADR 0017](0017-boot-time-system-bundle-refresh.md)
- **Date:** 2026-12-13

## Context

The kernel already supports launching a static ELF64 user shell from /bin/sh.elf, and the separate freestanding userland package builds the shell plus three utility/test executables. A newly provisioned JFS root is empty, however, and the normal image build did not guarantee that the userland artifacts were built or made available to the kernel.

The kernel has no ISO9660 reader or boot-module file-transfer contract. The ESP is deliberately separate from the JFS root and must not become an implicit system-file transport.

## Decision

The normal build embeds the four validated userland ELF artifacts as immutable kernel inputs. The build graph requires normal userland compilation and ELF validation before the kernel is compiled. Normal and QEMU self-test artifacts use separate Cargo target directories; a test-feature build cannot replace the payload embedded by a normal kernel build.

After JFS is mounted, and before the user shell launch boundary, the kernel installs the built-in bundle into the JFS root:

- /bin/sh.elf
- /bin/test.elf
- /bin/capacity.elf
- /bin/fault.elf
- /etc/os-release

The installer creates only the directories required by the current system and installer. Each file is written to a reserved staging path, read back and compared byte-for-byte, then published through the VFS rename operation. The versioned state manifest at /var/lib/shinu/installer/manifest is published last.

Installation is idempotent and non-overwriting. Existing files are accepted only when their bytes exactly match the embedded payload. A different existing file, an incompatible directory entry, an unknown manifest version, or a filesystem error stops installation without replacing user data. Incomplete installer-owned staging files may be recreated and verified on a later boot. The initial implementation does not upgrade or replace modified system binaries.

The bootstrap runs only for a mounted JFS root. FAT32 compatibility roots and systems without a mounted filesystem retain their existing behavior. The privileged kernel shell remains the recovery path whenever bootstrap or user-shell startup fails. QEMU VFS self-test boots retain their dedicated /bin/sh.elf fixture and do not run the normal bootstrap.

The normal QEMU run target explicitly selects the ISO first (-boot order=d) while retaining the persistent VirtIO disk as the writable JFS data device.

## Alternatives considered

1. **Manual copying to JFS:** rejected because a newly provisioned system would not be usable without a separate developer action.
2. **Copying files into the ISO root:** rejected because the kernel has no ISO9660 access path.
3. **Adding an initrd or new Limine module protocol:** deferred because the current payload is small and the kernel is rebuilt with each development image; a new boot-data ABI would add unnecessary lifecycle and validation surface.
4. **Embedding validated artifacts and seeding JFS:** selected because it works with the current boot flow, keeps persistent files on JFS, and avoids making the ESP or FAT32 a system bundle transport.

## Consequences

- The kernel image grows by the size of the four userland executables. The normal build fails if any artifact is missing or fails ELF validation.
- Userland is available on the same boot that creates JFS; no manual copy or extra reboot is required.
- Modified system files are preserved and reported as conflicts. A future upgrade mechanism must separately define file ownership, user modification policy, and rollback.
- The kernel shell remains available as a recovery environment.
