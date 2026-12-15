# Offline QEMU disk backup and restore

This procedure applies only to the project's regular-file QEMU disk image. It is not a physical-disk installation or recovery procedure.

## Files and consistency boundary

The defaults in the Makefile are:

- Disk image: `.local/shinu-qemu-disk.img`. This raw image contains the EFI System Partition and the JFS data partition; it is the primary backup object.
- Writable OVMF variable store: `.local/shinu-ovmf-vars.fd`. This file is separate from the disk image and is an optional companion when the exact firmware/NVRAM test state matters.
- OVMF CODE is read-only firmware and is not part of the writable guest state.

If `QEMU_DISK_IMAGE` or `OVMF_VARS_IMAGE` is overridden, use the actual configured paths instead of these defaults.

**The QEMU process must be fully stopped before copying or restoring either file.** Guest-initiated poweroff is currently disabled (ADR 0014), so stopping QEMU from the host is an abrupt stop, not a clean guest shutdown. Confirm the QEMU process is gone before copying. The JFS journal may need replay on the next boot. Copying an image while QEMU has it open is not a consistent backup and can capture partially updated filesystem metadata.

Never point QEMU at a physical block device, host disk, removable drive, symlink, or any file containing data you do not intend to use as a disposable Shinu test disk.

## Create and verify a backup

Run from the repository root on Linux or WSL2. Adjust `DISK` and `VARS` if you use custom Makefile settings.

```bash
set -eu

DISK=.local/shinu-qemu-disk.img
VARS=.local/shinu-ovmf-vars.fd
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
BACKUP="$HOME/shinu-os-backups/$STAMP"

test -f "$DISK" && test ! -L "$DISK"
mkdir -p "$(dirname "$BACKUP")"
test ! -e "$BACKUP" && test ! -L "$BACKUP"
mkdir "$BACKUP"
cp --reflink=auto -- "$DISK" "$BACKUP/shinu-qemu-disk.img"

if test -e "$VARS" || test -L "$VARS"; then
    test -f "$VARS" && test ! -L "$VARS"
    cp --reflink=auto -- "$VARS" "$BACKUP/shinu-ovmf-vars.fd"
fi

stat -c '%s %n' "$BACKUP/shinu-qemu-disk.img"
sha256sum "$BACKUP/shinu-qemu-disk.img" > "$BACKUP/SHA256SUMS"
if test -f "$BACKUP/shinu-ovmf-vars.fd"; then
    stat -c '%s %n' "$BACKUP/shinu-ovmf-vars.fd"
    sha256sum "$BACKUP/shinu-ovmf-vars.fd" >> "$BACKUP/SHA256SUMS"
fi
(cd "$BACKUP" && sha256sum -c SHA256SUMS)
```

The backup directory must be outside the active `.local/` image path. Record the reported byte sizes and SHA-256 hashes with the backup. Verify a later copy with:

```bash
cd "$BACKUP"
sha256sum -c SHA256SUMS
```

The hash check proves that the backup bytes match the copied files. It does not prove that a live guest was quiescent or that JFS metadata is logically consistent.

## Restore through a separate working copy

Do not overwrite the only backup or copy directly over the active image. Stop QEMU first, then verify the source backup and preserve the current active image.

```bash
set -eu

DISK=.local/shinu-qemu-disk.img
BACKUP="$HOME/shinu-os-backups/REPLACE_WITH_BACKUP_TIMESTAMP"
SOURCE="$BACKUP/shinu-qemu-disk.img"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
PRESERVED="$DISK.pre-restore-$STAMP"
WORK="$DISK.restore-$STAMP"

test -f "$SOURCE" && test ! -L "$SOURCE"
test -f "$DISK" && test ! -L "$DISK"
test ! -e "$PRESERVED" && test ! -L "$PRESERVED"
test ! -e "$WORK" && test ! -L "$WORK"
(cd "$BACKUP" && sha256sum -c SHA256SUMS)

cp --reflink=auto -- "$DISK" "$PRESERVED"
test -f "$PRESERVED" && test ! -L "$PRESERVED"
cmp --silent -- "$DISK" "$PRESERVED"

cp --reflink=auto -- "$SOURCE" "$WORK"
test -f "$WORK" && test ! -L "$WORK"

test "$(stat -c %s "$SOURCE")" = "$(stat -c %s "$WORK")"
cmp --silent -- "$SOURCE" "$WORK"
python3 scripts/qemu_disk.py --path "$WORK"

# WORK is in the same directory/filesystem as DISK; rename publishes the
# already-verified working copy without copying over an open guest image.
mv -- "$WORK" "$DISK"
```

`scripts/qemu_disk.py` validates the regular-file image and its MBR/GPT structure. It does not certify JFS contents or promise crash recovery. When filesystem state is uncertain, keep the original and diagnose a separate working copy; do not repeatedly boot the only copy if boot-time journal replay or other recovery metadata may be modified.

If restoring the optional OVMF VARS companion, preserve the current writable VARS file first, copy the backup to a separate same-directory working file, verify its hash and size, and only then rename it into the configured `OVMF_VARS_IMAGE` path. The next `qemu_uefi.py` launch also checks that the writable VARS file is a regular file with the expected size for the selected OVMF template. The disk image and VARS file are separate files and cannot be replaced as one atomic transaction.

## Limitations

- A backup is made only after the guest is stopped. It is not a live snapshot.
- The raw disk image is the authoritative copy of ESP and JFS data. OVMF VARS is optional firmware state, not a substitute for the disk image.
- `make clean` preserves `.local/`; it is not a backup, restore, integrity check, or recovery mechanism.
- An image backup does not make writes from a running guest power-loss atomic. It does not replace a persistent intent/recovery protocol for compound file publication or other storage transactions (see TD-005).
- This workflow is for QEMU regular files only. It must never be used with physical disks, host block devices, or removable media.
