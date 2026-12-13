# Shinu OS

Shinu is an experimental operating system built from its own kernel. It is not a Linux distribution or a BSD derivative.

The initial target is **x86_64**. The project is currently at the kernel bring-up stage; it is not suitable for daily use.

## Current foundation

- **Kernel:** freestanding Rust (`no_std`).
- **Low-level code:** x86_64 inline and global assembly.
- **Boot protocol:** Limine using the existing x86-64 boot protocol.
- **Boot media:** hybrid BIOS/UEFI development and recovery ISO, plus direct UEFI x86-64 boot from the persistent GPT disk.
- **Diagnostics:** COM1 serial output, suitable for QEMU and hardware debugging.
- **Framebuffer graphics:** kernel-owned off-screen 32-bit RGB surface with bounded pixel/rectangle drawing, dirty-region presentation using the bootloader-reported pitch, and a text console rendered as its first client. The backbuffer is allocated after heap initialization; serial output remains available when video is unsupported or unavailable. This is a kernel rendering foundation, not a desktop, window system, compositor, or userland graphics API.
- **Interactive shell:** canonical TTY-driven command prompt with `help`, `clear`, `info`, `memory`, `pci`, `block`, `cat <path>`, `exec <path>`, `touch <path>`, `write <path> <text>`, `append <path> <text>`, `truncate <path> <size>`, `mv <source> <destination>`, `cp <source> <destination>`, `mkdir`, `rm`, `rmdir`, `uptime`, `sleep <ms>`, `tasks`, and `version`.
- **CPU discovery:** CPUID vendor/model, physical/linear address widths, and feature flags including APIC, NX, AVX, SMEP/SMAP, and paging capabilities.
- **PCIe discovery:** validates ACPI MCFG ECAM ranges, enumerates PCI functions through configured bridges, decodes BAR resources, and inventories conventional plus extended PCI capabilities (AER, DSN, ACS, ARI, ATS, SR-IOV, ReBAR, LTR) without changing device configuration.
- **Block storage:** a transport-independent 512-byte sector API with modern VirtIO PCI capability/MMIO transport and a transitional legacy I/O-BAR fallback. The modern path validates common/notify/device capabilities, negotiates `VIRTIO_F_VERSION_1`, configures 64-bit split-virtqueue addresses, and derives notification addresses from the advertised multiplier. Both paths share one split queue and batch up to seven contiguous sectors into one DMA request. The modern PCI transport uses MSI-X queue-completion interrupts when APIC routing and MSI-X are available; legacy and unsupported configurations retain polling. DMA queue and request pages are currently constrained below 4 GiB; multi-sector reads/writes, request bounds, and cache flushes (when advertised) are tested against QEMU raw disks in modern-only and legacy-only modes. A request timeout, invalid completion, or device reset request permanently takes the driver offline; DMA pages are reclaimed only after reset completion is confirmed, and are deliberately quarantined if reset cannot be confirmed. Read-only devices are detected and writes are rejected. Filesystem metadata/data updates issue a VirtIO cache flush when the device advertises flush support.
- **VFS and FAT32 compatibility:** MBR/GPT FAT32 discovery and validation remain available for existing volumes. VFAT long names, UTF-16 names, 8.3 aliases, mirrored FAT updates, FSInfo handling, and the existing file/directory operations remain supported. The VFS now dispatches through a filesystem-neutral volume and handle layer, retaining the 64-file/64-directory handle limits, process ownership/access tracking, stable object identities, open-handle protection, process-relative paths, CWD safety, and `lsof` behavior across filesystem backends.
- **JFS (Jidaifs) v1:** New root partitions use a dedicated MBR/GPT partition type and a versioned 4 KiB block format. The implementation includes redundant CRC32C superblocks, checked volume geometry, 256-byte inodes, four inline extents plus one external extent-tree leaf (up to 168 additional extents per inode), case-sensitive UTF-8 directory records with multi-block growth, an ordered metadata redo journal with crash replay, path lookup, file reads/writes/resizing, file/directory creation, rename/removal, inode-generation reuse protection, and FAT32-independent VFS dispatch. The extent tree is deliberately bounded to one leaf node in v1; multi-level trees are not supported. Host-side format, mount, journal-fault, path, fragmented-file, directory-growth, resize, and mutation tests cover the implemented storage layer.
- **ACPI discovery:** validates RSDP and SDT checksums, prefers XSDT, locates MADT, and records processor UID/APIC-ID mappings, all discovered I/O APICs, ISA overrides, and NMI routing structures.
- **Interrupt controllers:** xAPIC Local APIC timer calibrated to 100 Hz using PIT channel 2, plus I/O APIC routing for PS/2 keyboard IRQ1; Local APIC LINT NMI inputs are configured from MADT records. The legacy 8259 PIC/PIT timer and keyboard path remains available as a fallback and can be forced with the `shinu.apic=off` boot argument. Platforms with I/O APIC NMI Source records currently retain firmware routing and use the PIC/PIT fallback; x2APIC mode is not enabled yet.
- **CPU tables:** a private GDT and loaded 64-bit TSS with a ring-0 stack and dedicated IST stacks for double fault, NMI, machine check, and page fault.
- **Exception handling:** a 64-bit IDT with stubs for CPU exception vectors 0–31, fatal exception diagnostics, page-fault address reporting, and the Local APIC spurious-interrupt vector.
- **FPU/SIMD context:** enables x87/SSE and saves/restores x87, MMX, XMM, and MXCSR state with FXSAVE64/FXRSTOR64 on IRQ entry/return. AVX is disabled until extended XSAVE state management is implemented.
- **Timer interrupts:** calibrated Local APIC periodic timer at approximately 100 Hz in xAPIC mode; PIT channel 0 remains the PIC/PIT fallback source.
- **Kernel clock:** controller-independent 100 Hz scheduler ticks plus a monotonic nanosecond API backed by invariant TSC when available, with PIT-calibrated frequency and a coarse tick fallback.
- **Kernel threads:** fixed-capacity, single-CPU round-robin preemptive scheduler driven by the 100 Hz timer, with runtime thread creation, automatic termination, blocking wait/join, generation-safe slot reuse, dedicated static stacks, tick-based sleep/wakeup, and per-thread x87/SSE state.
- **Keyboard:** PS/2 set-1 scancode input over IRQ1 through the I/O APIC in xAPIC mode, with PIC fallback, a lock-free single-producer/single-consumer character queue, and basic US ASCII translation. The keyboard driver only captures and translates input; the TTY owns the normal runtime queue consumer.
- **TTY and standard streams:** shared canonical input for the kernel shell and ring-3 programs. Descriptor 0 provides blocking stdin; descriptors 1 and 2 write to the common console; process-owned filesystem file descriptors occupy 3–6. Line editing supports echo, Backspace, Enter, partial reads, empty lines, and a bounded 256-byte line including its newline.
- **Memory map:** Limine memory-map and HHDM discovery.
- **Physical memory:** zero-filled 4 KiB page allocator over usable physical regions, with atomic fresh-page allocation, an address-ordered reclaimed-frame list, contiguous multi-page allocation, validated page release, double-free detection, and QEMU allocation/free/reuse verification.
- **Kernel heap:** demand-grown first-fit free-list allocator backed by contiguous page runs, with adjacent-block coalescing, Rust GlobalAlloc integration, IRQ-save locking, automatic return of completely free backing pages to the physical allocator, and QEMU checks for Box, growing Vec, alignment, data integrity, page reclamation, and reuse.
- **Virtual memory and user mode:** 4-level 4 KiB map/translate/unmap support, user/supervisor permissions, independently owned address-space roots, CR3 switching during task scheduling, and isolated ring-3 execution. The static ELF64 loader accepts bounded x86-64 `ET_EXEC` images, maps each `PT_LOAD` segment with its own R/W/X permissions, copies file contents, zero-fills BSS, and rejects W+X or overlapping segment pages. The fixed user stack is writable/NX. The DPL-3 `int 0x80` ABI provides `exit`, compatibility `write(buffer, length)` to stdout, `open`, descriptor `read`, `close`, and descriptor `write`. Standard descriptors are 0 (TTY stdin), 1 (console stdout), and 2 (console stderr); the eight process-owned file/directory/pipe descriptor slots are exposed as 3–10 and share one bounded process-local table. Syscall #9, `getdents(fd, buffer, length)`, returns complete, 8-byte-aligned UTF-8 directory records in batches of at most 1024 bytes; each open directory has an independent streaming cursor. User buffers are validated before the cursor advances, and read/write lengths remain bounded to 256 bytes. Shell `exec <path>` loads executables from the mounted filesystem. QEMU verifies mapping isolation, page-table reclamation, user-buffer validation, stack NX, ELF text/data permissions, zero-filled BSS, per-process exception isolation, standard-stream behavior, blocking canonical input, line editing, partial/empty/maximum-length reads, descriptor rejection and reuse, a 16-segment sparse ELF spanning distinct PML4 boundaries, and that a blocked TTY reader is not resumed by timer ticks alone while background workers continue to make progress.
- **Process working directories:** Each ring-3 process owns a canonical absolute CWD, inherited by children at spawn time and isolated from later parent/child changes. Syscalls #10 `chdir(path, length)` and #11 `getcwd(buffer, length)` provide bounded directory navigation; relative file opens and executable loading resolve from the calling process's CWD. The user shell provides `cd <path>` and `pwd`, and bare `ls` lists the current directory. Path normalization handles repeated separators, `.` and `..`, clamps traversal at root, preserves UTF-8 bytes, and rejects NUL and paths exceeding 255 bytes.
- **User process lifecycle:** Process syscalls 6–8 provide `spawn(path, path_len, argv, argc)`, `wait(pid, status_ptr)`, and `getpid()`. `spawn` loads a bounded static ELF64 executable from the mounted root filesystem through the VFS, copies a bounded argument vector to a fresh 16-byte-aligned initial stack, and returns a positive opaque PID that is never reused. Each child has an independent address space and fresh descriptors 3–6; standard descriptors 0–2 retain their shared TTY behavior. Only a direct parent may wait for a child; `wait` returns the signed exit status once and reaps the child’s resources. Children are detached when their parent exits and their completion is automatically reaped when they terminate. QEMU verifies multiple arguments including embedded spaces, argv/envp terminators, `AT_PAGESZ`/`AT_ENTRY`, stack alignment, per-process descriptor isolation, invalid user pointers and page-boundary argument scans, missing executables, `getpid`, direct-child-only wait authorization, a child completing before `wait` with its exit status retained, one-shot wait semantics, exit status propagation, PID uniqueness, and stale-PID rejection after task-slot reuse.
- **Initial userland runtime:** separate freestanding Rust `no_std` binaries use the kernel's static ELF64 `ET_EXEC` loader and a dedicated linker script. The startup entry validates the initial `argc`/`argv`/`envp` layout and reads `AT_PAGESZ`/`AT_ENTRY` from the auxiliary vector before entering the program. The runtime exposes bounded wrappers for `exit`, descriptor `write`/`read`, `open`, `close`, `getdents`, `chdir`, `getcwd`, `spawn`, `wait`, `getpid`, `mkdir`, `unlink`, `rmdir`, `rename`, `copy`, `ftruncate`, and `lsof`, plus allocation-free validated directory/open-handle ABI types, `vm_map`, and `vm_unmap`. The userland crate links Rust's `alloc` crate and uses a bounded per-process heap allocator; `std` remains unavailable.
- **User shell:** after mounting the root filesystem, the kernel attempts to start `/bin/sh.elf`. Missing, invalid, oversized, or failed user shells return to the existing kernel shell. The ring-3 shell provides `help`, `echo`, `pwd`, `cd <path>`, `cat`, `ls [path]`, `touch`, `write`, `append`, `truncate`, `mkdir`, `rm`, `rmdir`, `mv`, `cp`, `lsof [path]`, and `exit`. `ls` lists the current directory by default, marks directories with `/`, and prints regular-file sizes. `lsof` distinguishes open files, open directories, and process CWD references; EBUSY failures print the matching PID and reference type. It supports quoted arguments, and resolves bare executable names under `/bin/<name>.elf`. Programs can be started by path and are waited on synchronously; the shell reports their signed exit status.
- **Userland build and bootstrap:** `make kernel`, `make image`, and `make run` build and validate the normal static userland bundle automatically before compiling the kernel. The four validated ELF programs are embedded as immutable kernel build inputs and installed on a JFS root during the same boot that provisions or first encounters that volume. The installer creates `/bin`, `/etc`, and the required Shinu state directories; publishes files through verified staging and rename; never overwrites conflicting existing files; and records its bundle format in `/var/lib/shinu/installer/manifest`. `make userland-test` builds the QEMU self-test binaries in a separate target directory so they cannot contaminate the normal embedded bundle. The QMP shell test exercises first-boot installation, reboot persistence, staging recovery, and conflict preservation.
- **Exception self-test:** a dedicated boot entry raises #UD and checks the normalized exception frame under QEMU.

