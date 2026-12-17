# Shinu OS

Shinu is an experimental, independent operating system for **x86-64**, built around a freestanding Rust kernel. It is not a Linux distribution or a BSD derivative.

The project is under active kernel and userland development. It can boot through a hybrid ISO and directly from a persistent UEFI QEMU disk image. It is not a daily-use OS, and direct-disk installation to physical hardware is not supported.

## What works today

- A no_std Rust kernel with CPU, ACPI, PCI, interrupt, exception, memory-management, and preemptive per-CPU scheduling for pinned ring-3 processes. Process-context kernel entry is serialized by an IRQ-aware global lock.
- Limine-based xAPIC secondary-processor bring-up with per-CPU interrupt contexts and fixed-IPI verification; scheduler-online APs execute ring-3 processes, while device IRQ routing, the privileged recovery shell, and UEFI power transitions remain BSP-owned.
- Isolated ring-3 ELF64 processes, a TTY, a user shell, and a small freestanding Rust userland.
- Bounded background process supervision: command &, jobs, wait [PID], and direct-child kill PID; the privileged recovery shell can inspect and terminate detached user processes.
- A filesystem-neutral VFS with native JFS v1 storage and FAT32 compatibility.
- Bounded process IPC, shared-memory objects, anonymous mappings, and pipes; remote TLB shootdown and quarantine-on-timeout protect shared backing frames.
- QEMU coverage includes opt-in AP late-entry and remote TLB acknowledgement fault-injection scenarios; the test hooks are absent from normal kernel builds.
- A framebuffer text console and basic PS/2 keyboard and pointer input, including a bounded 16-entry Up/Down command history with draft restoration.
- A small interactive shell with clear and sysinfo commands, plus a bounded line-oriented /bin/edit.elf editor.
- Process-owned temporary files with exit cleanup and a kernel-managed publication/rollback operation used by the editor.
- ISO-first boot and direct UEFI boot from the configured QEMU disk image, with persistent JFS data.
- Guest `reboot` and `poweroff` through a BSP-pinned UEFI Runtime Services worker, non-inheritable shell capability, bounded storage flush, and generation-tagged AP quiescence/release. The complete QEMU/OVMF acceptance matrix is pending CI verification on this feature branch.

The [architecture overview](docs/architecture/overview.md) describes the current implementation and its limitations. Long-lived design decisions are recorded in the [ADRs](docs/architecture/decisions/).

## Requirements

The supported development environment is **Linux or WSL2 with Ubuntu**. Install the host tools:

~~~bash
sudo apt update
sudo apt install -y build-essential clang curl git lld llvm make mtools nasm ovmf python3 qemu-system-x86 xorriso
~~~

Install Rust with rustup. The repository pins the nightly toolchain in rust-toolchain.toml; the userland build also requires rust-src:

~~~bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup component add rust-src --toolchain nightly-2026-06-07
~~~

Restart the shell after installing rustup, then clone the repository:

~~~bash
git clone https://github.com/nefei1/shinu-OS.git
cd shinu-OS
~~~

## Quick start: ISO boot

~~~bash
make run
~~~

This builds the normal userland bundle, kernel, and hybrid boot ISO, then starts QEMU with the ISO selected as the first boot device. A persistent sparse raw disk image is attached as the writable storage device. By default it is an 8 GiB image at .local/shinu-qemu-disk.img with a 512 MiB FAT32 EFI System Partition; the remaining space is available for JFS root provisioning.

On the first boot, Shinu displays the proposed JFS partition range and asks for explicit confirmation before creating the root volume. After provisioning, the JFS filesystem and installed userland persist across subsequent runs. make clean removes build outputs but preserves .local/.

The first build downloads the SHA-256-pinned Limine v12.11.3 source archive and builds it under tools/limine-12.11.3/; this generated directory is not committed. The UEFI build requires clang and lld.

## Direct UEFI boot from the QEMU disk

~~~bash
make run-disk
~~~

make install-disk builds the normal userland and kernel, validates the configured regular-file disk image and its FAT32 ESP, then installs the Limine EFI application, kernel, and configuration into the ESP. make run-disk starts OVMF with that disk as the only boot medium; it does not attach an ISO.

