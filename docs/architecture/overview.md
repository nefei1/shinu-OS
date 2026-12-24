# Shinu architecture overview

This document describes the implementation currently present in main. It is a navigational map of the system, not a promise of planned functionality and not a replacement for the architectural decision records.

## System architecture and boot flow

Shinu targets x86-64 and uses a freestanding Rust no_std kernel. Limine supplies the boot protocol and early loader; it is not part of the Shinu kernel.

Supported development paths:

- **ISO-first:** make run builds the hybrid BIOS/UEFI development and recovery ISO, attaches the persistent QEMU disk, and boots the ISO first under OVMF. This is the primary interactive development path and enables guest UEFI reboot/shutdown.
- **Legacy BIOS compatibility:** make run-bios boots the same hybrid ISO under SeaBIOS. UEFI Runtime Services are absent on this path, so guest reboot/shutdown remain intentionally unsupported.
- **Direct UEFI disk boot:** make run-disk installs the Limine EFI application, kernel, and configuration into the EFI System Partition (ESP) of the configured regular-file QEMU disk image, then starts OVMF with that disk as the only boot medium.

The direct-disk boot chain is UEFI firmware → /EFI/BOOT/BOOTX64.EFI → Limine → /boot/limine/limine.conf → /boot/shinu-kernel. The Limine configuration loads the kernel through boot():/boot/shinu-kernel.

The disk has two distinct roles:

- **ESP:** FAT32 firmware boot storage containing boot artifacts and the host installer's manifest, staging, transaction, and backup state. It is not mounted as /, is not a userland transport, and is not formatted by JFS provisioning.
- **JFS root:** a separate Shinu partition discovered and mounted by the kernel. When no mountable JFS root exists, the explicit first-run provisioning flow can allocate a safe free partition extent.

The normal run target creates a sparse regular-file QEMU disk by default at .local/shinu-qemu-disk.img, with 8 GiB total capacity and a 512 MiB ESP. The remaining disk space is available for JFS root provisioning. Existing images are reused without resizing. The image and writable OVMF variable store are outside build/, so make clean preserves them.

The installer in scripts/qemu_esp.py validates the disk image, GPT, ESP geometry, managed boot-file ownership, file hashes, and persisted transaction state. It uses mtools without mounting the image or requiring root. Updates are staged and read back, prior managed files are retained as recovery copies, and manifest publication follows verification of active files. FAT32 is not journaled: the staged transaction/recovery protocol does not make multi-file publication power-loss atomic.

Direct disk boot is currently supported only for UEFI x86-64 under QEMU/OVMF using the configured regular-file image. CI also boots the hybrid ISO under OVMF with a separate writable data disk. These are emulator boot paths only; physical-disk installation, direct BIOS disk boot, Secure Boot, TPM measured boot, firmware key management, and hardware validation are not provided.

Startup selects one typed outcome for storage discovery, provisioning, userland bootstrap, and user-shell startup. An unavailable device, missing root, invalid partition table, failed JFS/FAT32 mount, incomplete provisioning, fatal bootstrap failure, or invalid/missing user shell returns to the kernel-owned recovery console with a stable `SHINU_RECOVERY_REASON` marker. Existing damaged volumes are not treated as blank disks and are never automatically reformatted. On every normal boot with a mounted JFS root, the kernel refreshes the explicitly managed system files from the bundle embedded in the kernel image that was booted. Each changed file is staged beside its destination, read back and verified, then published through the VFS replacement state machine; the bundle manifest is published last and the completed refresh is durably flushed before startup continues. Only the fixed managed payloads and reserved bootstrap metadata/staging/recovery paths are touched; unrelated files and persistent user data remain on JFS. Edits to managed system files are intentionally replaced by the booted image. FAT32 compatibility roots do not run this bootstrap refresh. See [ADR 0017](decisions/0017-boot-time-system-bundle-refresh.md).

See [ADR 0003](decisions/0003-efi-system-partition-and-jfs-root.md), [ADR 0004](decisions/0004-userland-bootstrap.md), and [ADR 0005](decisions/0005-uefi-disk-boot.md).

## Kernel foundation

### CPU, firmware, and device discovery

- CPUID discovery records CPU vendor/model, physical and linear address widths, and features including APIC, NX, AVX, SMEP/SMAP, and paging capabilities.
- ACPI discovery validates RSDP and SDT checksums, prefers XSDT, locates MADT, and records processor UID/APIC-ID mappings, I/O APICs, ISA overrides, and NMI routing structures.
- PCIe discovery validates ACPI MCFG ECAM ranges, enumerates PCI functions through configured bridges, decodes BAR resources, and inventories conventional and extended capabilities including AER, DSN, ACS, ARI, ATS, SR-IOV, ReBAR, and LTR. Enumeration does not change device configuration.

### CPU tables, exceptions, and interrupts

Each logical CPU installs a private GDT and 64-bit TSS with its own ring-0 stack and dedicated IST stacks for double fault, NMI, machine check, and page fault. The IDT is immutable and shared. Interrupt entry establishes the CPU-local GS base with SWAPGS on user transitions; interrupt nesting and FXSAVE scratch storage are per CPU. The IDT includes the fixed IPI vector used by SMP bring-up, fatal exception diagnostics, page-fault address reporting, and the Local APIC spurious-interrupt vector. NMI and machine-check paths are terminal and do not touch the maskable-IRQ FPU scratch slot.