Limine is not the Shinu kernel. Keeping the early boot path simple lets kernel development start before a Shinu-owned boot manager or loader is designed.

## Native filesystem direction

Shinu's native filesystem is **JFS (Jidaifs)**, a project-specific format that is not compatible with IBM JFS. Its v1 disk format and recovery path are integrated into the VFS and first-run provisioning flow. New root partitions use JFS; existing FAT32 volumes remain supported as a compatibility backend.

## Input subsystem

The kernel normalizes translated set-1 keyboard scan codes into stable key events with press/release state, repeat information, modifier flags, and an optional US-layout character. The full key-event stream is independent of a TTY-specific queue containing only character-producing presses, so navigation and release traffic cannot starve a blocked canonical reader. The TTY adapter preserves its byte-oriented read contract, line editing, echo, and single-reader behavior.

A shared i8042 transport owns controller I/O and bounded device-command waits. The optional auxiliary PS/2 channel publishes standard three-byte, three-button mouse packets as relative pointer events. Pointer coordinates are maintained independently of framebuffer drawing and are clamped once a display size is known. Keyboard and pointer streams use separate fixed-capacity SPSC queues; queue overflow drops the newest event and increments a diagnostic counter. Queue operations in process context briefly mask local interrupts and restore the caller's prior IF state; IRQ producers never block or allocate.

