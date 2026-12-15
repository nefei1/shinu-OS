# ADR 0014: Gate guest reset and shutdown on a verified BSP transition path

- **Status:** accepted
- **Date:** 2026-12-15

## Context

**Implementation status:** ADR 0015's runtime mapping and converted `ResetSystem` pointer validation are implemented and exercised by OVMF boot tests in PR #43. The remaining safety gates in this ADR are not implemented; both shell commands remain disabled.

Brief 027 requires `reboot` and `poweroff` to invoke UEFI `ResetSystem` only after storage durability and CPU-quiescence conditions have been established.

The current kernel does not satisfy the required firmware or execution contract:

- `src/main.rs` now requests Limine Base Revision 6, the EFI System Table, and the EFI memory map, and validates the basic geometry and runtime attributes of the returned descriptors.
- Early BSP initialization now implements ADR 0015's physical-mode `SetVirtualAddressMap` transition, maps supported EFI runtime descriptors, validates the converted System Table and Runtime Services table, and retains a validated `ResetSystem` entry point. This does not enable power control: the BSP worker, lock-safe request/result handoff, AP-quiescence/release protocol, and storage-flush gate remain absent.
- Ring-3 tasks are pinned to scheduler-online CPUs. The first user shell can execute on an AP, while the privileged recovery shell remains on the BSP.
- Process-context kernel operations use a global kernel lock. The current scheduler has no dedicated BSP-pinned firmware worker with a request/wait contract that is safe while a user task is running on an AP.
- The fixed IPI handler acknowledges TLB invalidation and returns; it does not implement a bounded AP quiescence rendezvous with an acknowledgement and cancellation/release path.

Calling firmware directly from the user shell's current CPU, assuming an IPI was delivered, or attempting to stop APs without a verified restoration path could leave the machine in a partially quiesced state or invoke firmware from an unsupported context.

## Decision

1. Keep guest reset and shutdown disabled until the complete firmware and CPU-transition prerequisites are implemented and verified.
2. Reserve `reboot` and `poweroff` as shell built-ins in both the ring-3 shell and privileged recovery shell. Until enabled, each command must report that the operation is unavailable and that no state was changed.
3. Do not expose a system-power syscall or any UEFI runtime-service pointer to ring-3 while the operation is disabled.
4. Do not call UEFI Runtime Services from the current shell task, an AP, an interrupt handler, or a timer context.
5. Enable these commands only after all of the following exist:
   - A complete Limine Base Revision 6 runtime-services mapping: validated EFI descriptors, mapped runtime code/data with correct attributes, a verified `SetVirtualAddressMap` handoff, and converted Runtime Services pointers consistent with ADR 0015, which supersedes ADR 0009's transition details.
   - A dedicated firmware-runtime gate and a BSP-pinned process-context worker.
   - A bounded request/result handoff from an authorized user task to that BSP worker that does not wait while holding the global kernel lock.
   - A generation-tagged AP quiescence rendezvous. Each AP must acknowledge that it has entered the quiescent state; a timeout must release every AP that did acknowledge and restore normal scheduling where safe.
   - A kernel-owned, non-inheritable capability granted only to the initial interactive shell, rejection of child/background requests, and refusal while other user processes remain active.
   - A storage boundary that proves synchronous I/O is complete and performs a supported device flush for writable roots before quiescence.
   - QEMU/OVMF tests that observe a real guest reset followed by a fresh boot, and a real QEMU shutdown state/event. Host-side process termination/relaunch is not evidence of either operation.
6. If any prerequisite is unavailable, the command must fail before changing scheduler or CPU state.

## Alternatives considered

### Call `ResetSystem` directly from the current shell task

Rejected because the shell can execute on an AP and UEFI Runtime Services are restricted to BSP process context.

### Send a stop IPI to every AP and immediately call firmware

Rejected because IPI delivery is not proof that an AP has reached a safe state. There is no current acknowledgement/release protocol or safe BSP worker handoff.

### Permit reset only from the privileged kernel shell

Rejected as an incomplete workaround. It would not satisfy the normal-shell contract and would still lack the runtime-services mapping and AP-quiescence prerequisites.

### Add an ACPI reset or S5 fallback

Rejected because the project has no accepted generic ACPI power-management contract for this stage. This requires separate design and validation.

## Consequences

- The two command names are discoverable, but both report an explicit unsupported result and do not change machine state.
- The current persistence tests remain host-side QEMU relaunch tests. They must not be described as guest reboot tests.
- The runtime-services and AP-transition work remains a blocking prerequisite for completing the power-control portion of CON-03.
- This ADR is a safety gate, not a claim that UEFI reset or shutdown is implemented. It must be superseded when the full contract above is delivered and verified.