The preferred interrupt path is xAPIC with a Local APIC periodic timer calibrated to approximately 100 Hz using PIT channel 2 and I/O APIC routing for PS/2 keyboard IRQ1. Local APIC LINT NMI inputs are configured from MADT records. The legacy 8259 PIC/PIT timer and keyboard path remains available as a fallback and can be forced with the shinu.apic=off boot argument. Platforms with I/O APIC NMI Source records currently retain firmware routing and use the PIC/PIT fallback; x2APIC mode is not enabled.

The kernel enables x87/SSE on the BSP and each released AP, and saves/restores x87, MMX, XMM, and MXCSR state with FXSAVE64/FXRSTOR64 using per-CPU IRQ scratch storage. Maskable IRQ entry disables further maskable interrupts; terminal NMI/machine-check handling never overwrites that storage. AVX remains disabled until extended XSAVE state management is implemented.

The kernel clock exposes controller-independent 100 Hz scheduler ticks and a monotonic nanosecond API backed by invariant TSC when available, with PIT-calibrated frequency and a coarse tick fallback.

### Scheduling

The scheduler is fixed-capacity, per-CPU, round-robin, and preemptive. Ring-3 processes are pinned to one scheduler-online CPU for their lifetime; the BSP retains kernel threads, the privileged recovery shell, and device interrupt routing. Each scheduler-online CPU uses its own calibrated Local APIC timer, while only the BSP advances the global 100 Hz clock. Process-context kernel operations remain serialized by the global kernel lock; timer, reschedule, and TLB IPI paths remain non-blocking and lock-free. Cross-CPU address-space invalidation uses generation-tagged TLB shootdowns and quarantines backing resources if a required acknowledgement times out.

[ADR 0007](decisions/0007-smp-user-process-execution.md) records the implemented SMP user-process architecture, its coarse-lock performance trade-off, and the verification requirements. QEMU coverage exercises 1/2/4-CPU scheduling, cross-CPU IPC/pipes/shared-memory revocation, AP startup/timer failures, and isolated AP/TLB fault-injection scenarios.

### UEFI power-transition lifecycle

Guest `reboot` and `poweroff` requests are coordinated by one kernel-owned firmware worker created before scheduler start and pinned to the BSP. The initial interactive user shell receives a one-time, non-inheritable capability; child, pipeline, and background processes cannot request system power. The privileged recovery shell uses the same coordinator through a BSP-only entry path.

The request mailbox carries a generation-tagged requester and action. The requester blocks through the scheduler's power-wait state, releasing the global kernel lock so the BSP worker can run. Before AP rendezvous, the worker closes process-launch and storage-mutation admission, synchronizes the mounted writable root, and verifies the block-device write generation. Writable JFS and FAT32 roots require a successful durability flush; a read-only or absent root may skip the device flush only when no unflushed writes remain.

The worker sends a generation-tagged quiescence request to every online AP. An AP acknowledges only at a safe point: nested interrupt context, ownership or wait on the global kernel lock, and local preemption disable defer acknowledgement. Cancellation uses a separate AP release acknowledgement; an AP that cannot be restored is fatal rather than silently left parked.

Immediately before firmware entry, the worker revalidates BSP identity, interrupt/preemption state, lock release, and exclusive Runtime Services ownership. It then invokes UEFI `ResetSystem`. Once the firmware call is entered, no guest-side timeout is applied; an apparent firmware hang is bounded only by an external emulator/test deadline. An unexpected return is fatal.

The isolated `make power-test-image` build enables fault injection without changing normal kernel/ISO artifacts. QEMU/OVMF coverage exercises direct-disk and hybrid-ISO boots, real QMP guest reset/shutdown events, persistent JFS and FAT32 data, BIOS unsupported-firmware behavior, process authorization, storage failures, AP safe-point deferral, cancellation, and fatal release paths. The complete feature-branch CI matrix remains the acceptance gate. See [ADR 0016](decisions/0016-safe-uefi-power-transition-lifecycle.md) and [TD-006](technical-debt.md).

### Physical memory, heap, and paging

Limine memory-map and HHDM discovery provide the kernel's physical-memory view. The physical allocator manages zero-filled 4 KiB pages over usable regions, supports atomic fresh-page allocation, an address-ordered reclaimed-frame list, contiguous multi-page allocation, validated page release, double-free detection, and allocation/free/reuse verification under QEMU.

The kernel heap is a demand-grown first-fit free-list allocator backed by contiguous page runs. It coalesces adjacent blocks, integrates with Rust GlobalAlloc, uses IRQ-save locking, and returns completely free backing pages to the physical allocator. QEMU coverage exercises Box, growing Vec, alignment, data integrity, reclamation, and reuse.