The current input implementation is intentionally limited to the legacy i8042-compatible controller, translated set-1 keyboard input, and standard three-byte PS/2 mouse packets. USB HID, touch, wheel/extra buttons, international layouts, hot-plug recovery, graphical cursor rendering, and userland input APIs are not implemented. Mouse initialization is optional: its absence does not prevent keyboard input or shell startup.

## Build environment

The supported development environment for the first milestone is Linux or WSL2 with Ubuntu.

Install the system tools:

```bash
sudo apt update
sudo apt install -y build-essential git mtools ovmf xorriso qemu-system-x86
```

Install Rust through rustup. The repository pins the required nightly toolchain and target in `rust-toolchain.toml`:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Restart the shell, then build and run:

```bash
make kernel
make image
make run
```

The first build downloads the Limine binary bootloader source into `tools/limine/`. That directory is generated and is not committed.

The normal `make run` workflow also creates and attaches a persistent 8 GiB sparse raw disk at `.local/shinu-qemu-disk.img`. Its GPT contains a 512 MiB FAT32 EFI System Partition; the remaining space is reserved for the interactive JFS first-boot setup. The image is outside `build/`, so `make clean` preserves it. Existing images are reused without resizing or reinitialization. The ISO is selected explicitly as QEMU's first boot device. After JFS is created, the kernel installs the embedded userland bundle and starts the ring-3 shell without a manual copy or reboot.

