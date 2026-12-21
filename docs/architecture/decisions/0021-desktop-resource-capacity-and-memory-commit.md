# ADR 0021: Desktop resource capacity and memory commitment

- **Status:** proposed
- **Date:** 2026-12-21
- **Roadmap item:** DESK-03 — Window system, compositor, and graphical terminal
- **Implementation brief:** [Brief 033](https://github.com/nefei1/briefs/blob/main/shinu-os/briefs/033-window-system-compositor-and-graphical-terminal.md)
- **Depends on:** ADR 0001, ADR 0007, ADR 0018, ADR 0020

> Proposed resource policy. Do not mark accepted until exact-boundary host tests, allocation-failure tests, cleanup tests, and the required QEMU/OVMF matrix pass.

## Context

The early implementation used very small prototype ceilings: 8 MiB of user heap per process, 4 MiB of anonymous mappings per process, 16 MiB of system-wide dynamic mappings, 16 MiB of shared memory, 4 MiB per display surface, and 4 MiB per graphical window. The limits were safe but too restrictive for general desktop processes and high-resolution software composition.

The policy must distinguish three different resources:

1. **Virtual address-space reservation.** A reserved range consumes address-space layout, not physical RAM.
2. **Committed pages.** Anonymous mappings, heap growth, shared-memory objects, and stack pages require physical frames in the current implementation.
3. **Application/display buffers.** Window frames and display surfaces are separately bounded by owner and aggregate quotas.

Microsoft documents a 128 TiB default user-mode virtual address space for modern x64 processes. Linux's `RLIMIT_AS` is likewise defined as a limit on process virtual address space rather than a small fixed heap size. These systems do not equate a virtual range with resident physical memory.

References:
- [Microsoft Learn — Virtual Address Space in 64-bit Windows](https://learn.microsoft.com/en-us/windows/win32/winprog64/virtual-address-space)
- [Linux man-pages — getrlimit(2), RLIMIT_AS](https://man7.org/linux/man-pages/man2/setrlimit.2.html)

## Decision

Adopt the resource profile in Brief 033 Section 4.8:

| Resource | Per-process / per-object limit | System / session limit |
|---|---:|---:|
| User heap commitment | 16 GiB per process | 32 GiB aggregate |
| Private anonymous mappings | 1 GiB per process; 128 mapping descriptors | 16 GiB aggregate |
| Combined dynamic user commitment | — | 56 GiB (heap + mappings + shared memory) |
| Shared-memory object | 512 MiB | 8 GiB aggregate across 16 objects |
| Shared virtual arena | 8 GiB virtual range | Per process |
| Private mapping arena | 32 TiB virtual range | Per process |
| Initial user stack | 8 MiB per process | Committed on process start |
| Display surface | 256 MiB per surface | 1 GiB per process; 3 GiB system-wide |
| Window buffer | 256 MiB per window | 1 GiB per session; four windows in DESK-03 |
| Scheduler slots | — | 32 total, including kernel workers |
| Shared-memory handles | 32 per process | Bounded by object table |
| Open user files | 128 per process | Bounded by scheduler slots |
| IPC mailbox | 64 fixed-size messages per process | Bounded by scheduler slots |

The system has no swap or page-out mechanism. Consequently:
- These numbers are hard safety ceilings, not guarantees that every process can commit the maximum at once.
- Physical page allocation is authoritative. If the free-page allocator cannot satisfy a request, the syscall or process creation must return a defined failure and leave accounting unchanged.
- Do not reserve the maximum 16 GiB heap, 1 GiB mapping, 8 GiB shared-memory, window, or display budgets during boot or process startup.
- The 8 MiB initial stack is an eager commitment in the present implementation. This is an explicit cost of process creation; do not silently convert the stack into a virtual-only promise without implementing and testing demand growth.
- The 56 GiB aggregate ceiling is a defensive ceiling above the individual 32 GiB heap, 16 GiB anonymous-mapping, and 8 GiB shared-memory category ceilings. It does not allocate or reserve 56 GiB.

The 32 TiB private mapping arena is a virtual reservation inside the current 47-bit user canonical range. It is not a 32 TiB physical-memory commitment. The shared arena is separate and remains below the mapping arena. Heap and private-mapping page-owner metadata vectors grow only as pages are committed and are released after rollback, unmap, or process teardown. The fixed shared-object frame table remains bounded to sixteen objects and uses approximately 16 MiB of kernel metadata at these limits.

The initial desktop remains limited to four application windows even though the per-session pixel budget supports four 256 MiB buffers. Increasing the window count is a separate product-policy change, not an accidental side effect of memory quota changes.

Do not increase QEMU's configured RAM as part of this resource-policy change. CI's QEMU memory is a test profile. The same binaries must fail safely at their logical or physical boundary under the configured test RAM.

## Alternatives considered

1. **Retain prototype limits.** Rejected because they prohibit ordinary desktop workloads, high-resolution windows, and useful process-local heaps.
2. **Use unlimited quotas.** Rejected because the kernel has fixed task tables, bounded metadata, no swap, and a finite physical page allocator.
3. **Treat virtual address space as committed memory.** Rejected because it confuses address-space reservation with physical backing and creates misleading resource guarantees.
4. **Increase QEMU RAM to hide quota failures.** Rejected because it makes CI less representative and masks logical-budget or cleanup defects.
5. **Reserve maximum capacity eagerly.** Rejected because it would consume memory even when applications do not use it.

## Consequences

- Existing quota tests must be updated to exercise exact new boundaries, overflow, allocation rollback, owner cleanup, and global accounting.
- Process launch and memory syscalls continue to allocate only requested pages.
- A low-memory QEMU or real machine may refuse process creation or a mapping earlier than the logical quota. This is correct if the failure is explicit and leaves no leaked frames, mappings, or accounting.
- Page-owner metadata for heap and private mappings is dynamically grown; the shared-object frame table remains statically bounded and contributes approximately 16 MiB of kernel metadata. Any later increase to shared-object count or object size must account for that footprint or move its frame table to dynamic storage.
- High-resolution display and window requests may now pass the logical limit but still fail due to available physical RAM; callers must handle the allocation error and preserve the previous frame/session state.

## Verification required before acceptance

- Host tests for the per-process heap, private mapping, display surface, shared-memory object, window, task, handle, descriptor, and mailbox boundaries.
- Failure injection proving partial allocations roll back and quota counters return to their exact pre-call values.
- Process exit, window close, shared-buffer revoke, and display teardown tests proving exact-once release.
- QEMU/OVMF runs at one, two, and four vCPUs with the configured RAM unchanged.
- Full formatting, host-side tests, freestanding userland build/ELF validation, Ring-3 integration, display framebuffer captures, input, power, storage, and reliability regression tests.

## References

- Brief 033 — Window system, compositor, and modern graphical terminal.
- ADR 0001 — Bounded anonymous user mappings.
- ADR 0007 — SMP user-process execution.
- ADR 0018 — Kernel-owned display composition.
- ADR 0020 — Userland window server and desktop session.
- `src/user_layout.rs`, `abi/user_mapping.rs`, `abi/shared_memory.rs`, `abi/display.rs`, `abi/window.rs`, `src/scheduler.rs`, and `src/memory.rs`.
