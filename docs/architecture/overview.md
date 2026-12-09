# Shinu OS architecture

## Product direction

Shinu is intended to become a general-purpose native operating system for x86_64 computers. It will have its own kernel, system services, user environment, and software distribution model. It is not intended to be a themed Linux distribution.

The first development target is x86_64. UEFI is a primary deployment path; BIOS boot remains useful for virtual-machine testing during early development.

## Language responsibilities

| Language | Intended responsibility |
| --- | --- |
| Rust | Kernel logic, memory management, core system services, and other memory-sensitive components |
| C | Narrow low-level interfaces, hardware drivers, and interoperability where a C ABI or existing implementation is advantageous |
| Assembly | CPU entry, interrupt stubs, context switching, and architecture-specific instructions |

The first kernel milestone is Rust-based and uses inline x86_64 assembly for serial I/O and halting. C and standalone assembly modules will be introduced when there is a concrete subsystem that needs them; they are not added as empty placeholders.

## Boot path

The first bootable image uses the Limine boot protocol and bootloader. The kernel requests Limine base revision 3 to match the currently pinned v9.x binary bootloader. This is a development convenience, not a decision to base Shinu on another operating system. The kernel is a freestanding ELF executable and does not depend on Linux or BSD.

A Shinu-owned boot manager or loader remains a future option. It should be designed once kernel loading requirements, memory layout, image format, and recovery requirements are better understood.

## CPU feature discovery

During early boot the kernel queries CPUID leaves only when the processor reports them as supported. It records the vendor and brand strings, family/model/stepping, physical and linear address widths, and relevant features for the memory manager and later driver subsystems.

The inventory includes APIC/x2APIC, TSC and invariant TSC, MSR, PAE, SSE2, XSAVE/OSXSAVE, AVX/AVX2, NX, 1 GiB pages, RDTSCP, FSGSBASE, INVPCID, SMEP, SMAP, and LA57 capability. Capability reporting is kept separate from enabling a feature: for example, CPUID reporting AVX does not mean the kernel has enabled XSAVE state management or may safely execute AVX instructions yet.

## ACPI discovery

The kernel obtains the RSDP physical address through the Limine request. Because the project currently uses Limine base revision 3, the returned address is physical. The kernel validates each physical range against the bootloader memory map and maps ACPI data through temporary virtual windows; it does not assume that firmware tables are already present in the HHDM.

The ACPI parser validates the RSDP signature and checksums, reads the extended RSDP when present, prefers the XSDT over the legacy RSDT, checks consumed System Description Table lengths and checksums, and locates both the MADT and MCFG. It maps ACPI physical ranges through temporary virtual windows backed by the active page tables, rather than assuming reserved firmware pages are already present in the HHDM. It extracts the Local APIC address, processor APIC identifiers and enabled flags, all discovered I/O APIC addresses/GSI bases, ISA interrupt-source overrides, and PCIe ECAM segment allocations. MCFG ranges are checked for alignment, physical-address-width limits, overlap with usable RAM, and conflicting segment/bus windows. Invalid MCFG disables PCIe enumeration without discarding otherwise valid MADT information. APIC MMIO ranges receive the same physical-range validation. Malformed or absent core ACPI data is rejected without dereferencing unchecked physical addresses; the kernel retains the legacy PIC fallback.

The parser also retains Processor UID↔Local APIC ID mappings, I/O APIC NMI Source records, and Local APIC NMI/LINT records (including the x2APIC NMI format). Discovery remains separate from activation. The xAPIC driver independently checks the IA32_APIC_BASE MSR, verifies the Local APIC and I/O APIC register windows, checks I/O APIC GSI ranges for overlap, and interprets ACPI ISA polarity/trigger overrides before changing interrupt routing.

## GDT, TSS, and emergency stacks

Shinu installs its own ring-0 GDT and loads a 64-bit TSS with `ltr`. The TSS has a dedicated ring-0 privilege-transition stack and separate IST stacks for double fault, NMI, machine check, and page fault. The GDT register and task-register selector are read back and checked during initialization.

The IDT points the corresponding vectors to their dedicated IST indexes. This ensures that critical exceptions do not depend on the stack that may have caused the fault. The IST stacks are static early-boot stacks; per-CPU allocation and guarded stacks will be introduced with CPU-local state and the scheduler.

## CPU exception handling