Virtual memory provides four-level 4 KiB map/translate/unmap operations and user/supervisor permissions. Address spaces own independent roots and CR3 switches during task scheduling. The static ELF64 loader accepts bounded x86-64 ET_EXEC images, maps each PT_LOAD with its own R/W/X permissions, copies file contents, zero-fills BSS, and rejects W+X or overlapping segment pages. The fixed user stack is writable and non-executable.

CPU exceptions are currently fatal to the kernel and halt after reporting vector, error code, and instruction pointer, except where process-level isolation handles a user task fault. Hardware interrupts remain masked until the interrupt-controller subsystem is initialized.

## Storage and filesystems

### Block layer and VirtIO

The failure/ownership guarantees and their concrete regression evidence are maintained in [the reliability model](reliability.md). This matrix distinguishes request failure from device DMA quiescence and records the known limits of allocator, SMP, storage, and provisioning tests.


The block layer exposes a transport-independent 512-byte sector API. The VirtIO PCI driver supports a modern capability/MMIO transport and a transitional legacy I/O-BAR fallback.

The modern path validates common, notify, and device capabilities, negotiates VIRTIO_F_VERSION_1, configures 64-bit split-virtqueue addresses, and derives notification addresses from the advertised multiplier. Both transports share one split queue and can batch up to seven contiguous sectors into one DMA request.

The modern PCI transport uses MSI-X queue-completion interrupts when APIC routing and MSI-X are available; legacy and unsupported configurations retain polling. DMA queue and request pages are currently constrained below 4 GiB. Multi-sector reads/writes, request bounds, and cache flushes (when advertised) are tested against QEMU raw disks in modern-only and legacy-only modes.

A request timeout, invalid completion, or device reset request permanently takes the driver offline. DMA pages are reclaimed only after reset completion is confirmed and are quarantined if reset cannot be confirmed. Read-only devices are detected and writes are rejected. Filesystem metadata/data updates issue a VirtIO cache flush when the device advertises flush support.

### Partition discovery and safe provisioning

MBR/GPT discovery validates partition layouts and keeps existing FAT32 volumes available for compatibility. First-run JFS provisioning is limited to a validated, unallocated partition extent. The user chooses a whole-GiB size or the largest eligible contiguous extent, reviews the exact LBA range, and explicitly confirms before partition-table or filesystem writes.

Existing partitions are treated as occupied regardless of filesystem type. Malformed or degraded tables, read-only devices, disks without an existing partition layout, and layouts without a safe free extent are left unchanged. Only the newly allocated partition is formatted; existing FAT32 volumes are not implicitly reformatted. This is a bounded first-run flow, not a general partition editor or disk-initialization utility.

### VFS and FAT32 compatibility

The VFS dispatches through a filesystem-neutral volume and handle layer. FAT32 remains a compatibility backend with MBR/GPT discovery and validation, VFAT long names, UTF-16 names, 8.3 aliases, mirrored FAT updates, FSInfo handling, and existing file/directory operations.

The current VFS retains 64-file and 64-directory handle limits, process ownership/access tracking, stable object identities, open-handle protection, process-relative paths, CWD safety, and lsof behavior across filesystem backends.

Process-owned temporary files use a fixed 16-entry kernel registry keyed by process ID, normalized path, and backend file identity. Only the owner can open a registered temporary file; identity checks also protect case-folded or otherwise aliased paths and directory operations. On process exit, the scheduler closes the process's descriptors before VFS cleanup removes registered files. Cleanup uses three bounded retries and quarantines an entry if identity or removal cannot be established. Explicit discard is available to the owner.

### JFS (Jidaifs) v1

JFS is Shinu's native, project-specific filesystem format. It is not compatible with IBM JFS. Its v1 format uses 4096-byte logical blocks (eight sectors), little-endian fixed-width fields, CRC32C, redundant primary/backup superblocks, checked partition-relative geometry, 256-byte inodes, separate inode/data allocation bitmaps, and extent-based files.

The inode layout supports four inline extents plus one external extent-tree leaf with up to 168 additional extents (172 total per inode). Multi-level extent trees are not supported. Directories use case-sensitive UTF-8 records and can grow across multiple blocks.

Metadata changes use an ordered redo journal with bounded transactions and crash replay. Newly allocated data is flushed before metadata that exposes it can commit. A clean volume can fall back to read-only when device flush is unavailable; formatting, mutation, and required recovery fail closed without a working flush barrier.

Host-side coverage includes formatting, mounting, journal faults/replay, path lookup, fragmented files, directory growth, resize, mutation, and VFS lifecycle. The on-disk contract and limitations are defined by [ADR 0002](decisions/0002-jfs-filesystem.md).

## Processes and userland

### Ring-3 execution and system calls

User processes run in isolated address spaces at ring 3. The DPL-3 int 0x80 ABI provides process, file, directory, memory, and IPC operations. User buffers and ranges are validated at the syscall boundary; the kernel does not retain user pointers.

The loader accepts bounded static ELF64 ET_EXEC binaries. Each PT_LOAD segment receives its own R/W/X permissions; W+X and overlapping segment pages are rejected. BSS is zero-filled, the stack is writable/NX, and the initial process stack includes arguments, environment terminators, and auxiliary-vector entries used by the runtime.