Direct UEFI disk boot is available separately from the ISO-first workflow:

```bash
make run-disk
```

`make install-disk` builds the normal validated userland bundle and kernel, validates the configured regular-file QEMU disk and its FAT32 ESP, then installs Limine at `/EFI/BOOT/BOOTX64.EFI`, the kernel at `/boot/shinu-kernel`, and the configuration at `/boot/limine/limine.conf`. The installer uses mtools without mounting the image or requiring root, records hashes in an ESP manifest, stages and reads back updates, and retains the previous managed boot files for recovery. It never repartitions the disk or writes to JFS. An unrecognized file at a Shinu-owned boot path is treated as a conflict.

`make run-disk` then starts OVMF with the configured disk as the only boot medium; it does not build or attach an ISO. The default writable OVMF variable store is `.local/shinu-ovmf-vars.fd`. It is initialized from a matching firmware template only when absent and is preserved by `make clean`. Firmware paths can be overridden with `OVMF_CODE` and `OVMF_VARS_TEMPLATE`, and the writable store path with `OVMF_VARS_IMAGE`. Automatic discovery supports matching OVMF CODE/VARS suffixes under common Linux package locations. This milestone supports UEFI x86-64 only; it does not provide direct BIOS disk boot, Secure Boot, or physical-disk installation.

