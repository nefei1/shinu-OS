# ADR 0015: UEFI SetVirtualAddressMap physical-mode transition

- **Status:** accepted
- **Date:** 2026-12-15
- **Supersedes:** the physical/virtual transition mechanics in ADR 0009

## Context

ADR 0009 correctly selected Limine Base Revision 6 and the EFI System Table/EFI memory-map responses, but its instruction to call `SetVirtualAddressMap` through HHDM virtual addresses is incompatible with the UEFI runtime-service calling contract.

UEFI Specification 2.11 requires the `SetVirtualAddressMap` call to be made while the firmware runtime regions are mapped in physical mode. Limine Base Revision 6 exposes the EFI memory-map response through the HHDM; that pointer is a kernel virtual address, not an identity-mapped physical pointer. The kernel cannot assume that Limine has identity-mapped every runtime descriptor, the map buffer, or the call stack.

The initial Shinu implementation created the new virtual aliases and called the service through its new virtual function pointer. OVMF faulted while the firmware attempted to access a physical runtime address that was not mapped in Shinu's page tables. This is a contract error, not a QEMU timing issue.

## Decision

1. Retain the Limine Base Revision 6 discovery contract from ADR 0009. Validate the EFI System Table, EFI memory-map response, descriptor size/version, descriptor geometry, runtime flags, address ranges, and supported cache/protection attributes before mutating page tables.
2. Construct the final runtime virtual map and map every supported `EFI_MEMORY_RUNTIME` descriptor at its assigned virtual address. Preserve descriptor sizes, versions, cacheability, and RO/WP/XP semantics.
3. Before calling `SetVirtualAddressMap`, establish verified identity mappings for every runtime descriptor that participates in the transition. Use the same cache and permission policy for the temporary identity aliases and the new runtime virtual aliases. Keep any existing HHDM alias non-executable and ensure its write/cache policy does not conflict with the other aliases.
4. Allocate a physically contiguous map buffer in usable RAM, copy the complete virtual descriptor array into it, and identity-map the buffer. Allocate a dedicated 128 KiB physical-mode stack and identity-map it as writable, non-executable, write-back RAM. Validate that both allocations lie in writable non-runtime RAM before using them.
5. Call `SetVirtualAddressMap` exactly once from the BSP during early initialization, before AP release. Invoke the physical function pointer, pass the physical address of the identity-mapped map buffer, and switch to the identity-mapped stack for the call. Keep long mode and paging enabled; use the flat kernel selectors, a 16-byte-aligned stack, a clear direction flag, and the x86-64 UEFI calling convention. Disable interrupts for the bounded transition and restore the prior interrupt-enable state after cleanup.
6. Remove only the temporary identity mappings created by Shinu after the call returns. Do not remove mappings that predated the transition. The new runtime virtual aliases and the original HHDM mappings remain available.
7. After a successful return, validate the converted EFI System Table and Runtime Services table at their assigned virtual addresses, including their signatures, sizes, and CRCs. Verify that the System Table points to the expected converted Runtime Services table and that `ResetSystem` resolves inside a supported runtime-code descriptor. Future Runtime Services calls must use the converted virtual pointers; the `SetVirtualAddressMap` entry itself is not used as a post-transition service.
8. Keep the optional capability fail-closed. If any descriptor, identity mapping, scratch allocation, physical call, converted pointer, or table validation fails, do not publish `ResetSystem`; ordinary boot and the recovery console must remain usable.
9. This ADR does not enable guest reboot or shutdown. The BSP worker, firmware gate, caller capability, storage flush, AP quiescence/release protocol, and genuine QEMU reset/shutdown tests remain mandatory under ADR 0014.

## Alternatives considered

### Call SetVirtualAddressMap through the new virtual alias

Rejected. The UEFI call must occur with physical mappings. A virtual alias assigned in the map is not a substitute for the required physical-mode transition.

### Pass the Limine HHDM memory-map pointer directly

Rejected. The response pointer is a kernel virtual address. Passing it unchanged would make the firmware interpret a virtual pointer as a physical-mode address. Shinu instead passes a verified physical pointer to its own identity-mapped contiguous copy.

### Assume Limine supplies identity mappings for runtime memory

Rejected. The kernel must not rely on undocumented identity mappings. It creates and verifies the exact temporary mappings required for the call.

### Keep the identity aliases permanently

Rejected for mappings created solely for the transition. They are removed after the call returns; pre-existing mappings are preserved. The dedicated runtime virtual aliases remain mapped for future firmware calls.

## Consequences

- Runtime initialization has a bounded physical-mode transition and no longer assumes that HHDM virtual addresses are valid physical-mode pointers.
- Page-table changes are explicit and validated. Unsupported physical ranges or memory attributes disable only the optional UEFI runtime capability.
- The firmware call runs on the BSP before AP release with a dedicated identity-mapped stack and map buffer.
- Runtime Services after the transition use the converted virtual addresses. This does not relax ADR 0014's requirements for a BSP-pinned worker, a lock-safe request/result path, storage durability, or AP quiescence.
- OVMF tests must cover the real `SetVirtualAddressMap` transition on both hybrid ISO and direct-disk boot paths, at 1, 2, and 4 vCPUs. A host-side QEMU restart is not evidence of a guest reset.

## References

- [UEFI Specification 2.11 — Runtime Services](https://uefi.org/specs/UEFI/2.11/08_Services_Runtime_Services.html), especially `SetVirtualAddressMap` and the x86-64 runtime-service calling convention.
- [Limine protocol — EFI System Table and EFI Memory Map](https://github.com/limine-bootloader/limine-protocol/blob/trunk/PROTOCOL.md).
- [Limine Rust crate 0.6.5 — Base Revision and supported requests](https://docs.rs/limine/0.6.5/limine/).
- [ADR 0009 — UEFI Runtime Services after Limine handoff](0009-uefi-runtime-services-after-limine-handoff.md).
- [ADR 0014 — Gate guest reset and shutdown on a verified BSP transition path](0014-gated-guest-reset-and-shutdown.md).