Process lifecycle calls support spawn(path, path_len, argv, argc), wait(pid, status_ptr), and getpid(). Spawning loads from the mounted root filesystem and copies a bounded argument vector to a fresh 16-byte-aligned stack. PIDs are positive opaque identifiers and are not reused. Only a direct parent may wait for a child; the exit status is returned once and child resources are reaped. Children detach when a parent exits and are automatically reaped when they terminate.

The eight process-owned file/directory/pipe descriptor slots use a bounded process-local table and are exposed as descriptors 3–10. Standard descriptors 0, 1, and 2 provide shared TTY stdin, console stdout, and console stderr.

### Process supervision and console multitasking

The ring-3 shell supports bounded direct-child supervision. An external command followed by an unquoted ampersand starts a background child with stdin-at-EOF and returns the prompt; background output still shares the console and may interleave with shell output. The jobs command takes a non-consuming snapshot of direct children, wait PID collects one child's exit status, wait collects the children present in its initial snapshot, and kill PID publishes an asynchronous termination request. Background pipelines and background built-ins are deliberately unsupported.

The versioned process ABI exposes only direct children to an unprivileged parent. Cancellation is finalized by the child's pinned owner CPU; process-context reaping releases descriptors, mappings, and address-space resources only after the task has been switched away. The privileged recovery shell can inspect the bounded global task table with tasks and request termination of detached user processes with kill PID. This is a Shinu-specific model, not POSIX signals or full job control.

The graphical terminal adds a deliberately narrow SIGINT path: Ctrl+C copies a
non-empty selection; otherwise it signals the shell. The shell consumes SIGINT
at the prompt or forwards it to the foreground child/pipeline. The kernel
coalesces one pending SIGINT per process and makes pipe I/O, child wait, and
sleep interruptible with `-EINTR`; userland consumes the pending signal through
`take_signal()`. There are no process groups, sessions, signal masks,
dispositions, or asynchronous handlers. See
[ADR 0022](decisions/0022-scoped-sigint-delivery.md). See [ADR 0008](decisions/0008-user-process-supervision.md).

### TTY and shell

The TTY provides shared canonical input for the kernel shell and ring-3 programs. Descriptor 0 provides blocking stdin; descriptors 1 and 2 write to the common console. Line editing supports echo, Backspace, Enter, partial reads, empty lines, and a bounded 256-byte line including its newline. A volatile 16-entry command history supports Up/Down navigation and restoration of the unsubmitted draft. The keyboard driver is the event producer; the TTY owns the normal runtime queue consumer and retains the single-reader/cancellation contract.

The kernel shell remains a recovery environment and includes commands for diagnostics, memory/PCI/block information, filesystem inspection and mutation, process execution, uptime, sleep, a global task/process table, privileged user-process termination, and version information.

After a usable root is mounted and the system bundle bootstrap has either succeeded or reported a preserved conflict, the kernel attempts to launch /bin/sh.elf. Fatal bootstrap I/O/write/verification failures bypass userland startup. Missing, invalid, unreadable, or failed user-shell startup returns to the kernel shell. The recovery prompt reports a typed reason and emits `SHINU_RECOVERY_CONSOLE_READY`; QEMU coverage includes oversized, truncated/malformed, and missing user-shell fallbacks. The ring-3 shell provides help, echo, pwd, cd, cat, ls, touch, write, append, truncate, mkdir, rm, rmdir, mv, cp, lsof, clear, sysinfo, status, jobs, wait, kill, and exit. It supports quoted arguments and resolves bare executable names under /bin/<name>.elf. Foreground programs and pipelines are started by path and waited on synchronously; background external commands return the prompt immediately, and their direct-child status is collected with wait. The bundled /bin/edit.elf provides a bounded line-oriented editor with print [START [END]], append TEXT, insert LINE TEXT, delete LINE, save, quit, and quit! commands. It limits files to 64 KiB and 1024 lines, preserves LF/CRLF boundaries and final-newline state, and uses the canonical TTY command-length limit. It is not a full-screen editor.

Each ring-3 process owns a canonical absolute current working directory, inherited by children at spawn time and isolated from later parent/child changes. Relative file opens and executable loading resolve from the calling process's CWD. Path normalization handles repeated separators, ., and .., clamps traversal at root, preserves UTF-8 bytes, and rejects NUL and paths exceeding 255 bytes.

### Userland runtime and bootstrap

The separate userland package builds freestanding Rust no_std ELF binaries and links Rust's alloc crate, but not std. Its startup validates the initial argc/argv/envp layout and reads AT_PAGESZ and AT_ENTRY from the auxiliary vector. It exposes bounded wrappers for process, descriptor, filesystem, heap, mapping, IPC, and shared-memory system calls.

The normal build embeds five validated userland executables (sh.elf, test.elf, capacity.elf, fault.elf, and edit.elf) as immutable kernel inputs. make kernel, make image, and make run build and validate this bundle automatically; a separate target directory isolates QEMU self-test binaries from the normal embedded payload.

