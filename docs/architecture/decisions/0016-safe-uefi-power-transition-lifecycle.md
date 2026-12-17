# ADR 0016: Safe UEFI power-transition lifecycle

- **Status:** accepted — implementation merged in PR #44; PR CI run [#1316](https://github.com/nefei1/shinu-OS/actions/runs/49774425263) passed, and post-merge main run [#1318](https://github.com/nefei1/shinu-OS/actions/runs/49978375117) completed successfully. The integrated run passed all 23 applicable jobs; the unchanged shared CI-image job was skipped. Independent review was not recorded on the PR at acceptance time and remains a separate follow-up.
- **Date:** 2026-12-16
- **Supersedes:** ADR 0014's disabled-command gate after the acceptance criteria below pass

## Context

ADR 0014 deliberately kept guest reboot and shutdown disabled until the kernel could establish a complete, recoverable transition from ordinary process context to UEFI Runtime Services. ADR 0015 corrected the physical-mode `SetVirtualAddressMap` handoff and published validated virtual Runtime Services pointers, but did not make it safe to call `ResetSystem`.

The interactive user shell can execute on an AP. A user request therefore cannot call firmware directly. Nor is an IPI delivery sufficient evidence that another CPU has stopped executing ordinary kernel or user code. The request must also be serialized against process creation and storage mutation, and every AP that entered a quiescent state must have a verified restoration path if the transition is cancelled.

## Decision

### BSP firmware worker and caller handoff

1. Create one permanent kernel worker before scheduler start. Its scheduler affinity is BSP CPU 0. Only this worker may invoke UEFI Runtime Services after initialization. The idle worker checks the request mailbox and enters its scheduler wait state under the same serialization lock, so a request racing with sleep cannot be lost.
2. Keep the converted `ResetSystem` pointer private to the kernel. Neither shell receives a firmware pointer.
3. Give the initial interactive user shell a kernel-owned power capability exactly once. The capability is not inherited by children, background jobs, or later user processes. The privileged recovery shell has a separate kernel entry path and must execute on BSP.
4. Use a generation-tagged single-request mailbox with `IDLE → RESERVED → QUEUED → RUNNING → COMPLETING → IDLE` transitions. Publish the action and exact requester task identity before waking the worker. Reject duplicate/re-entrant requests and stale task generations. Keep the mailbox in `COMPLETING` until the exact requester consumes its published result; this prevents an immediate retry from overwriting the single result slot before the previous waiter observes it.
5. The requester enters a dedicated `WaitingPower` scheduler state and releases the global kernel lock before blocking. The worker wakes the exact requester generation after accepting the request and after publishing its result. The handoff deadline, total pre-firmware result deadline, and fallback wait intervals are finite; lock reacquisition is bounded and fails closed.
6. If the worker cannot accept a queued request before its deadline, cancel only while the mailbox remains `QUEUED`. Once the worker claims it, the requester must wait for the worker's bounded result or a fatal kernel state; it must not return to user code while a transition is still active.
7. If the worker remains in `RUNNING` beyond the total pre-firmware deadline, atomically enter a fatal state and keep admission closed. Publish `FIRMWARE_ENTERED` immediately before the ResetSystem call; from that point no guest-side timeout is applied. A firmware hang is detected by the external QEMU test deadline, not converted into an in-guest error.

### Admission and storage durability

1. The BSP worker acquires the global process-context lock before checking active user processes and closing the admission gate. The initial requester is excluded by exact task identity; any other live user process, including a background child, rejects the request.
2. Process creation and every VFS mutation path consult the same admission gate. The gate is closed while the transition is in progress and reopened on every recoverable failure.
3. After closing admission, release the global lock and run bounded VFS synchronization. Writable roots require a supported block-device flush. A read-only or unmounted root is accepted only when the block layer reports no unflushed writes.
4. Track block write generations across the flush. A changed generation or any remaining dirty writes rejects the transition. Distinguish VFS/device-lock timeout, unsupported flush, device flush failure/timeout, unavailable storage, and dirty-generation mismatch.
5. The VFS and block-device locks must be released before AP quiescence. No process may start and no user-originated storage mutation may pass the gate after it closes.

### AP quiescence and release

1. Start a monotonically increasing generation-tagged rendezvous with every online AP, not only CPUs eligible for scheduler task placement. The BSP is never part of the AP target mask.
2. An AP may enter the rendezvous only at an outermost interrupt, lock-release, or preemption safe point. It defers while nested in an interrupt, while holding or waiting for the global lock, or while local preemption is disabled.
3. Save the AP's local-APIC state, mask nonessential local vectors, publish the matching quiescent generation, and enter a minimal `sti; hlt` park loop. A parked AP does not execute scheduler, TLB, filesystem, or device work; the fixed-IPI handler ignores unrelated work while the AP is parked.
4. The BSP waits for every target AP to acknowledge the same generation before firmware entry. A missing acknowledgement triggers cancellation, not a best-effort firmware call.
5. Cancellation changes the shared phase to releasing, notifies every target AP, and waits for release acknowledgements. Each parked AP restores its saved local-APIC state before publishing release. A quiesce failure that occurred before APIC mutation is safely treated as not parked. Failure to restore an AP that entered the quiescent state is fatal: keep admission closed and halt the BSP rather than resume normal execution with an AP in an unknown state.
6. A successful transition does not release APs before firmware entry. If `ResetSystem` unexpectedly returns, keep APs quiesced and halt.