The ISO-first `make run` workflow remains unchanged and is still the recovery/development path. A typical sequence is `make run` for first-run provisioning, followed by `make run-disk` for subsequent ISO-free boots. The same persistent disk and JFS data are reused.

The image path and initial geometry can be overridden when creating a new disk:

```bash
make run QEMU_DISK_IMAGE=.local/dev-disk.img QEMU_DISK_SIZE_GIB=12 QEMU_ESP_SIZE_MIB=512
```

The size variables affect only a disk that does not exist yet. To start over, stop QEMU and manually remove the configured image; this permanently deletes the JFS volume and all files stored in that virtual disk. Never point `QEMU_DISK_IMAGE` at a host block device or physical disk.

On the first normal boot with a newly created disk, Shinu displays the available GPT space and asks for a JFS size. Review the proposed LBA range and type `yes` to create the root partition; any other response cancels without changing the disk. Shinu then mounts JFS at `/`. Later `make run` invocations reuse the same disk and mount JFS without repeating setup. The serial console also shows the kernel banner, GDT/TSS and exception-IDT markers, memory-map summary, verified page-allocation and virtual-memory tests, the `SHINU_KERNEL_READY` marker, and ACPI/MADT discovery on supported firmware. CPU exceptions are currently fatal and halt the system after reporting their vector, error code, and instruction pointer. Hardware interrupts remain masked until the interrupt-controller subsystem is initialized.

The dedicated exception test image is built with:

```bash
make image LIMINE_CONFIG=limine-exception-test.conf ISO_IMAGE=build/shinu-exception-test.iso
```

That image intentionally executes `ud2` after installing the IDT. It is intended for QEMU testing only, not for normal use.

The intended language split is:

- **Rust** for kernel logic and memory-sensitive subsystems.
- **C** for carefully scoped low-level interfaces or drivers where a C ABI or existing implementation is useful.
- **Assembly** for CPU entry, interrupt stubs, context-switch paths, and architecture-specific instructions.

The kernel architecture (for example, monolithic versus microkernel) remains an explicit design decision rather than an accidental consequence of the first boot milestone.


## Bounded userland heap

Each ring-3 process owns a private, append-only heap arena. The userland runtime registers one Rust global allocator and exposes `Box`, `Vec`, and `String` without linking `std`.

- The heap starts empty and grows in contiguous 4 KiB pages through syscall 29, `heap_extend(page_count)`.
- Each process is limited to 8 MiB of mapped heap pages; all processes share a 32 MiB physical-page quota.
- Heap pages are user-readable, writable, and non-executable. Every process uses the same virtual heap range in its independent address space.
- Heap pages share a system-wide 64 MiB dynamic-user-page quota with anonymous mappings and shared-memory backing frames.
- The allocator uses an in-band first-fit free list, splits suitable blocks, coalesces adjacent freed blocks, and requests a minimum four-page growth chunk to reduce syscall frequency.
- Freed allocations are reused inside the process. The initial implementation does not shrink the mapped heap; all heap frames are returned when the process exits.
- Children start with an empty heap. Heap page ownership is separate from ELF and stack pages, and is released only after the process address space is dropped.
- Allocation requests with alignment greater than 4 KiB fail. Allocation failure follows Rust's normal allocation-error path; applications needing recoverable OOM should use fallible collection APIs.

Syscall 29 accepts a positive page count in RDI and returns the base of the newly mapped contiguous range. It returns `-EPERM` for non-user callers, `-EINVAL` for zero or overflowing requests, `-ENOMEM` when either quota or physical memory is exhausted, and `-EIO` for an internal mapping/rollback inconsistency. The syscall accepts no user pointers.


## Private anonymous mappings

Ring-3 processes can reserve bounded private anonymous mappings through `vm_map(length, flags)` and release them through `vm_unmap(base, length)`.

- Each process has a 1 GiB lower-half virtual arena, placed after the heap and separated from adjacent regions by unmapped guard space. ELF loading rejects the arena and both guards as reserved ranges.
- A mapping is eagerly backed by zero-filled 4 KiB pages. READ is required; WRITE is optional. Every page is user-accessible and non-executable.
- Each process may own at most 16 mappings and 4 MiB of anonymous backing pages. The system-wide anonymous-page ceiling is 16 MiB.
- Anonymous pages, heap pages, and shared-object backing frames are charged once against a common 64 MiB dynamic-user-page quota. Their existing category limits remain additional constraints.
- The kernel selects the first fitting contiguous virtual range. Successful unmaps release the complete descriptor only; interior, partial, stale, and mismatched-size unmaps are rejected. Released holes are eligible for first-fit reuse.
- Failed mapping transactions remove installed PTEs before returning frames. If rollback or frame release fails, the descriptor and remaining owners are quarantined; their frames remain charged and the task slot cannot be reused until cleanup succeeds.
- Children start with independent empty anonymous-mapping metadata and physical backing. Termination drops the address space before returning owned frames.