The kernel installs a 256-entry, 16-byte-aligned x86_64 IDT and populates exception vectors 0–31 with dedicated assembly stubs. The stubs normalize the CPU stack frame by placing a vector and error code before transferring control to a common Rust diagnostic handler.

The handler reports the exception vector, error code, and instruction pointer. Page faults additionally report CR2. Exceptions are fatal until the kernel has a defined recovery policy. External interrupts remain disabled until the interrupt-controller bootstrap is initialized. The IDT also installs an assembly entry for Local APIC spurious vector 0xFF; that vector returns without issuing an EOI, as required by the APIC interrupt model.

The IDT gate layout follows the x86-64 architecture: 16-byte descriptors, the current kernel code selector, and ring-0 interrupt gates. The implementation is based on the Intel Software Developer's Manual, Volume 3A, Interrupt and Exception Handling.

A separate Limine command-line boot entry invokes a controlled `ud2` instruction. CI verifies that the exception path reports vector 6, error code 0, and a non-zero instruction pointer. This tests the assembly-to-Rust stack contract instead of only checking that the IDT was loaded.

## Framebuffer console

The kernel requests the Limine framebuffer and initializes a minimal 32-bit RGB console when a compatible framebuffer is provided. It validates dimensions, pitch, alignment, memory model, and channel masks before touching video memory. The console renders a small built-in 5×7 bitmap font, mirrors all kernel messages to COM1, wraps text, handles backspace and tabs, and scrolls the text area without erasing its header.

If the firmware or bootloader does not supply a supported framebuffer, video initialization is skipped and serial diagnostics remain available.

## PS/2 keyboard input

The first keyboard driver configures the 8042-compatible controller, enables translated set-1 keyboard scanning, and receives make/break scancodes through IRQ1. A single-producer/single-consumer atomic ring buffer separates interrupt-time input capture from consumer code. The initial translator handles US-layout letters, digits, punctuation, Enter, Tab, and Backspace, with Shift and Caps Lock state. The TTY is the normal runtime consumer; the isolated keyboard self-test consumes a sample directly before the scheduler starts.

Controller initialization completes and consumes the keyboard ACK before IRQ1 is unmasked. On the xAPIC path, IRQ1 is routed through the I/O APIC using the MADT ISA override when one is present; if APIC initialization fails, the kernel unmasks the legacy PIC keyboard line instead. If the controller or device is unavailable, the kernel keeps IRQ1 masked. The driver is tested in QEMU by sending an `a` key over QMP and verifying that it reaches the kernel queue.

## Interactive shell

After hardware initialization, the kernel starts an early command shell. Input comes through the shared canonical TTY and output is mirrored to the framebuffer and serial console. The built-in commands include `help`, `clear`, `info`, `memory`, `uptime`, `sleep <ms>`, `tasks`, and `version`; the filesystem shell additionally provides `exec <path>` for static ELF64 programs. The `sleep` command blocks only the shell's kernel thread and rounds durations up to the 100 Hz scheduler tick. The `tasks` command reports active, terminated, and total task slots. The shell remains a kernel-mode bring-up interface while the user-space shell and system services are developed.

CI drives the shell through QEMU's QMP keyboard input path and checks the `help`, `uptime`, `sleep`, and `tasks` commands, including invalid sleep arguments.

## xAPIC and I/O APIC interrupt routing

When the CPU and firmware expose xAPIC mode, the kernel maps the Local APIC and all discovered I/O APIC register windows with uncached page attributes. It reads the Local APIC ID/version and I/O APIC IDs/versions, validates the firmware GSI ranges, masks every I/O APIC input, and installs a fixed-delivery physical-destination route for the PS/2 keyboard when initialized. The Local APIC timer is the active periodic time source; the I/O APIC's PIT channel-0 input remains masked. ISA IRQ1 is translated through the MADT Interrupt Source Override table, including polarity and trigger mode.

The Local APIC is enabled through its spurious-vector register, with vector 0xFF installed in the IDT. The kernel calibrates the Local APIC timer over a 10 ms PIT channel-2 one-shot interval, programs the timer in periodic mode at approximately 100 Hz, and receives its ticks on vector 34. The I/O APIC routes PS/2 keyboard IRQ1 using MADT overrides and masks all other inputs, including the PIT channel-0 IRQ0 route. Timer and keyboard handlers send EOI through the Local APIC. The legacy 8259 PICs are masked only after all APIC setup and timer calibration succeed. CI verifies the Local APIC timer marker, timer ticks, QMP keyboard input, and interactive shell while xAPIC routing is active.