The ESP contains firmware boot files only. Shinu's kernel provisions and mounts the separate JFS root partition; the installer does not format or modify JFS. This workflow is currently verified with QEMU/OVMF and a regular-file disk image. It is **not** a physical-disk installer.

## UEFI guest reboot and shutdown

The user shell exposes `reboot` and `poweroff`; the privileged recovery shell uses the same BSP worker through a separate kernel entry path. Requests are refused when another user process is active, storage durability cannot be proven, firmware is unavailable, or AP quiescence cannot be safely completed. Every preparation and result-handoff phase has a monotonic deadline. Once the worker publishes `FIRMWARE_ENTERED`, the guest applies no timeout to `ResetSystem`; an apparent firmware hang is bounded by the external QEMU test deadline. A recoverable failure restores acknowledged APs and reopens admission; an AP restoration failure, a pre-firmware result deadline expiry, or an unexpected return from `ResetSystem` is fatal.

Build the isolated test image with fault-injection hooks (normal kernel and ISO artifacts are unchanged):

```bash
make power-test-image
```

The CI QEMU/OVMF test matrix validates guest-originated QMP `RESET` and `SHUTDOWN` events, persistent JFS and FAT32-root data, child/background/pipeline authorization, consistent user/recovery-shell errors, storage and worker deadlines, and stale-IPI cancellation. AP cancellation/fatal-release paths run at 2 and 4 vCPUs; AP lock-held and nested-interrupt safe-point deferral run at 4 vCPUs. Separate SeaBIOS boots at 1, 2, and 4 vCPUs verify that both shells reject `reboot` and `poweroff` as unsupported while remaining usable.

## Disk and firmware configuration

| Variable | Default | Purpose |
| --- | --- | --- |
| QEMU_DISK_IMAGE | .local/shinu-qemu-disk.img | Persistent regular-file QEMU disk image |
| QEMU_DISK_SIZE_GIB | 8 | Size used only when creating a new image |
| QEMU_ESP_SIZE_MIB | 512 | ESP size used only when creating a new image |
| QEMU | qemu-system-x86_64 | QEMU executable |
| QEMU_MEMORY | 512M | Guest memory |
| OVMF_CODE | auto-discovered | OVMF read-only firmware image |
| OVMF_VARS_TEMPLATE | auto-discovered | Matching OVMF variable-store template |
| OVMF_VARS_IMAGE | .local/shinu-ovmf-vars.fd | Persistent writable OVMF variable store |

For example, create and run a separate development image:

~~~bash
make run QEMU_DISK_IMAGE=.local/dev-disk.img QEMU_DISK_SIZE_GIB=12 QEMU_ESP_SIZE_MIB=512
~~~

The size variables do not resize an existing image. Stop QEMU before removing an image. Deleting the configured image permanently deletes its JFS volume and all data stored on it. The writable OVMF variable store is initialized only when absent and is preserved by make clean.

**Never set QEMU_DISK_IMAGE to a physical disk, host block device, removable drive, or other device containing data.** The installer is designed only for the project's regular-file QEMU image.

## Offline QEMU disk backup and restore

The primary backup is the raw disk image `.local/shinu-qemu-disk.img`; it contains both the EFI System Partition and JFS data. The writable OVMF variable store `.local/shinu-ovmf-vars.fd` is a separate, optional companion. If the Makefile paths are overridden, use the configured paths instead.

Use the guest `poweroff` command and wait for QEMU's guest `SHUTDOWN`/stopped state before copying either file; then terminate the stopped QEMU host process as cleanup. If the guest reports an unsupported transition or a fatal AP-release condition, do not treat host termination as a clean shutdown. Never copy a live image. Store backups outside `.local/`, reject symlinks, and record byte sizes and SHA-256 hashes. `make clean` preserving `.local/` is not a backup, restore, or integrity check:

```bash
set -eu
DISK=.local/shinu-qemu-disk.img
VARS=.local/shinu-ovmf-vars.fd
BACKUP="$HOME/shinu-os-backups/$(date -u +%Y%m%dT%H%M%SZ)"
test -f "$DISK" && test ! -L "$DISK"
mkdir -p "$(dirname "$BACKUP")"
test ! -e "$BACKUP" && test ! -L "$BACKUP"
mkdir "$BACKUP"
cp --reflink=auto -- "$DISK" "$BACKUP/shinu-qemu-disk.img"
stat -c '%s %n' "$BACKUP/shinu-qemu-disk.img"
sha256sum "$BACKUP/shinu-qemu-disk.img" > "$BACKUP/SHA256SUMS"
if test -e "$VARS" || test -L "$VARS"; then
    test -f "$VARS" && test ! -L "$VARS"
    cp --reflink=auto -- "$VARS" "$BACKUP/shinu-ovmf-vars.fd"
    stat -c '%s %n' "$BACKUP/shinu-ovmf-vars.fd"
    sha256sum "$BACKUP/shinu-ovmf-vars.fd" >> "$BACKUP/SHA256SUMS"
fi
(cd "$BACKUP" && sha256sum -c SHA256SUMS)
```

For restore, preserve the current image, copy the backup to a separate same-directory working file, validate its hash/size and MBR/GPT metadata, and only then rename the working copy over the configured image. Keep the preserved copy until a separate QEMU boot and filesystem inspection succeed:

```bash
set -eu
DISK=.local/shinu-qemu-disk.img
BACKUP="$HOME/shinu-os-backups/REPLACE_WITH_BACKUP_TIMESTAMP"
SOURCE="$BACKUP/shinu-qemu-disk.img"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
PRESERVED="$DISK.pre-restore-$STAMP"
WORK="$DISK.restore-$STAMP"

test -f "$DISK" && test ! -L "$DISK"
test -f "$SOURCE" && test ! -L "$SOURCE"
test ! -e "$PRESERVED" && test ! -L "$PRESERVED"
test ! -e "$WORK" && test ! -L "$WORK"
(cd "$BACKUP" && sha256sum -c SHA256SUMS)
cp --reflink=auto -- "$DISK" "$PRESERVED"
cp --reflink=auto -- "$SOURCE" "$WORK"
cmp --silent -- "$DISK" "$PRESERVED"
cmp --silent -- "$SOURCE" "$WORK"
python3 scripts/qemu_disk.py --path "$WORK"
mv -- "$WORK" "$DISK"
```

Restore the OVMF VARS companion separately using the same preserve/copy/verify/rename discipline. The complete commands and limitations are in [the QEMU backup/restore procedure](docs/qemu-disk-recovery.md). This is only for QEMU regular files, never physical or host block devices.

## Reboot and shutdown availability

The `reboot` and `poweroff` built-ins use a BSP-pinned firmware worker and the validated UEFI `ResetSystem` entry point. User requests are capability-checked, serialized against process creation and VFS mutation, gated on bounded storage flush, and followed by a generation-tagged AP quiescence rendezvous. Writable JFS and FAT32 roots require a durability flush; read-only or absent roots skip it only when no unflushed writes remain. A recoverable failure restores acknowledged APs and reopens admission; an AP restoration failure or an unexpected return from firmware is fatal. QEMU/OVMF tests observe guest `RESET` and `SHUTDOWN` QMP events on direct-disk and hybrid-ISO boots at 1/2/4 vCPUs. Separate SeaBIOS boots at 1/2/4 vCPUs verify that both shells reject power commands as unsupported while remaining usable. Fault injection is built separately with `make power-test-image`; it does not alter the normal kernel/ISO artifacts. See [ADR 0016](docs/architecture/decisions/0016-safe-uefi-power-transition-lifecycle.md).

## Shell process supervision

The userland shell keeps foreground commands and foreground pipelines synchronous. Foreground pipelines support up to four external stages. A non-zero intermediate-stage exit is reported on stderr, while the final stage's exact exit status remains the pipeline result; launch and wait failures are reported separately. Append one unquoted ampersand to a single external command to start it in the background:

    program &
    jobs
    wait 123
    kill 456

