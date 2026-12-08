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

The kernel obtains the RSDP address through the Limine request. Because the project currently uses Limine base revision 3, the returned address is physical and is translated through the HHDM only after the physical range has been checked against the bootloader memory map.

The ACPI parser validates the RSDP signature and checksums, reads the extended RSDP when present, prefers the XSDT over the legacy RSDT, checks each consumed System Description Table's length and checksum, and locates the MADT. It maps ACPI physical ranges through temporary virtual windows backed by the active page tables, rather than assuming reserved firmware pages are already present in the HHDM. It extracts the Local APIC address, processor APIC identifiers and enabled flags, I/O APIC addresses/GSI bases, and the keyboard IRQ1 interrupt-source override. Malformed or absent ACPI data is rejected without dereferencing unchecked physical addresses; the kernel keeps the legacy PIC fallback.

The parser does not yet enable the Local APIC or remap device interrupts. Discovery is kept separate from activation so that the later APIC driver can validate mappings and interrupt-routing policy before unmasking any new source.

## GDT, TSS, and emergency stacks

Shinu installs its own ring-0 GDT and loads a 64-bit TSS with `ltr`. The TSS has a dedicated ring-0 privilege-transition stack and separate IST stacks for double fault, NMI, machine check, and page fault. The GDT register and task-register selector are read back and checked during initialization.

The IDT points the corresponding vectors to their dedicated IST indexes. This ensures that critical exceptions do not depend on the stack that may have caused the fault. The IST stacks are static early-boot stacks; per-CPU allocation and guarded stacks will be introduced with CPU-local state and the scheduler.

## CPU exception handling

The kernel installs a 256-entry, 16-byte-aligned x86_64 IDT and populates exception vectors 0–31 with dedicated assembly stubs. The stubs normalize the CPU stack frame by placing a vector and error code before transferring control to a common Rust diagnostic handler.

The handler reports the exception vector, error code, and instruction pointer. Page faults additionally report CR2. Exceptions are fatal until the kernel has a defined recovery policy. External interrupts remain disabled until the interrupt-controller bootstrap is initialized. The current controller enables only the PIT timer IRQ; all device IRQs remain masked.

The IDT gate layout follows the x86-64 architecture: 16-byte descriptors, the current kernel code selector, and ring-0 interrupt gates. The implementation is based on the Intel Software Developer's Manual, Volume 3A, Interrupt and Exception Handling.

A separate Limine command-line boot entry invokes a controlled `ud2` instruction. CI verifies that the exception path reports vector 6, error code 0, and a non-zero instruction pointer. This tests the assembly-to-Rust stack contract instead of only checking that the IDT was loaded.

## Framebuffer console

The kernel requests the Limine framebuffer and initializes a minimal 32-bit RGB console when a compatible framebuffer is provided. It validates dimensions, pitch, alignment, memory model, and channel masks before touching video memory. The console renders a small built-in 5×7 bitmap font, mirrors all kernel messages to COM1, wraps text, handles backspace and tabs, and scrolls the text area without erasing its header.

If the firmware or bootloader does not supply a supported framebuffer, video initialization is skipped and serial diagnostics remain available.

## PS/2 keyboard input

The first keyboard driver configures the 8042-compatible controller, enables translated set-1 keyboard scanning, and receives make/break scancodes through IRQ1. A single-producer/single-consumer atomic ring buffer separates interrupt-time input capture from consumer code. The initial translator handles US-layout letters, digits, punctuation, Enter, Tab, and Backspace, with Shift and Caps Lock state.

Controller initialization completes and consumes the keyboard ACK before IRQ1 is unmasked. If the controller or device is unavailable, the kernel keeps booting with IRQ1 masked. The driver is tested in QEMU by sending an `a` key over QMP and verifying that it reaches the kernel queue.

## Interactive shell

After hardware initialization, the kernel starts an early command shell. Input comes from the PS/2 ring buffer and output is mirrored to the framebuffer and serial console. The first built-in commands are `help`, `clear`, `info`, `memory`, `uptime`, and `version`. The shell is a kernel-mode bring-up interface; it will be replaced by a user-space shell after process isolation and system-call support exist.

CI drives the shell through QEMU's QMP keyboard input path and checks that the `help` command reaches the shell parser.

## Legacy PIC and PIT timer

For the initial interrupt smoke test, the kernel remaps the dual 8259 PIC to vectors 32–47 and programs PIT channel 0 to approximately 100 Hz. Only IRQ0 is unmasked; keyboard, slave PIC, and other device IRQ lines remain masked until their handlers are implemented. The IRQ entry stubs preserve the interrupted general-purpose register state, dispatch through a common Rust handler, acknowledge the PIC, and return with IRETQ.

This is a bootstrap compatibility path, not the intended long-term interrupt controller. The CPU feature inventory records APIC/x2APIC capability so an ACPI-discovered local APIC and I/O APIC implementation can replace the PIC later without changing timer consumers.

## Memory management

The kernel obtains the physical memory map and higher-half direct-map offset from Limine. Its initial physical page allocator:

- considers only page-aligned portions of `MEMMAP_USABLE` regions;
- excludes the null page;
- uses atomic bump cursors so concurrent allocations cannot return the same page;
- returns zero-filled 4 KiB pages through the HHDM;
- never allocates from reserved, kernel, bootloader, ACPI, or framebuffer regions.

The initial allocator is monotonic and does not yet reclaim pages. A free-list or buddy allocator will be introduced together with page ownership and virtual-memory lifecycle rules, rather than adding unsafe freeing prematurely.

## Early virtual-memory mapper

The kernel reads the active CR3 and modifies only an unused PML4 slot in the bootloader-provided four-level page tables. It can allocate missing page-table levels from the physical page allocator, create supervisor 4 KiB mappings, translate addresses through 4 KiB/2 MiB/1 GiB entries, and remove 4 KiB mappings with a local TLB invalidation.

The first QEMU test maps a physical page at an unused kernel-half virtual address, verifies reads and writes through the new mapping, checks the physical translation, removes the mapping, and confirms that the HHDM alias remains valid. It does not yet replace CR3 or reclaim page-table pages. Five-level paging (LA57) is detected and rejected explicitly until a five-level walker is implemented.

## Planned subsystem order

1. Reliable boot and serial diagnostics.
2. CPU feature discovery and interrupt/exception handling.
3. Physical memory map and physical page allocator.
4. Virtual memory and kernel heap allocation.
5. Timer, scheduler, and process/thread model.
6. Device-driver model and storage.
7. VFS and an initial filesystem.
8. User mode, system-call ABI, and first user-space process.
9. Shell, system services, and a graphical environment.
10. Installer, updates, recovery, and supported hardware matrix.

The order may change when a dependency or technical finding justifies it.

## Shinu Switch

Shinu Switch is a planned system component for two-way switching between natively installed operating systems. It is not virtualization and does not keep both kernels running. See [Shinu Switch](shinu-switch.md).