The first driver deliberately supports only xAPIC mode. It configures Local APIC LINT0/LINT1 from MADT type 4 records and verifies the programmed LVT values; the QEMU firmware's all-processor LINT1 NMI entry is covered by CI. MADT I/O APIC NMI Source entries (type 3) are parsed but currently cause a safe PIC/PIT fallback before any I/O APIC register is modified, so those firmware NMI routes are not overwritten. Local x2APIC NMI entries (type 10), x2APIC mode, and general device IRQ registration remain unimplemented.

## Legacy PIC and PIT fallback

The dual 8259 PIC is remapped to vectors 32–47 and PIT channel 0 is programmed to approximately 100 Hz. If ACPI discovery, xAPIC probing, I/O APIC keyboard routing, or Local APIC timer calibration fails, the kernel retains the PIC/PIT timer path and unmasks the PS/2 keyboard line only when its driver initialized successfully. In xAPIC mode, the PIC is masked after the Local APIC timer and keyboard route have been prepared.

The IRQ entry stubs preserve the interrupted general-purpose register state, dispatch through a common Rust handler, acknowledge the active interrupt controller, and return with IRETQ.

## Memory management

The kernel obtains the physical memory map and higher-half direct-map offset from Limine. Its initial physical page allocator:

- considers only page-aligned portions of `MEMMAP_USABLE` regions;
- excludes the null page;
- uses atomic bump cursors for fresh frames so concurrent allocations cannot return the same page;
- returns zero-filled 4 KiB pages through the HHDM;
- reclaims released frames through an address-ordered, lock-protected intrusive free list stored in each free page;
- validates HHDM translation, physical alignment, usable-region membership, allocation-cursor bounds, and duplicate frees before accepting a released frame;
- never allocates from reserved, kernel, bootloader, ACPI, or framebuffer regions.

The QEMU boot self-test allocates a frame, writes to its first and last bytes, frees it, verifies that a duplicate free is rejected, reallocates the exact same frame, and checks that every byte has been zeroed. It also frees and reallocates a three-page run to verify address-ordered contiguous-frame reuse. Fresh page runs are reserved atomically from a single usable region when the reclaimed-frame list has no sufficiently large contiguous run. A separate demand-grown kernel heap layers an address-ordered first-fit free list over these pages, coalesces adjacent free blocks, and implements Rust's `GlobalAlloc` interface. When a free range contains complete page-aligned frames, the heap returns those frames to the physical allocator while retaining any allocatable edge fragments. Its QEMU self-test verifies that all backing pages are reclaimed after test allocations are dropped, then allocates again from the reclaimed pool and confirms that the heap can shrink back to zero backing pages. The heap lock saves and restores the interrupt-enable state to prevent same-CPU maskable interrupt re-entry; IRQ and NMI handlers must not allocate.

## Kernel clock and timekeeping

The timer backends publish elapsed periods through a controller-independent clock module. The 100 Hz tick remains the scheduler quantum: xAPIC mode uses the calibrated Local APIC periodic timer, while the legacy fallback uses PIT channel 0 through the 8259 PIC. Elapsed-time consumers use the separate monotonic nanosecond clocksource, which selects invariant TSC when available and otherwise falls back to the 100 Hz tick.

## Controller-independent clock and timekeeping

The scheduler uses a 100 Hz interrupt tick from either the Local APIC timer or the legacy PIT channel 0. This tick remains the scheduler's scheduling quantum and fallback timebase. For higher-resolution elapsed time, the kernel selects the invariant TSC only when CPUID advertises it and a plausible frequency is available. The frequency is read from CPUID leaf 0x15 when its denominator, numerator, and nominal crystal frequency are all present; otherwise the kernel measures TSC cycles across a PIT channel-2 one-shot interval. Systems without invariant TSC, or whose calibration fails validation, retain the monotonic 100 Hz tick fallback. The now_nanos and uptime_millis APIs hide the selected source from consumers.

The TSC is not treated as universally reliable: the kernel does not use it when the invariant-TSC capability is absent. The current implementation is single-core, so it does not yet need to reconcile TSC offsets between CPUs. High-resolution deadline timers and cross-CPU clock synchronization remain future work.