jobs lists direct children without consuming completed statuses. wait PID collects one direct child's exit status; wait collects the children present in its initial snapshot. kill PID requests asynchronous termination and does not promise that the process has already stopped. Background children receive EOF on stdin so they cannot consume interactive shell input. Their stdout/stderr remain attached to the shared console and may interleave with the prompt.

This is a bounded Shinu-specific parent/child model, not POSIX signals or complete job control. Background pipelines and background built-ins are not supported. The privileged recovery shell's tasks and kill PID commands can inspect and terminate detached user processes. See [ADR 0008](docs/architecture/decisions/0008-user-process-supervision.md).

## Interactive console and editor

The shell provides clear and sysinfo. The TTY keeps a bounded 16-command history; Up/Down navigate it and restore the draft line when moving past the newest entry. Backspace works across wrapped terminal rows.

edit PATH starts the built-in line editor. It is intentionally line-oriented rather than a full-screen editor:

| Command | Action |
| --- | --- |
| print [START [END]] | Print numbered lines, using a 1-based inclusive range |
| append TEXT | Append one line |
| insert LINE TEXT | Insert one line before the 1-based line |
| delete LINE | Delete one line |
| save | Save the document |
| quit | Quit only when unchanged |
| quit! | Discard unsaved in-memory changes and quit |
| help | Show command help |

The editor preserves existing LF/CRLF line endings and the final-newline state when inserting or appending lines. The canonical command line limits each command; documents are bounded to 64 KiB and 1024 lines.

Saving writes a registered process-owned temporary sibling, closes it, and asks the kernel to publish it. The VFS verifies namespace state, restores the original file when publication fails safely, and preserves candidate paths when recovery is uncertain. This protects against process termination during the operation, but it does not promise power-loss or whole-system-crash atomicity. See ADR 0012 and ADR 0013.

## Documentation

- [Architecture overview](docs/architecture/overview.md) — current boot flow, kernel, storage, userland, IPC, graphics, and limitations.
- [ADR 0001: Bounded private anonymous user mappings](docs/architecture/decisions/0001-bounded-anonymous-user-mappings.md)
- [ADR 0002: JFS v1 filesystem](docs/architecture/decisions/0002-jfs-filesystem.md)
- [ADR 0003: EFI System Partition and JFS root](docs/architecture/decisions/0003-efi-system-partition-and-jfs-root.md)
- [ADR 0004: Built-in userland and first-boot installation](docs/architecture/decisions/0004-userland-bootstrap.md)
- [ADR 0005: UEFI disk boot](docs/architecture/decisions/0005-uefi-disk-boot.md)
- [ADR 0006: SMP processor bring-up](docs/architecture/decisions/0006-smp-processor-bring-up.md)
- [ADR 0007: SMP user-process execution](docs/architecture/decisions/0007-smp-user-process-execution.md)
- [ADR 0008: User-process supervision and console multitasking](docs/architecture/decisions/0008-user-process-supervision.md)
- [ADR 0012: Canonical TTY line editing and history](docs/architecture/decisions/0012-tty-canonical-line-editing-and-history.md)
- [ADR 0013: Process-owned temporary files and VFS publication](docs/architecture/decisions/0013-process-owned-temporary-files-and-vfs-publication.md)
- [ADR 0014: Gated guest reset and shutdown](docs/architecture/decisions/0014-gated-guest-reset-and-shutdown.md)
- [ADR 0016: Safe UEFI power-transition lifecycle](docs/architecture/decisions/0016-safe-uefi-power-transition-lifecycle.md)
- [QEMU disk backup and restore](docs/qemu-disk-recovery.md)
- [Technical debt register](docs/architecture/technical-debt.md)


### File publication recovery

The editor saves through a kernel-owned staged file and a single VFS publication operation. If the VFS cannot determine a safe final state, surviving staged, target, and backup candidates are retained as read-only recovery artifacts for the current kernel session. They are disowned from the process that initiated publication and can be inspected with `cat` or copied to a new path with `cp`. Ordinary writes, renames, unlinks, and removal of their parent directories are blocked. The registry is volatile: it does not provide automatic recovery after a reboot or power loss.


The `status` built-in reports the preceding command's internal result. The existing no-argument `exit` behavior is unchanged.