### Firmware call

1. Before entering firmware, the worker verifies it is on BSP, outside interrupt context, with preemption enabled and the global kernel, VFS, and block-device locks released.
2. Acquire a dedicated firmware-runtime gate so no other runtime-service path can overlap the call.
3. Disable interrupts and call the already validated, converted `ResetSystem` pointer using the requested UEFI reset type: cold reset for `reboot`, shutdown for `poweroff`.
4. A returned `ResetSystem` call is a fatal contract violation. Do not reopen admission or release APs.

## Error behavior

Recoverable failures return a stable negative status to the requesting shell and leave the machine usable after all acknowledged APs have been restored. These include unsupported firmware, unauthorized caller, an already active request, active user processes, worker unavailable/handoff timeout, kernel-lock timeout, distinct VFS and block-device lock timeouts, unavailable storage, unsupported flush, flush failure, device-completion timeout, dirty-generation mismatch, and AP-quiescence timeout.

An AP restoration failure, a worker result-handoff deadline expiry after the worker claims the request, or an unexpected return from `ResetSystem` is not recoverable. The kernel emits a serial fatal marker and halts with admission closed.

## Verification

The QEMU test suite must prove guest behavior, not host process behavior:

- OVMF direct-disk and hybrid-ISO boots at 1, 2, and 4 vCPUs.
- `RESET` QMP event with `guest=true`, followed by fresh kernel and user-shell boot markers.
- `SHUTDOWN` QMP event with `guest=true`, followed by QEMU's stopped state; host termination is cleanup only.
- User-shell requests from an AP and privileged recovery-shell requests from the BSP.
- Separate SeaBIOS boots at 1, 2, and 4 vCPUs verify that both shells reject `reboot` and `poweroff` as unsupported while remaining usable.
- A persistent JFS file survives a guest reset; first-run provisioning is not repeated; the EFI System Partition remains unchanged.
- A writable FAT32 Basic Data root is mounted independently of the EFI System Partition. A file written before an injected unsupported-flush failure remains available, then survives a successful retry and guest reset.
- Host-side storage-policy tests prove that writable roots always require a flush, while read-only or absent roots skip it only when no unflushed writes remain.
- Pipeline and background child processes cannot request power control. A live child causes the parent request to be rejected; after the child exits, a later request succeeds.
- Both user and privileged recovery shells receive the same typed recoverable storage errors through the shared coordinator.
- Admission probes prove that process creation, VFS mutation, and direct block writes are rejected while the gate is closed and that recoverable failures reopen admission.
- A virtio flush request-completion timeout is injected after queue submission; it prevents firmware entry, leaves online APs unquiesced, restores admission, and leaves the shell responsive.
- Separate AP safe-point probes hold the global kernel lock and maintain nested interrupt context. Each probe observes the matching IPI, defers acknowledgement at the unsafe point, and enters the rendezvous only after the lock/context is released.
- A fixed IPI delivered after cancellation is acknowledged without re-quiescing an AP from the cancelled generation.
- Fault injection covers worker-unavailable, worker-handoff timeout, worker result-handoff deadline expiry, kernel/VFS/block lock timeouts, storage unavailable, unsupported/failed/timed-out flush, dirty-generation mismatch, active-process refusal, unsupported firmware, duplicate request, AP-quiescence timeout with successful release, and AP-release timeout entering the fatal path.
- AP timeout diagnostics identify the request generation and missing CPU mask.

## Consequences

- The UEFI Runtime Services capability is usable only through one BSP-owned process-context path.
- Reboot and shutdown are serialized with process creation and storage mutation and are refused when durability or CPU state cannot be proven.
- The AP release protocol is deliberately fail-closed. A missing release acknowledgement is a fatal system condition, not permission to continue.
- The QEMU tests provide direct evidence of guest reset and shutdown through QMP. Host-side QEMU termination/relaunch remains only a persistence test.
- This ADR completes the safety gate from ADR 0014 only after all verification items pass in CI.

## References

- [UEFI Specification 2.11 — Runtime Services rules and ResetSystem](https://uefi.org/specs/UEFI/2.11/08_Services_Runtime_Services.html): Runtime Services re-entry restrictions; `ResetSystem` is a system-wide reset/shutdown service and is specified not to return.
- [Intel 64 and IA-32 Architectures Software Developer's Manual, Volume 3A — Local APIC](https://cdrdv2-public.intel.com/835754/253668-sdm-vol-3a.pdf): local interrupt sources and Local Vector Table state.
- [QEMU QMP Reference Manual](https://www.qemu.org/docs/master/interop/qemu-qmp-ref.html): guest-originated `RESET`/`SHUTDOWN` event flags and `-no-shutdown` behavior followed by `STOP`.


## Acceptance record

- PR #44 merged at `b8d917e4de1d888c06cb672788a610477f089937`.
- PR CI run #1316 passed its required QEMU/OVMF and SeaBIOS matrix.
- Post-merge main run #1318 passed all applicable checks, including OVMF direct-disk/hybrid-ISO at 1/2/4 vCPUs and Ring-3 single/modern/transitional integration.
- No PR review comments, review threads, or formal review records were present when the acceptance record was updated. Independent review remains pending; later findings must be tracked and reconciled, but do not invalidate the verified CI result.