## Kernel threads and round-robin scheduling

The scheduler supports eight fixed task slots on one CPU: the bootstrap thread, two initial background workers, and five slots available for runtime-created threads. The bootstrap context continues to use the Limine-provided stack; each schedulable task slot owns a dedicated 16 KiB static stack and a synthetic interrupt frame prepared before it is scheduled. A thread entry has a normal return type; returning or calling `exit_current` marks it terminated and parks its old context until the scheduler switches away. A terminated slot can then be reused, with a generation-tagged `TaskId` preventing stale IDs from matching a newer task in the same slot. The 100 Hz timer interrupt saves the current register frame, acknowledges the active interrupt controller, selects the next ready thread in round-robin order, and returns the selected stack pointer to the assembly epilogue, which restores registers and resumes through IRETQ.

The scheduler does not allocate memory in interrupt context. Runtime task creation uses the pre-reserved stacks and is protected by temporarily disabling local interrupts. A thread can block for a number of 100 Hz clock ticks, wait for a specific task generation to terminate, or park in the dedicated `WaitingInput` state. The timer path wakes sleepers and joiners by scanning the fixed task table; IRQ1 wakes the single input waiter only after the keyboard queue has published a character. `WaitingInput` tasks are not eligible for round-robin selection until that wakeup occurs. Waiting-for-task references prevent a terminated slot from being reused until all joiners have resumed. The implementation remains single-core: kernel workers share the kernel address space, while ring-3 tasks own isolated roots that are selected through CR3 switching and receive a task-specific TSS.RSP0 kernel stack. FXSAVE64/FXRSTOR64 preserves x87, MMX, XMM, and MXCSR state for each task; the IRQ entry also protects the interrupted task state from Rust device handlers. AVX and later extended state remain disabled until XSAVE/XRSTOR support is added. Priorities, general-purpose wait queues, stack guards, and SMP synchronization remain unimplemented.

The QEMU boot self-test verifies timer-driven preemption, sleep/wakeup, runtime task creation and exit, generation-safe slot reuse, blocking wait/join, and independent XMM0 markers across preempted worker threads. The same scheduler path is exercised with xAPIC and legacy PIC/PIT timer backends.

## PCI and PCIe device discovery

The first PCI inventory uses the ACPI MCFG table to locate Enhanced Configuration Access Mechanism (ECAM) windows. Each allocation is checked for its bus range, 1 MiB alignment, reserved fields, physical-address-width limits, overlap with usable RAM, and conflicts with other segment windows. ECAM's base is treated as the address corresponding to bus zero. Enumeration reads configuration space through an uncached 1 MiB temporary mapping for one bus at a time, follows only configured secondary-bus numbers from PCI-to-PCI bridges, and records vendor/device IDs, class codes, BDF addresses, and populated BAR base addresses in a fixed boot-time inventory. BAR decoding supports I/O, 32-bit memory, below-1-MiB memory, and 64-bit memory BAR pairs for standard endpoint, bridge, and CardBus headers. The inventory counts conventional Power Management, MSI, MSI-X, and PCI Express capabilities using a bounded 64-bit visited mask. It also walks the PCIe Extended Capability list beginning at 0x100, decodes the ID/version/next-offset header, and counts AER, DSN, ACS, ARI, ATS, SR-IOV, Resizable BAR, and LTR using a 960-slot visited bitset. Invalid offsets and cyclic lists are marked malformed. Both lists are strictly read-only: the kernel does not probe BAR sizes by writing all ones, reassign resources, enable bus mastering or MSI, configure interrupt routing, or bind drivers. Systems without a valid MCFG retain boot operation but do not yet use the legacy CF8/CFC configuration mechanism.

## Early virtual-memory mapper

The kernel reads the active CR3 and modifies the bootloader-provided four-level page tables. It allocates missing page-table levels from the physical page allocator, creates supervisor and user-accessible 4 KiB mappings, translates addresses through 4 KiB/2 MiB/1 GiB entries, and removes 4 KiB mappings with a local TLB invalidation. User mappings are restricted to the lower canonical address half. Newly allocated intermediate entries receive the U/S bit along with user leaves; an existing supervisor-only branch is never widened, preventing previously dormant user leaves from becoming accessible. Each leaf PTE continues to determine whether an individual page is accessible from ring 3.