Syscalls 30 and 31 accept no user pointers. `vm_map` takes the byte length in RDI and flags in RSI and returns the selected base. `vm_unmap` takes the exact base in RDI and byte length in RSI. Lengths are rounded up to pages with checked arithmetic.

Both calls use the negative errno convention: `-EPERM` for a non-user caller, `-EINVAL` for invalid flags, lengths, bases, or descriptor mismatches, `-ENOMEM` for descriptor, quota, physical-frame, or page-table exhaustion, and `-EIO` for an internal mapping or cleanup inconsistency. A quarantined descriptor returns `-EIO` and remains unavailable for reuse.

## User-process IPC

Ring-3 processes exchange short messages through PID-addressed kernel mailboxes with receiver-controlled sender authorization:

- Each live user process owns a fixed FIFO mailbox with 16 slots.
- Messages carry a kernel-derived sender PID and 1–64 payload bytes.
- Mailboxes use **default deny**: knowing a target PID is not sufficient to send.
- A receiver calls `ipc_allow(sender_pid)` to authorize a live process to enqueue messages to its mailbox. Authorization is one-way; it does not grant the reverse direction.
- A receiver calls `ipc_deny(sender_pid)` to prevent future messages from that sender. Repeating `ipc_allow` for an already authorized live sender and repeating `ipc_deny` for an absent valid PID are idempotent.
- Each receiver stores at most 7 authorized sender PIDs in a fixed-size kernel-owned list; no dynamic allocation is used for permissions.
- A newly spawned child is automatically authorized to send to its direct parent. The parent is **not** automatically authorized to send to the child; the child must call `ipc_allow(parent_pid)`.
- `ipc_send` is non-blocking; an authorized sender targeting a full mailbox receives `-EAGAIN` without overwriting queued messages. Authorization is checked before queue capacity.
- `ipc_receive` blocks until a message arrives by default. Pass `IPC_RECEIVE_NONBLOCK` to poll and receive `-EAGAIN` when empty.
- A receive buffer smaller than the oldest message returns `-EMSGSIZE` without consuming it.
- Revocation prevents new enqueues but does not remove messages already accepted into the FIFO. Messages queued before sender exit remain receivable.
- Terminating a process removes its PID from all live receivers' permission lists before its task slot can be reused.
- The syscall boundary validates complete user ranges and copies payloads; the kernel never retains user pointers.

The userland API exposes `ipc_send`, `ipc_receive`, `ipc_allow`, and `ipc_deny`. Syscalls `ipc_allow` = 27 and `ipc_deny` = 28 take the sender PID in RDI and accept no user pointers.

IPC errors use the kernel's negative errno convention: `-1` for a non-user caller, `-3` when an allow target is not live, `-11` for a full mailbox, `-13` for an unauthorized send, `-22` for an invalid/self PID, and `-28` when the fixed permission list is full.

PIDs remain process identifiers rather than unforgeable capabilities. The receiver-owned allowlist provides mailbox access control within the current single-CPU scheduler model; it is not a complete process security model or a general capability framework.


## Shared memory objects

User processes can create bounded, zero-initialized shared-memory objects and explicitly grant process-local handles to other live processes. The recipient receives its opaque handle token through the existing IPC mechanism and maps the object at a kernel-selected address.

- At most 8 objects exist globally; each process has at most 8 handles.
- One object is limited to 16 MiB and all shared objects together are limited to 32 MiB. Shared backing pages also count against the common 64 MiB dynamic-user-page quota.
- Shared mappings are user-accessible and non-executable. READ-only grants map pages without write permission; READ | WRITE grants permit writes.
- The kernel chooses a 2 MiB-aligned virtual range inside the reserved 128 MiB shared-memory arena. Applications never supply virtual or physical addresses.
- `shm_unmap` removes the current mapping but retains its handle; `shm_close` unmaps and releases the handle; a handle with GRANT rights can `shm_revoke` every other process-local handle for the object, including existing mappings.
- Handles are process-local and are not inherited by spawned children. Physical frames remain owned by the shared object until its final handle is released and every mapping has been removed.
- Shared memory does not synchronize concurrent access. Use IPC messages to coordinate ownership and handoff; the initial implementation is single-CPU and does not provide futexes or locks.

