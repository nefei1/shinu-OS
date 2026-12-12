# ADR 0001: Bounded private anonymous user mappings

- **Status:** Accepted
- **Date:** 2026-12-12
- **Implementation status:** In progress on `feat/bounded-anonymous-user-mappings`; implementation and integration tests are present, with CI verification pending.

## Context

The current `main` baseline (`b57a86bc2a9a2ed1c611f536f2b11429c6a4d269`) provides ring-3 processes with an 8 MiB private append-only heap through syscall 29. The Rust userland allocator can reuse freed blocks, but the kernel does not release heap pages before process termination.

The kernel also provides shared-memory objects (syscalls 21–26). Those objects have explicit handles, grants, revocation, and shared backing frames. They are the correct abstraction for cross-process sharing, but they are unnecessarily coupled for memory that should remain private to one process.

A separate private mapping facility is therefore needed for independently-lived application arenas and temporary buffers. It must preserve the kernel's bounded metadata and explicit page ownership model.

## Decision

Add a bounded private anonymous mapping subsystem with these initial constraints:

- A dedicated, reserved per-process virtual-address arena, separate from the shared-memory arena, heap, guards, ELF segments, and stack.
- Kernel-selected first-fit virtual addresses; applications cannot supply fixed virtual or physical addresses.
- Eagerly allocated, zero-filled 4 KiB pages.
- Read-only or read-write user mappings; every mapping is non-executable.
- At most 16 live mappings and 4 MiB of anonymous mapped pages per process.
- A 16 MiB category quota for anonymous mappings across the system.
- Syscall 30 maps a region; syscall 31 unmaps one complete region. Partial unmapping is not supported initially.
- Fixed-capacity task-owned descriptors and physical-page ownership records; no kernel-heap allocation in mapping paths.
- Transactional mapping with rollback. If cleanup cannot establish that a frame is no longer mapped, retain its ownership and quarantine the descriptor rather than release a potentially mapped frame.
- A 64 MiB aggregate quota across all dynamic user backing pages: private heap pages, anonymous mapping pages, and shared-memory object frames. Shared object backing frames are charged once per object, not once per process mapping. Existing per-subsystem limits remain as additional ceilings.

The implementation must preserve the existing 32 MiB heap category limit and 32 MiB shared-object category limit. The new anonymous category limit is 16 MiB. The aggregate 64 MiB ceiling prevents the sum of category maxima from becoming an implicit 80 MiB commitment. Physical memory and page-table allocation may still fail before a quota is reached.

## Alternatives considered

### Extend the process heap with a shrink operation

This is the smallest change for returning unused tail pages, but it does not provide independently-lived regions or allow an application to release one arena while retaining other allocations. It solves heap reclamation, not private virtual-memory mapping.

### Reuse shared-memory objects for private buffers

This avoids a new mapping subsystem, but requires every private buffer to consume an object record and process-local handle. It also entangles private allocation with grant, revoke, handle-generation, and shared-object lifetime semantics. Rejected because shared memory and private anonymous memory have different ownership models.

### Implement full POSIX mmap/munmap

This would add file-backed mappings, caller hints/fixed addresses, partial unmap and range splitting, protection changes, and broader compatibility obligations. Those capabilities are not required for the immediate userland need and would significantly enlarge the security and lifecycle surface. Deferred.

### Add a bounded private anonymous mapping API

Selected. It provides independent region lifetimes while keeping the first implementation eager, private, non-executable, fixed-capacity, and easy to account for. The API intentionally does not claim POSIX compatibility.

## Consequences

### Benefits

- Applications can allocate and release private page-backed regions independently of the global heap.
- Physical-page ownership is explicit and bounded.
- Zero-fill and NX-by-default reduce information-disclosure and executable-memory risks.
- Existing shared-memory semantics remain dedicated to actual cross-process sharing.
- The aggregate quota gives one system-wide bound across the three dynamic user-memory subsystems.

### Costs and limitations

- Fixed mapping and page-owner arrays consume kernel memory in every task slot.
- First-fit metadata scanning is linear in the fixed mapping count; this is acceptable at 16 descriptors.
- Eager allocation commits physical pages immediately; demand paging is deferred.
- Only whole-region unmap is supported; partial unmap and range splitting are deferred.
- The aggregate quota couples accounting across heap, anonymous mappings, and shared objects. Every successful allocation, rollback, quarantine, and teardown path must update it consistently.
- The 64 MiB aggregate ceiling is a bring-up policy and should be revisited only with measured memory-pressure evidence.
- Page-table pages are not charged to the dynamic user-data quota; the per-address-space page-table cap remains an independent hard limit.

## References

- Linux `mmap(2)` semantics for kernel-selected addresses, anonymous zero-filled mappings, and page-aligned regions: https://man7.org/linux/man-pages/man2/mmap.2.html
- Linux `munmap(2)` semantics and mapping lifetime: https://man7.org/linux/man-pages/man2/munmap.2.html
- Linux kernel page-table documentation, including allocation failure when page-table structures must be created: https://docs.kernel.org/mm/kernel-page-tables.html
- Intel 64 and IA-32 Architectures Software Developer's Manual, Volume 3A, sections 6.13 and 6.13.2: NXE activation and execute-disable page protection: https://cdrdv2-public.intel.com/843856/253668-sdm-vol-3a-dec-24.pdf
- Intel 64 and IA-32 Architectures Software Developer's Manual, Volume 2A, `INVLPG`: invalidates TLB entries for the page containing its operand: https://cdrdv2-public.intel.com/868140/253666-089-sdm-vol-2a.pdf



## Implementation tracking

- Implementation branch: `feat/bounded-anonymous-user-mappings`.
- Current state: virtual layout, descriptor policy helpers, scheduler ownership lifecycle, aggregate dynamic-page accounting, syscalls 30–31, userland wrappers, host policy tests, and QEMU integration coverage are implemented on this branch.
- CI run #719 is the current verification run; earlier runs exposed and drove fixes to formatting and test integration. The decision is not considered delivered until the latest revision passes all affected checks and receives independent review.