The QEMU self-test maps a physical page at an unused kernel-half virtual address, verifies reads/writes and translation, unmaps it, and confirms that the HHDM alias remains valid. It then verifies user/supervisor leaf permissions, lower-half restrictions, and rejection of attempts to widen an existing supervisor-only branch. A separate `AddressSpace` owns a fresh PML4 root and its user page-table frames, copies the kernel-half entries while clearing U/S at the new PML4 level, and starts with an empty user half. QEMU verifies that kernel text and HHDM aliases remain mapped in the new root, a user page is visible only through that root, unmapping works, and dropping the inactive address space reclaims its privately owned page-table frames. The scheduler loads each selected address-space root into CR3. User code pages are mapped read-only/executable and user stacks writable/NX; user page frames are reclaimed when a terminated task slot is safely reused. Five-level paging (LA57) is detected and rejected explicitly until a five-level walker is implemented.

## Block storage and initial driver model

The storage path defines a transport-independent, sector-addressed block-device contract and discovers VirtIO block functions through the PCI inventory. It supports both modern VirtIO PCI devices and transitional devices. The modern x86_64 transport decodes the vendor-specific common, notify, and device capabilities, maps their BAR regions as uncached MMIO, negotiates `VIRTIO_F_VERSION_1`, and configures the split virtqueue with 64-bit descriptor/driver/device addresses. Queue notifications use the device-advertised notification offset and multiplier. Transitional devices retain the legacy I/O-register path, including the 32-bit queue PFN setup; this fallback is useful for older devices and explicit legacy-only QEMU tests.

Both transports share one serialized split virtqueue, request format, and block-device implementation. The modern PCI transport uses MSI-X queue-completion interrupts when APIC routing and device MSI-X support are available; queue notifications remain suppressed until the MSI-X table entry and queue vector are programmed. Legacy devices and unsupported configurations retain the bounded polling path. The driver supports multi-sector reads and writes, batching up to seven contiguous sectors into one DMA request, capacity and alignment checks, read-only-device rejection, and explicit cache flush requests when advertised. DMA queue and request pages are currently allocated from physically contiguous frames below 4 GiB; this preserves the legacy PFN constraint and keeps the initial allocator policy conservative for both transports. A scheduler preemption guard protects the single-CPU device lock while leaving timer interrupts active, so I/O deadlines continue to advance. A timeout, invalid completion, lost DRIVER_OK, or DEVICE_NEEDS_RESET status latches the driver offline so an in-flight descriptor and its DMA pages are never reused. Device cleanup polls for reset completion before reclaiming DMA; if reset is not acknowledged, the DMA regions are intentionally quarantined rather than returned to the page allocator.

QEMU exercises the modern transport with `disable-legacy=on` and the transitional path with `disable-modern=on`; both run the block round-trip and FAT32/VFS integration suites, and the modern-only configuration verifies queue-completion interrupts. The block-device contract remains transport-independent so later drivers can be registered without coupling the VFS to VirtIO. AHCI, NVMe, hot-plug, and multiple queues are not implemented yet.

## VFS and FAT32 storage

The VFS exposes a single FAT32 root mount backed by the block-device interface. Partition discovery supports primary MBR FAT32 entries and GPT FAT32 volumes in EFI System/Basic Data partitions. GPT parsing checks the candidate boot sector before selection, prefers a FAT32 Basic Data partition over the EFI System Partition, and skips earlier non-FAT32 Basic Data volumes. It validates the protective MBR, primary/backup header locations, revision and header CRC, partition-entry-array bounds and CRC, and each used partition's range. If the primary GPT header or entry array is damaged, the parser attempts the backup copy before failing. The first compatible FAT32 partition is mounted.