The userland API is exposed through `shm_create`, `shm_grant`, `shm_map`, `shm_unmap`, `shm_close`, and `shm_revoke`. No physical address or kernel pointer is returned to applications.

Shared-memory syscalls use the existing `int 0x80` ABI: `shm_create` = 21, `shm_grant` = 22, `shm_map` = 23, `shm_unmap` = 24, `shm_close` = 25, and `shm_revoke` = 26. `shm_map` returns the kernel-selected base and page-rounded size through two writable `u64` output pointers. The kernel rejects invalid, overlapping, or non-writable output ranges before installing a mapping.

Rights are cumulative: READ is required; WRITE adds user write permission; GRANT allows delegating a subset of the caller's rights. A READ-only mapping is user-accessible, read-only at the leaf PTE, and non-executable. Every mapping is page-aligned and 2 MiB-base-aligned inside the reserved 128 MiB lower-half arena. A handle can have only one mapping per process at a time.

The bounded kernel metadata has a fixed cost: eight object records each reserve 4096 64-bit frame references (256 KiB total), in addition to the task-local handle tables. Each task also reserves 16 anonymous-mapping descriptors and 1024 optional page-owner slots. Each address space retains its fixed 256-entry intermediate page-table ownership bound; page-table frames are allocated only as mappings require them. Shared frames themselves are allocated on demand and are charged against the 32 MiB global quota.

A process starts with an empty handle table. Closing a mapped handle unmaps it before releasing the reference. A GRANT holder can revoke every other process-local handle for the object; the caller's own handle and mapping remain valid. Terminated processes release shared mappings and handles after switching away from their address space, even if the parent has not yet consumed the exit status.

The kernel does not lock shared bytes. Applications must use IPC for ownership handoff and avoid concurrent unsynchronized writes. The implementation is single-CPU: inactive address spaces are flushed by the scheduler's CR3 reload before they can resume; PCID and cross-core TLB shootdown are not enabled.

Shared-memory syscall errors use the kernel's negative errno convention:

| Error | Meaning |
| --- | --- |
| `-1` | Caller is not an eligible user process. |
| `-3` | Grant target PID is not live. |
| `-5` | Internal paging or mapping-cleanup inconsistency; affected backing frames are quarantined. |
| `-9` | Handle is unknown, stale, or not present in the caller's table. |
| `-11` | Handle-token or object-generation space is exhausted. |
| `-12` | Physical-memory quota, allocator, page-table, or arena capacity exhausted. |
| `-13` | Caller lacks GRANT permission or requests rights outside its grant. |
| `-14` | A `shm_map` output range is invalid, non-writable, overflowing, or overlapping. |
| `-16` | The handle is already mapped. |
| `-22` | Invalid size/rights, or an `shm_unmap` call for a handle that is not mapped. |
| `-24` | Global object table or target process handle table is full. |

`shm_revoke` returns the number of other process-local handles revoked; it does not close or unmap the caller's own handle.

## First-run storage provisioning

When no mountable JFS root volume is found, the kernel can offer to create one inside a validated MBR or GPT partition table's unallocated space. The user chooses a whole-GiB size or explicitly selects the largest eligible contiguous extent, reviews the exact LBA range, and confirms before any partition-table or filesystem write. Only the newly allocated partition is formatted with JFS; existing FAT32 volumes remain mountable for compatibility. Existing partitions are treated as occupied regardless of filesystem type; malformed or degraded tables, read-only devices, disks without an existing partition layout, and layouts without a safe free extent are left unchanged. This is a bounded first-run setup flow, not a general partition editor or disk-initialization utility.


## Architecture records

- [ADR 0001: Bounded private anonymous user mappings](docs/architecture/decisions/0001-bounded-anonymous-user-mappings.md) records the design decision for private anonymous virtual-memory regions.
- [Technical debt register](docs/architecture/technical-debt.md) tracks known architectural liabilities and their remediation status.