After JFS is mounted, the kernel installs the bundle into /bin and supporting system state under /etc and /var/lib/shinu/installer. Files are published through verified staging and rename, and the versioned manifest is written last. Installation is idempotent and non-overwriting: existing files are accepted only when their bytes exactly match the embedded payload. Conflicting user data or incompatible state stops installation without replacing it. The bootstrap does not run on FAT32 compatibility roots. Conflicting user data is never overwritten; a conflict does not by itself prevent an already-installed, valid user shell from starting. Fatal bootstrap filesystem, write, or verification errors select the kernel recovery console. See [ADR 0004](decisions/0004-userland-bootstrap.md).

### Bounded userland heap

Each ring-3 process owns a private, append-only heap arena and one Rust global allocator. The heap starts empty and grows in contiguous 4 KiB pages through syscall 29, heap_extend(page_count).

- Each process is limited to 8 MiB of mapped heap pages; all processes share a 32 MiB physical-page quota.
- Heap pages are user-readable, writable, and non-executable. Every process uses the same virtual heap range in its independent address space.
- Heap pages share a system-wide 64 MiB dynamic-user-page quota with anonymous mappings and shared-memory backing frames.
- The allocator uses an in-band first-fit free list, splits suitable blocks, coalesces adjacent freed blocks, and requests a minimum four-page growth chunk.
- Freed allocations are reused inside the process. The initial implementation does not shrink the mapped heap; frames are returned when the process exits.
- Children start with an empty heap. Allocation alignment above 4 KiB is rejected.

### Process-relative filesystem access

Each ring-3 process owns a canonical CWD. Syscalls 10 (chdir) and 11 (getcwd) provide bounded directory navigation; relative file opens and executable loading resolve from the caller's CWD. Bare ls lists the current directory. The kernel and user shells share the same underlying mounted filesystem but retain their respective command/runtime boundaries.

## IPC and memory sharing

### Bounded process IPC

Ring-3 processes exchange short messages through PID-addressed kernel mailboxes with receiver-controlled sender authorization.

- Each live user process owns a fixed FIFO mailbox with 16 slots.
- Messages carry a kernel-derived sender PID and 1–64 payload bytes.
- Mailboxes use default deny: knowing a target PID is not sufficient to send.
- A receiver calls ipc_allow(sender_pid) to authorize a live process and ipc_deny(sender_pid) to revoke future sends. Authorization is one-way.
- Each receiver stores at most seven authorized sender PIDs in a fixed-size kernel-owned list.
- A newly spawned child is automatically authorized to send to its direct parent; the parent is not automatically authorized to send to the child.
- ipc_send is non-blocking. A full authorized mailbox returns -EAGAIN without overwriting messages. ipc_receive blocks by default; non-blocking receive reports an empty mailbox.
- A too-small receive buffer returns -EMSGSIZE without consuming the oldest message.
- Revocation prevents new enqueues but does not remove already queued messages. Process termination removes its PID from live permission lists before task-slot reuse.
- The syscall boundary validates complete user ranges and copies payloads; the kernel never retains user pointers.

PIDs remain process identifiers rather than unforgeable capabilities. The receiver-owned allowlist provides mailbox access control within the pinned per-CPU scheduler model; it is not a complete process security model or general capability framework.

### Shared-memory objects

Processes can create bounded, zero-initialized shared-memory objects and explicitly grant process-local handles to other live processes. The recipient receives its opaque handle token through IPC and maps the object at a kernel-selected address.

- At most eight objects exist globally; each process has at most eight handles.
- One object is limited to 16 MiB and all shared objects together are limited to 32 MiB. Shared backing pages also count against the common 64 MiB dynamic-user-page quota.
- Shared mappings are user-accessible and non-executable. READ-only grants map pages without write permission; READ | WRITE grants permit writes.
- The kernel chooses a 2 MiB-aligned virtual range inside the reserved 128 MiB shared-memory arena. Applications never supply virtual or physical addresses.
- shm_unmap removes a mapping but retains its handle; shm_close unmaps and releases the handle; a GRANT holder can shm_revoke other process-local handles for the object, including existing mappings.
- Handles are process-local and are not inherited by children. Frames remain owned by the shared object until its last handle is released and every mapping is removed.
- Shared memory does not synchronize concurrent access. Applications must use IPC for ownership handoff; no futexes or shared-memory locks are provided. Cross-CPU revocation performs a TLB shootdown before frame reuse and quarantines the object if an acknowledgement is missing.

The bounded kernel metadata includes eight object records, each reserving 4096 64-bit frame references (256 KiB total), plus task-local handle tables. Each task also reserves 16 anonymous-mapping descriptors and 1024 optional page-owner slots. Address spaces retain a fixed 256-entry intermediate page-table ownership bound; page-table frames are allocated only as mappings require them.

### Private anonymous mappings

Ring-3 processes can reserve bounded private anonymous mappings through vm_map(length, flags) and release them through vm_unmap(base, length).