The FAT32 layer validates BPB geometry, sectors-per-cluster, reserved sectors, FAT count and size, total sectors, cluster count, FAT entry capacity, active FAT selection, and root cluster. It supports VFAT long-file-name (LFN) parsing and creation, UTF-16 names up to 255 code units, deterministic 8.3 aliases, 8.3 lookup, root and nested directories, file reads and writes, bounded seeking, append, file-length changes, file and directory rename/move across parent directories, serialized streaming file copy, file and directory creation, directory listing, deletion of files and empty directories, cluster allocation/reclamation, mirrored FAT updates, FSInfo hint invalidation, and cache flushes when supported by the device. LFN sequences are accepted only when their order and checksum match the following short entry; ASCII path matching is case-insensitive, while non-ASCII names currently require exact code-point matching. The VFS maintains a bounded table of 64 open file handles, refuses file deletion or file rename while any handle is open, and refreshes directory-entry metadata before reads, writes, and seeks so independently opened handles observe current size and cluster-chain information. Copy is one serialized VFS operation that streams in sector-sized chunks into a newly created destination; an incomplete destination is removed if copying fails. Existing files are never overwritten. Append is one serialized VFS operation that refreshes EOF, moves the handle, and writes while holding the VFS operation lock. Rename writes a replacement LFN/SFN set before deleting the original set, recalculates the short-name alias checksum, preserves SFN metadata, and checks generated aliases against existing short and visible long names. Moves preserve the existing cluster chain. A directory move updates its `..` entry, validates the parent chain to reject moves into descendants, and leaves child-directory contents and open child-file handles in place. Directory moves are rejected when the source's recorded parent does not match the path-resolved parent. Each handle retains its own cursor. File length changes allocate or reclaim clusters, clear newly exposed bytes before publishing a larger size, clear the retained final-cluster tail when shrinking, and update the directory entry before freeing detached clusters. Mounted volume geometry remains immutable.

The shell exposes `cat`, `ls`, `touch`, `write`, `append`, `truncate`, `mv` (rename and cross-directory move), `cp` (file copy), `mkdir`, `rm`, and `rmdir`. This remains an intentionally small filesystem milestone: full Unicode case folding/normalization, timestamps, permissions, symlinks, GPT writing, journaling, crash-consistency guarantees, extended/logical MBR partitions, exFAT, FAT12/FAT16, multiple mounts, mount namespaces, and hot-plug are not implemented.

CI creates test FAT32 disks in MBR and GPT form and verifies file operations in QEMU. The VFS tests cover existing and newly created long names, UTF-16/Unicode names, 8.3 alias collisions, LFN records spanning a directory-cluster boundary, deletion and rename of LFN sequences, same-parent rename, cross-directory file/directory moves, parent-cluster updates, cycle rejection, streaming multi-cluster and empty-file copy, existing-destination protection, open child handles across a directory rename, open-file rename rejection, short-alias versus LFN name collisions, the 255-code-unit name limit, file shrinking and extension, zero-filling of newly exposed ranges, zero-length files, cluster reclamation, and rejection of lengths beyond FAT32's size field. GPT images are tested with a valid primary table, backup-table recovery, and a non-FAT32 Basic Data partition preceding the FAT32 volume.

## User mode and initial syscall ABI

The kernel explicitly enables and verifies EFER.NXE before relying on page-level Execute Disable permissions. The first ring-3 execution path uses a private four-level address space per user task. Kernel-half mappings are shared as supervisor-only entries; the user half begins empty. A built-in transition test receives one read-only executable code page and one private writable, non-executable stack page. Filesystem-backed processes instead receive one page for every validated `PT_LOAD` page, mapped according to that segment's permissions, plus a private writable/NX stack. Timer-driven scheduling switches CR3 between the kernel root and the selected user root. The scheduler updates TSS.RSP0 to the selected user task's kernel stack before returning to CPL3, so subsequent interrupts and exceptions enter a task-owned kernel stack.

User software enters the initial system-call ABI through interrupt vector 0x80, whose IDT gate is callable from CPL3. RAX selects the operation and RDI/RSI carry arguments:
- syscall 0: `exit(status)`, with status in RDI;
- syscall 1: `write(buffer, length)`, a compatibility shorthand for writing to descriptor 1; the length is at most 256 bytes.
- syscall 2: `open(path, length, flags)`, supporting read, write, create, and append modes; it returns the first available process-owned descriptor in the range 3–6.
- syscall 3: `read(fd, buffer, length)`; descriptor 0 reads canonical TTY input, descriptors 3–6 read VFS files, and descriptors 1–2 fail with `-EBADF`. The length is at most 256 bytes and every destination page must be user-writable.
- syscall 4: `close(fd)`; only descriptors 3–6 can be closed. Standard descriptors cannot be closed, and open files are also closed when their process exits.
- syscall 5: `write(fd, buffer, length)`; descriptors 1–2 write to the common console path, descriptors 3–6 write VFS files, and descriptor 0 fails with `-EBADF`. The length is at most 256 bytes.

