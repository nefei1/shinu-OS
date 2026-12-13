# ADR 0006: Symmetric multiprocessing processor bring-up

- **Status:** Accepted
- **Date:** 2026-12-13
- **Scope:** x86-64 processor discovery, AP startup, CPU-local interrupt state, and fixed-IPI verification

## Context

Shinu previously initialized one CPU's GDT/TSS, interrupt context, and FPU scratch state globally. That arrangement cannot safely host more than one active processor: TSS privilege-transition and IST stacks must not be shared, and an IRQ on one CPU must not overwrite another CPU's FXSAVE image.

The existing scheduler and most kernel services are deliberately single-CPU. Enabling APs must not silently make their shared mutable state concurrently accessible.

## Decision

1. Request Limine's MP feature with flags zero. This keeps the kernel in xAPIC mode; x2APIC and APIC IDs above 255 remain unsupported.
2. Request 64 KiB boot stacks. AP startup is disabled if Limine does not acknowledge the stack-size request.
3. Validate the complete MP response before releasing any AP: CPU count is bounded to 16, processor UIDs and APIC IDs must be unique, APIC IDs must fit xAPIC, and the reported BSP ID must match CPUID. When a legacy MADT processor record represents an MP entry, its UID/APIC-ID pair must agree and the record must be enabled or online-capable.
4. Initialize a GS-based CPU-local record on the BSP before loading its GDT or IDT. User transitions use SWAPGS based on the saved CS privilege level. Each CPU has its own interrupt nesting depth and FXSAVE scratch image.
5. Give every logical CPU a private GDT, TSS, ring-0 stack, and IST stacks. The immutable IDT is shared and loaded on each AP.
6. Release APs through the Limine MP hand-off. Each AP enables the required CPU features and FPU/SSE state, installs its private GDT/TSS and shared IDT, verifies its Local APIC identity, applies its MADT-described local NMI configuration, and enables its Local APIC with the timer masked.
7. Verify AP interrupt delivery with one targeted fixed IPI on vector 50 per online AP. A successful acknowledgement is required before that AP is counted as passing the bring-up probe.
8. Keep the scheduler, device interrupt routing, and user-task execution on the BSP. APs remain in an interruptible idle loop after the IPI probe. This is processor bring-up, not SMP scheduling.

### Supersession note

The BSP-only scheduling boundary in decision 8 is the historical scope of the initial AP bring-up milestone. [ADR 0007](0007-smp-user-process-execution.md) supersedes that boundary for the next implementation stage by defining pinned ring-3 execution on eligible APs. This does not supersede the Limine MP contract, xAPIC restriction, CPU-local state, per-CPU GDT/TSS, or interrupt/FPU isolation decisions recorded above.

Malformed or unsupported MP topology, AP initialization failure, stack-size request failure, or IPI timeout leaves the BSP operational and the affected AP unavailable. An NMI or machine check is terminal for the receiving CPU; those paths do not use or overwrite the maskable-IRQ FXSAVE scratch image.

## Consequences

- CPU-local interrupt state and FPU scratch no longer alias across processors.
- Ring-3 interrupt return must restore the user GS base with SWAPGS, including when scheduling selects a different return frame.
- Every AP owns its own privilege-transition and IST stacks.
- AP startup is bounded and observable through serial markers for discovered CPUs, online CPUs, and IPI acknowledgements.
- No shared scheduler, allocator, or device driver is made SMP-safe by this ADR. Cross-core TLB shootdown, SMP scheduling, PCID, and x2APIC remain deferred.
- If firmware leaves x2APIC enabled and Limine cannot disable it before hand-off, boot may fail before the kernel entry point. The kernel cannot apply its BSP-only fallback in that pre-handoff case.

## Verification

The QEMU integration workflow boots the normal image with 1, 2, and 4 virtual CPUs. The multi-CPU cases require every requested CPU to reach the online state and every AP to acknowledge its targeted fixed IPI.

The UEFI emulator can be configured locally with `QEMU_CPUS=1`, `QEMU_CPUS=2`, or `QEMU_CPUS=4`.
