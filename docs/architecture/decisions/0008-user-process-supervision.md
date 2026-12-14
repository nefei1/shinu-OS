# ADR 0008: User-process supervision and console multitasking

- **Status:** Accepted; implementation pending CI verification
- **Date:** 2026-12-14
- **Scope:** Direct-child process snapshots and cancellation, background external commands, stdin-at-EOF, privileged recovery-shell supervision, and a userland sleep primitive for deterministic sleeping-task tests

## Context

The ring-3 shell previously launched an external command and immediately waited for it. Although the scheduler supported pinned SMP user processes, the shell had no way to continue while a child ran, inspect child state, collect a selected completion, or request cancellation. The privileged recovery shell exposed only aggregate task counts.

The existing scheduler task array, generation-protected parent identity, stable non-reused ProcessId, owner-CPU pinning, wait/exit contract, and deferred reaper are the authoritative lifecycle model. The implementation must not introduce a second process table or job registry.

## Decision

1. **Direct-child authority.** An unprivileged process can inspect and request termination only for its direct children. Parent identity is matched by the complete TaskId generation; process IDs remain opaque, positive, monotonically allocated, and are not reused.
2. **Fixed, versioned ABI.** abi/process.rs defines a fixed-size ProcessSnapshot and SpawnOptions structure. Snapshot reads are non-consuming; completed children remain visible until wait consumes their status or parent exit detaches them under the existing contract.
3. **Asynchronous termination.** kill PID publishes a request; it does not claim synchronous completion. The owner CPU finalizes cancellation with Shinu status -125, clears stale wait registrations, detaches the cancelled process's children, and switches away. The process-context reaper then performs descriptor, pipe, IPC, shared-memory, mapping, heap, frame, and address-space cleanup under existing TLB/quarantine rules.
4. **Background stdin policy.** Background external commands receive stdin-at-EOF unless an explicit pipe endpoint is supplied. Foreground commands retain TTY inheritance. Stdout/stderr remain attached to the shared console, so output may interleave with the prompt.
5. **Bounded console interface.** The ring-3 shell provides command &, jobs, wait PID, wait, and kill PID. Background built-ins and pipelines remain unsupported. The privileged recovery shell exposes a global bounded task/process table through tasks and can request termination of any user process, including detached processes; it cannot terminate kernel threads.
6. **Existing lifecycle preserved.** Parent exit detaches live children, which continue and are reaped after termination. The scheduler remains fixed at eight task slots. No implicit init process, process groups, sessions, or POSIX signal delivery are introduced.
7. **Sleeping-task coverage.** Syscall 39 exposes the existing bounded scheduler sleep primitive through the userland runtime. It lets integration tests place a child in the Sleeping state and verify owner-CPU cancellation; it does not add a separate timer queue or alter task ownership.

## Alternatives considered

1. **POSIX signals and process groups — rejected.** Shinu has no signal delivery, process groups, sessions, or controlling-terminal model. Implementing those abstractions would be a separate subsystem, not a thin kill wrapper.
2. **Immediate cross-CPU resource destruction by the parent — rejected.** A parent cannot safely free a child's stack or address space while the owner CPU may still be executing it or while its CR3 remains active.
3. **Owner-CPU cancellation request plus deferred process-context reaping — selected.** This matches pinned-task SMP ownership, keeps interrupt paths bounded and non-blocking, and preserves TLB generation and quarantine invariants.
4. **Global unprivileged process listing — rejected.** Direct-parent authority is sufficient for the current single-user console model and avoids exposing unrelated tasks and kernel threads.

## Consequences

- A successful kill means that a request was accepted or the child had already exited; it does not mean the target has already stopped.
- Cancellation can be delayed by global-lock contention. Timer/reschedule/IPI handlers never spin on the kernel lock, allocate, perform VFS operations, or release resources.
- A task-table slot remains occupied while an unconsumed child completion is represented. Users must use jobs and wait to manage bounded capacity.
- Background output is intentionally not isolated from shell output. There is no terminal foreground transfer or asynchronous job-completion notification.
- Existing persistent JFS images with an older immutable userland bundle continue to run that bundle. This ADR does not weaken ADR 0004's non-overwriting bootstrap behavior; the new shell is validated on a fresh or explicitly prepared test image.

## Verification

The required verification suite covers host-side ABI-layout and shell-parser tests, userland ELF validation, and QEMU integration on one, two, and four CPUs. QEMU coverage includes background launch, non-consuming job inspection, wait status collection, stdin-at-EOF, quoted ampersands, malformed PID and unsupported background forms, direct-child authorization against self/parent/sibling/unrelated/reaped IDs, repeated cancellation, natural-exit versus cancellation races, running/sleeping/input/IPC/pipe/child-wait cancellation, TTY reader-gate reacquisition after cancelling a blocked input reader, cross-CPU ownership, task-table exhaustion and slot reuse through both spawn ABIs, pending cancellation after parent detachment, and privileged recovery-shell termination. Existing foreground pipeline, IPC, shared-memory, filesystem, boot, and SMP fault-injection regressions remain required. Results are recorded after the CI run.