Descriptors 0, 1, and 2 are reserved for standard input, standard output, and standard error. The four existing per-process file slots remain the resource limit and are translated from external descriptors by subtracting 3. The kernel validates the complete user source or destination range before accessing it. The QEMU user-mode tests verify that invalid user pointers are rejected, standard-stream operations obey their descriptor roles, the first four opens return descriptors 3–6, a fifth open fails without displacing an existing file, and process exit closes owned descriptors. A separate test writes to the user stack and then attempts to execute stack memory, verifying that it is writable but NX. User CPU exceptions terminate only the faulting task and preserve the kernel; kernel exceptions remain fatal. The kernel loads static x86-64 ELF64 `ET_EXEC` files from FAT32 through `exec <path>`. Only bounded `PT_LOAD` images are supported: at most 44 load pages and a 1 MiB file, with dynamic linking, interpreters, TLS, PIE/`ET_DYN`, overlapping segment pages, process arguments, shared memory, and a complete syscall service layer not yet implemented. The QEMU fixture has separate RX text and RW/NX BSS segments; it checks that BSS starts zeroed, can be written, and that the process can write to the kernel and exit with status zero. A second sparse ELF uses all 16 allowed PT_LOAD headers, maps 32 pages across 16 distinct PML4-boundary crossings, and verifies that those 96 segment page-table frames plus the three-frame stack path can be allocated together.

## TTY and standard streams

The `tty` module is the normal runtime consumer of the keyboard character queue. The keyboard driver remains a hardware/scancode producer; the TTY owns canonical editing, line buffering, echo, and the blocking read contract. The kernel shell and ring-3 applications use this same input path.

The canonical line buffer is 256 bytes including the newline, so it accepts at most 255 printable characters. Printable ASCII is echoed, Backspace removes the last uncommitted character, Enter commits the line, and additional printable input is discarded without overwriting the newline slot. A non-empty read blocks until a complete line is available and returns up to the requested length; unread suffix bytes remain buffered for subsequent reads. An empty line is a one-byte newline, and a zero-length read returns immediately. The initial console supports one active reader: a competing reader receives `-EBUSY`, and stdin returns `-ENODEV` when the keyboard is unavailable.

The scheduler adds a dedicated `WaitingInput` state. The TTY disables local maskable interrupts, rechecks the keyboard queue, and only then publishes that state. Its `sti; hlt` wait sequence closes the empty-check/park race. IRQ1 publishes the translated byte before waking the single input waiter; the timer scheduler does not requeue a task in `WaitingInput` until that notification changes it to `Ready`. The TTY holds its reader reservation while blocked but never holds a preemption guard across the wait. Bounded output through descriptors 1 and 2 and the legacy syscall 1 uses the common `serial_write` path, which mirrors to COM1 and the framebuffer and serializes each write against task switches.

The QEMU ELF fixture verifies blocking ring-3 stdin, Backspace and Enter editing, split reads with the newline retained in the suffix, empty-line reads, a full 255-character line plus an extra discarded character, standard output/error, invalid standard-descriptor operations, and VFS descriptors 3–6. It also asserts that a blocked input task is not resumed by timer ticks alone and that background workers make progress while it waits. The kernel shell continues to own command parsing and execution; only character editing and byte delivery moved into the TTY. The design contract is retained in [User-space terminal I/O](user-console.md).

## Planned subsystem order

1. Reliable boot and serial diagnostics.
2. CPU feature discovery and interrupt/exception handling.
3. Physical memory map and physical page allocator.
4. Virtual memory, page ownership/reclamation, and kernel heap allocation.
5. Controller-independent clocksource/timekeeping, general interrupt-controller abstraction, high-resolution timers, and a fuller process/thread model built on the initial kernel-thread scheduler.
6. Device-driver model and storage.
7. Load bounded static ELF64 executables from the VFS and establish the initial per-process syscall ABI (implemented).
8. Implement the shared TTY service, standard streams, canonical input, and event-driven blocking reads (implemented).
9. Build a user-space shell, system services, IPC, shared memory, and a graphical environment.
10. Installer, updates, recovery, and supported hardware matrix.

The order may change when a dependency or technical finding justifies it.

