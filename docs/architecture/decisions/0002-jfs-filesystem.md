# ADR 0002: JFS v1 native filesystem format

- **Status:** accepted
- **Date:** 2026-12-12

## Context

Shinu currently uses a FAT32-specific VFS and formats newly provisioned root partitions as FAT32. FAT32 remains valuable for interoperability, but it does not provide the native on-disk semantics or crash-consistency model desired for the operating system.

The filesystem must operate over the existing 512-byte sector `BlockDevice`  interface, remain bounded for a small freestanding kernel, and preserve existing FAT32 volumes without conversion or implicit formatting.

## Decision

Introduce **JFS (Jidaifs)** as a Shinu-specific, versioned filesystem. The name JFS is a project label only; this format is incompatible with IBM's Journaled File System.

JFS v1 uses:
- 4096-byte logical filesystem blocks, eight 512-byte sectors each.
- Little-endian fixed-width on-disk fields and CRC32C checksums.
- Independently checksummed primary and backup superblocks with validated, partition-relative geometry.
- Separate inode and data-block allocation bitmaps, fixed 256-byte inode records, and a data region.
- Stable inode numbers with generation counters, UTF-8 case-sensitive directory names, and extent-based file mapping.
- A bounded metadata redo journal with a maximum of 32 metadata after-images. A committed transaction is replayable and idempotent.
- Data-before-metadata ordering: newly allocated file data is flushed before metadata that exposes it can commit.
- Read-only fallback for a clean volume when device flush is unavailable; formatting, mutation, and required recovery fail closed without a working flush barrier.

FAT32 remains a separate compatibility backend with its existing lookup and identity semantics. The VFS selects the backend; the filesystem owns its disk format and allocation rules. The v1 root hierarchy uses slash-separated paths and conventional directories, without promising full POSIX compatibility.

The formatter may operate only on a newly allocated, validated partition extent. An existing FAT32 or unknown partition is never an implicit formatting target.

## Alternatives considered

- **Keep FAT32 as the native format:** rejected because it retains the FAT-specific limitations and prevents Shinu from defining its own durability contract.
- **Adopt IBM JFS or ext4 on-disk compatibility:** rejected because these formats add compatibility obligations and implementation scope that are unnecessary for this experimental OS.
- **Use copy-on-write throughout:** viable in principle, but a bounded redo journal fits the current single-CPU block layer and provides a direct metadata-atomicity contract without introducing a general tree-rewrite design.
- **Replace FAT32 immediately:** rejected because existing user data and interoperability must remain supported.

## Consequences

- JFS is a new, incompatible format and requires explicit versioning and conservative validation.
- Journal commits depend on real device flush support; failed or uncertain commits quarantine the mounted volume from further writes.
- Transaction memory and metadata changes are bounded. Operations that exceed the transaction limit must reject before persistent mutation.
- V1 uses four inline extents and one external leaf node with up to 168 additional extents (maximum 172 extents per inode); multi-level extent trees are explicitly out of scope. Directory growth uses the same bounded extent mapping. Host and QEMU tests must cover fragmented allocation, tree validation, multi-block iteration, crash replay, and VFS handle lifecycle.
- No multi-volume namespace, SMP filesystem locking, links, compression, encryption, or online resizing is introduced in v1.

## References

- [Linux VFS documentation](https://docs.kernel.org/filesystems/vfs.html)
- [ext4 journaling documentation](https://docs.kernel.org/filesystems/ext4/journal.html)
- [littlefs design](https://github.com/littlefs-project/littlefs/blob/master/DESIGN.md)
- [Linux pathname resolution](https://man7.org/linux/man-pages/man7/path_resolution.7.html)
