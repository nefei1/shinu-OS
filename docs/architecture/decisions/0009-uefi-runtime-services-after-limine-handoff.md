# ADR 0009: UEFI Runtime Services after Limine handoff

- **Status:** superseded in part by ADR 0015
- **Date:** 2026-12-14

> Supersession note (2026-12-15): ADR 0015 replaces this ADR's `SetVirtualAddressMap` physical/virtual transition details. The Limine Base Revision 6 discovery contract and narrow Shinu Switch firmware interface remain in effect.

## Context

Shinu is an x86-64 Rust `no_std` kernel booted by Limine. The kernel currently requests Limine Base Revision 3 and consumes the memory map, HHDM, ACPI RSDP, and SMP topology. It does not request the EFI System Table or EFI memory map and has no UEFI Runtime Services interface.

Shinu Switch needs to inspect UEFI boot variables and set the standard `BootNext` variable from Shinu. This must happen after Limine has exited UEFI Boot Services and while Shinu's own paging and SMP execution model are active.

Limine's current Rust crate 0.6.5 supports Base Revision 6 and exposes EFI System Table and EFI memory-map requests. Limine Base Revision 5 and later guarantee that EFI Runtime Services code/data and the EFI System Table structures that remain valid after ExitBootServices are mapped as reserved-mapped memory. The EFI memory-map response is suitable for constructing the virtual map, with the HHDM offset accounted for.

## Decision

- Use Limine Base Revision 6 for the Shinu kernel boot contract. Keep the Limine Rust crate, host tooling, and bundled EFI loader at mutually compatible pinned versions; validate the actual loader supports the requested revision before raising the kernel requirement.
- Request both the EFI System Table and EFI memory map from Limine. Treat missing responses, unsupported firmware, malformed descriptors, or invalid address ranges as an unavailable optional capability; ordinary Shinu boot must continue.
- Preserve the EFI Runtime Services code/data mappings and the System Table/runtime-service structures for the lifetime of the kernel. Do not return or repurpose their backing physical pages.
- During early BSP initialization, after Shinu's page tables and HHDM mappings are established and before APs are released, construct the runtime virtual map from the EFI memory descriptors and call `SetVirtualAddressMap` once. Use validated HHDM virtual addresses for runtime descriptors and preserve descriptor attributes and sizes. Verify the call result and the resulting Runtime Services table before publishing the capability.
- Expose only the narrow firmware operations required by Shinu Switch: bounded reads of boot variables/boot options and setting a validated `BootNext` value. Do not expose a generic arbitrary-variable write interface to ring-3 processes.
- Invoke Runtime Services only from the BSP in process context, serialized by a dedicated firmware-runtime gate. Never invoke them from interrupt, NMI, machine-check, AP, or timer context. Keep the gate separate from code that may block or schedule.
- If the runtime map cannot be established or firmware reports the service unsupported, report Shinu Switch as unavailable and leave normal boot, storage, and recovery operation unaffected.

## Alternatives considered

### Call Runtime Services through the physical addresses returned at handoff

Rejected because the kernel has enabled paging and does not guarantee identity mappings for every firmware runtime page. Calling physical function pointers without a verified mapping is unsafe.

### Keep the EFI System Table mapped only through the HHDM and skip SetVirtualAddressMap

Rejected as the general contract. A runtime virtual map gives firmware explicit virtual addresses for its runtime regions and avoids relying on unspecified identity-map assumptions. The HHDM mapping is the chosen virtual mapping basis, not a reason to skip the UEFI transition.

### Use a custom bootloader instead of Limine

Rejected for this feature. Replacing the bootloader would be a much larger project and is not required to obtain the EFI handoff data Limine already supports.

### Let ring-3 applications write arbitrary UEFI variables

Rejected because it would expose a broad firmware configuration surface to every user process. Shinu needs a small, validated boot-selection capability, not a general firmware-variable syscall.

## Consequences

- Shinu can use firmware boot variables after the Limine handoff without returning to UEFI Boot Services.
- Limine Base Revision becomes a compatibility requirement for the bootloader/kernel pair. Loader mismatch must fail the optional feature closed.
- The kernel must retain firmware runtime mappings, validate the EFI memory map carefully, and serialize runtime calls on the BSP.
- Runtime Services availability remains firmware-dependent. A successful Limine handoff does not guarantee that `SetVariable` is supported or writable.
- Firmware calls become a new privileged boundary and require dedicated host-side parser tests plus QEMU/OVMF integration and failure injection.
- This ADR does not promise Secure Boot, physical-hardware compatibility, or support for every UEFI implementation.

## References

- [Limine protocol — EFI System Table and EFI Memory Map](https://github.com/limine-bootloader/limine-protocol/blob/trunk/PROTOCOL.md)
- [Limine Rust crate 0.6.5 — Base Revision and supported requests](https://docs.rs/limine/0.6.5/limine/)
- [UEFI Specification 2.10 — Runtime Services](https://uefi.org/specs/UEFI/2.10/08_Services_Runtime_Services.html)