- Each process has a 1 GiB lower-half virtual arena placed after the heap and separated from adjacent regions by unmapped guard space. ELF loading rejects the arena and both guards as reserved ranges.
- A mapping is eagerly backed by zero-filled 4 KiB pages. READ is required; WRITE is optional. Every page is user-accessible and non-executable.
- Each process may own at most 16 mappings and 4 MiB of anonymous backing pages; the system-wide anonymous-page ceiling is 16 MiB.
- Anonymous pages, heap pages, and shared-object frames are charged once against a common 64 MiB dynamic-user-page quota, with category ceilings enforced separately.
- The kernel selects the first fitting contiguous virtual range. Successful unmaps release the complete descriptor only; interior, partial, stale, and mismatched-size unmaps are rejected. Released holes are eligible for first-fit reuse.
- Failed mapping transactions remove installed PTEs before returning frames. If rollback or frame release fails, the descriptor and remaining owners are quarantined; frames remain charged and the task slot cannot be reused until cleanup succeeds.
- Children start with independent empty anonymous-mapping metadata and physical backing. Termination drops the address space before returning owned frames.

Both interfaces reject invalid flags, overflowing or invalid ranges, and descriptor mismatches. Neither system call accepts user pointers. ABI types are in abi/user_mapping.rs and abi/shared_memory.rs.

### Pipes and shell pipelines

The kernel provides bounded per-process pipes and shell pipeline support through the process-local descriptor model. Pipe handles participate in the same descriptor ownership and lifecycle rules as files and directories. The shell supports up to four foreground stages. The parent closes each pipe endpoint as soon as the corresponding child has retained it, and the scheduler closes a child's inherited pipe endpoints on process exit before the child is reaped. If path resolution, pipe creation, or a later spawn fails, the shell closes the remaining parent endpoints and waits for every child already started. Non-zero intermediate-stage exits are reported to stderr; the final stage's exact exit status remains the pipeline result even if another child wait fails. Built-ins and background pipelines are rejected. QEMU coverage exercises two-, three-, and four-stage pipelines, transfers larger than the pipe buffer, early consumer exit/EPIPE, independent intermediate/final stage statuses, and a later-stage spawn failure followed by a successful command.

### Kernel-managed temporary-file publication

The editor creates a registered process-owned temporary sibling, writes and closes it, then calls the kernel publication operation. The VFS performs the namespace transition under its lock and returns one of four outcomes: published, published with a retained backup, not published with the original preserved, or recovery required with candidate paths retained. The shared state machine is host-tested with JFS-style stable identities and FAT32-style directory-entry identity changes plus injected rename, removal, and lookup failures. VFS identity checks prevent case-folded or aliased paths from bypassing temporary ownership. Fresh-JFS QEMU coverage exercises editor creation and replacement through the normal bootstrap-installed bundle; FAT32 ring-3 QEMU coverage exercises exact-owner denial, explicit discard, process-exit cleanup with an open descriptor, survival of ordinary permanent CREATE files after creator exit, new-file publication, existing-target replacement, and CRLF/final-newline preservation. This protects against process termination during the publication call but is not power-loss atomic; see ADR 0012 and ADR 0013.

## Graphics and input

### Framebuffer console

The graphics foundation owns an off-screen 32-bit RGB surface with bounded pixel/rectangle drawing and dirty-region presentation using the bootloader-reported pitch. The text console is its first client. The backbuffer is allocated after heap initialization. Serial output remains available when video is unsupported or unavailable.

This is a kernel rendering foundation, not a desktop, window system, compositor, or userland graphics API.

### Keyboard and pointer input

The keyboard driver receives PS/2 set-1 scancodes through IRQ1 using I/O APIC routing in xAPIC mode, with a PIC fallback. It translates basic US ASCII and publishes normalized key events containing press/release state, repeat information, modifier flags, and an optional character.

A shared i8042 transport owns controller I/O and bounded device-command waits. The optional auxiliary PS/2 channel publishes standard three-byte, three-button mouse packets as relative pointer events. Pointer coordinates are maintained independently of framebuffer drawing and are clamped once a display size is known.

Keyboard and pointer events use separate fixed-capacity single-producer/single-consumer queues. Queue overflow drops the newest event and increments a diagnostic counter. Queue operations in process context briefly mask local interrupts and restore the caller's prior IF state; IRQ producers never block or allocate. The TTY adapter preserves its byte-oriented read contract, line editing, echo, and single-reader behavior. It maintains a bounded 16-entry command history with Up/Down navigation and restoration of the unsubmitted draft. History is shared by the kernel and user shells while the kernel remains running. Terminal backspace crosses wrapped rows correctly.

DESK-02 adds a userland input service over the normalized device stream. Its versioned ABI exposes ordered keyboard/pointer events, modifier and key state, process-level focus, and bounded overflow snapshots. The desktop server owns the global input focus during a graphical session and routes events to the focused window client. The kernel recovery TTY remains independent.

The implementation is intentionally limited to the legacy i8042-compatible controller, translated set-1 keyboard input, and standard three-byte PS/2 mouse packets. USB HID, touch, wheel/extra buttons, hot-plug recovery, and additional physical device families remain deferred.

### Userland window server and graphical terminal

DESK-03 adds a userland desktop server above the DESK-01 display API. The kernel remains the only physical scanout owner; the server receives no GOP pointer or framebuffer mapping. It owns window policy, z-order, hit-testing, decorations, focus, pointer capture, software cursor, clipboard brokerage, and composition into bounded DESK-01 surfaces. Output is tiled only within the existing per-surface, per-process, and system quotas; unsupported display dimensions fail startup and preserve the recovery console.

A single session-scoped display-service capability restricts display-surface operations to the designated server while the graphical session is active. The server supervises its GUI session tree, and its termination revokes display ownership and requests cleanup of its descendants. Ordinary process parent-exit behavior remains unchanged.

The versioned window IPC ABI uses fixed 64-byte messages. Applications exchange control messages through bounded IPC and share pixel buffers through read-only grants. A frame is accepted only for its live process/window identity and current buffer generation; the client waits for the matching frame acknowledgement before mutating the submitted buffer. Window titles are UTF-8 and capped at 64 bytes; sequence-tagged 30-byte title chunks are validated and applied atomically. Window creation, resize, close, and resource release are bounded and generation-tagged. The initial limits are four application windows, 4 MiB per window, and 16 MiB of session pixel storage.

The server uses a scheduler-backed wait-any operation for input, IPC, and child lifecycle notifications. It coalesces pointer motion when a client is slow and uses state snapshots to recover from mailbox overflow without blocking the compositor. The terminal client also waits on window IPC, child completion, and nonblocking shell-pipe readiness.

terminal.elf is a separate window client. It launches sh.elf with bounded stdin/stdout/stderr pipes and does not read the kernel TTY. It provides UTF-8 editing, English (US) and Russian (ЙЦУКЕН) layouts, Shift/Caps Lock handling, a visible layout indicator, Latin/Cyrillic bitmap glyphs, a bounded ANSI/VT subset, and at least 2,000 lines of scrollback. The logical terminal row count and scrollback viewport follow successful window resizes. Selection and clipboard transfer are session-scoped and bounded to 1 MiB. Single-line paste inserts without submitting; multi-line paste displays a content preview and requires an explicit decision.

From the user shell, run the desktop command to start the graphical session. The initial desktop milestone does not add automatic graphical login or a full desktop shell; the kernel recovery console and serial diagnostics remain the fallback.

The QEMU test harness contains framebuffer-capture assertions for simultaneous independent windows, focus/stacking, movement, resizing, cursor and context-menu rendering, terminal layout and clipboard flows, multi-line paste review, application exit, and console restoration. Final acceptance remains subject to the complete required CI matrix.

## Build and QEMU workflows

The supported build environment is Linux or WSL2 with Ubuntu. Host requirements include build-essential, clang, lld, curl, Git, Make, Python 3, mtools, NASM, OVMF, QEMU x86 system emulation, and xorriso. The Rust toolchain is pinned to nightly-2026-06-07; the userland build requires rust-src for -Z build-std.

| Target | Behavior |
| --- | --- |
| make kernel | Builds and validates the normal userland bundle before building the kernel. |
| make image | Builds the kernel and Limine, then creates the hybrid boot ISO. |
| make qemu-disk | Creates the configured regular-file GPT disk image if absent. |
| make install-disk | Installs/updates boot artifacts in the ESP of the configured QEMU image. |
| make run | Builds the ISO, creates/reuses the data image, and boots ISO-first. |
| make run-disk | Installs boot artifacts and boots the disk directly through OVMF, without an ISO. |
| make userland-test | Builds the separate QEMU self-test userland bundle. |
| make power-test-image | Builds an isolated UEFI power-transition test image with `smp-test-hooks`; normal kernel and ISO artifacts are unchanged. |
| make clean | Removes build/ and target/; preserves .local/. |

Disk, firmware, and emulator topology are controlled by Make variables: QEMU_DISK_IMAGE, QEMU_DISK_SIZE_GIB, QEMU_ESP_SIZE_MIB, QEMU, QEMU_MEMORY, QEMU_CPUS, OVMF_CODE, OVMF_VARS_TEMPLATE, and OVMF_VARS_IMAGE. QEMU_CPUS defaults to 1; CI exercises 1-, 2-, and 4-CPU boots. Size variables affect only a newly created disk. The writable OVMF variable store is initialized from its template only when absent and persists across make clean.

The direct-disk installer refuses symlink/non-regular disk images and validates GPT and FAT32 before modifying the ESP. Never point QEMU_DISK_IMAGE at a physical disk or host block device. Removing the configured image manually deletes its JFS data.

## Current limitations and deferred capabilities

- Shinu is experimental and not suitable as a daily-use operating system.
- SMP user-mode execution is supported on scheduler-online xAPIC CPUs with pinned tasks and serialized process-context kernel operations. The BSP retains device IRQ routing and the privileged recovery shell. Cross-core TLB shootdown and quarantine-on-timeout are implemented; PCID and task migration remain deferred.
- Direct disk boot is UEFI x86-64 under QEMU/OVMF only. Physical disks, BIOS direct-disk boot, Secure Boot, TPM measured boot, and real-hardware validation are unsupported.
- Guest-initiated reboot and shutdown are implemented in the UEFI power-transition feature path. The BSP-pinned worker owns the only `ResetSystem` call; a non-inheritable capability limits user requests to the initial interactive shell, and process/storage admission is closed before bounded flush and generation-tagged AP quiescence. Recoverable failures release acknowledged APs and reopen admission; an AP restoration failure or unexpected firmware return is fatal. The QEMU/OVMF suite uses QMP guest `RESET` and `SHUTDOWN` events, with direct-disk and hybrid-ISO coverage at 1/2/4 vCPUs. Fault-injection coverage is isolated behind `smp-test-hooks` and `make power-test-image`. [TD-006](technical-debt.md) remains open until the complete feature-branch CI matrix passes. See [ADR 0016](decisions/0016-safe-uefi-power-transition-lifecycle.md).
- Bootlane is designed but not implemented. It is one minimal cross-platform product: a portable Windows GUI executable distributed separately from the Shinu ISO, and a preinstalled native Shinu GUI application exposed through the desktop application launcher. The Shinu GUI depends on the desktop shell and GUI toolkit (DESK-04/DESK-05); the complete feature also depends on the safe shutdown and console release foundations (CON-03/CON-05). The shared UEFI Runtime Services and BootNext contracts are recorded in [ADR 0009](decisions/0009-uefi-runtime-services-after-limine-handoff.md), [ADR 0010](decisions/0010-shinu-switch-boot-entry-and-application-contract.md), and [ADR 0011](decisions/0011-bootlane-cross-platform-product.md).
- The ESP installer is intentionally restricted to the configured regular-file QEMU image. It uses staged files and recovery copies but cannot promise power-loss-atomic multi-file updates on FAT32.
- The JFS v1 extent tree is limited to a single external leaf. Multi-level trees, multi-volume namespaces, links, compression, encryption, and online resizing are not implemented.
- AVX remains disabled until extended XSAVE state management is implemented; x2APIC is not enabled.
- Input hardware support is currently i8042-compatible PS/2 keyboard and basic three-byte mouse packets. DESK-02 adds the userland input-event service and focus-aware routing; USB HID, touch, wheel/extra buttons, hot-plug recovery, and additional physical device families remain deferred.
- DESK-03's window server, compositor, session capability, shared-buffer protocol, and graphical terminal are implemented on the window-system-compositor feature branch. Final acceptance and the complete CI matrix remain pending; do not treat code presence or an earlier partial CI run as a pass. DESK-01's kernel-owned display coordinator and versioned surface API are recorded in [ADR 0018](decisions/0018-kernel-owned-display-composition.md), while the DESK-02 input contract is recorded in [ADR 0019](decisions/0019-userland-input-event-service.md).

## Architecture decision records

- [ADR 0001: Bounded private anonymous user mappings](decisions/0001-bounded-anonymous-user-mappings.md)
- [ADR 0002: JFS v1 filesystem](decisions/0002-jfs-filesystem.md)
- [ADR 0003: EFI System Partition and JFS root](decisions/0003-efi-system-partition-and-jfs-root.md)
- [ADR 0004: Built-in userland bundle and first-boot JFS installation](decisions/0004-userland-bootstrap.md)
- [ADR 0005: UEFI disk boot](decisions/0005-uefi-disk-boot.md)
- [ADR 0006: SMP processor bring-up](decisions/0006-smp-processor-bring-up.md)
- [ADR 0007: SMP user-process execution](decisions/0007-smp-user-process-execution.md)
- [ADR 0008: User-process supervision and console multitasking](decisions/0008-user-process-supervision.md)
- [ADR 0009: UEFI Runtime Services after Limine handoff](decisions/0009-uefi-runtime-services-after-limine-handoff.md)
- [ADR 0010: Shinu Switch boot-entry and application contract (superseded for product identity and frontend by ADR 0011)](decisions/0010-shinu-switch-boot-entry-and-application-contract.md)
- [ADR 0011: Bootlane cross-platform product and delivery](decisions/0011-bootlane-cross-platform-product.md)
- [ADR 0012: Canonical TTY line editing and history](decisions/0012-tty-canonical-line-editing-and-history.md)
- [ADR 0013: Process-owned temporary files and VFS publication](decisions/0013-process-owned-temporary-files-and-vfs-publication.md)
- [ADR 0014: Gated guest reset and shutdown](decisions/0014-gated-guest-reset-and-shutdown.md)
- [ADR 0016: Safe UEFI power-transition lifecycle](decisions/0016-safe-uefi-power-transition-lifecycle.md)
- [ADR 0018: Kernel-owned display composition and synchronous surface commits](decisions/0018-kernel-owned-display-composition.md)
- [ADR 0019: Userland input event service and process focus (proposed)](decisions/0019-userland-input-event-service.md)
- [ADR 0020: Userland window server and desktop session (proposed)](decisions/0020-userland-window-server-and-desktop-session.md)
- [Technical debt register](technical-debt.md)


TTY queue overflow remains bounded and non-blocking in interrupt context. The producer only increments the queue's dropped-event count; the next process-context TTY dequeue emits the `SHINU_TTY_EVENT_QUEUE_OVERFLOW` serial diagnostic once for the newly observed count.

Publication recovery artifacts are disowned from the initiating PID, remain read-only, and can be copied to a new ordinary path for manual recovery. Their registry protection is volatile and does not provide crash recovery across reboot.
