# ADR 0007: SMP user-process execution with serialized kernel entry

- **Status:** Accepted; implementation complete
- **Date:** 2026-12-13
- **Scope:** Pinned ring-3 task scheduling, shared kernel-entry serialization, per-CPU timers, cross-CPU wakeups, and remote TLB invalidation

## Context

ADR 0006 established the processor-local foundation and verified AP interrupt delivery, while intentionally leaving APs idle. The current scheduler and shared kernel services still assume one CPU. Enabling AP timers or allowing APs to touch the existing global scheduler directly would introduce races in task ownership, process lifecycle, memory management, filesystems, IPC, pipes, and input notification.

The first useful SMP execution milestone is concurrent user-mode execution, not concurrent execution inside arbitrary kernel services. A correctness-first global process-context lock provides a bounded transition from the existing single-CPU kernel without immediately converting every subsystem to fine-grained synchronization.

## Decision

### 1. Task ownership and per-CPU scheduling

1. Each scheduler-online CPU owns a bounded scheduler record: current task identity and generation, a runnable set, an idle return context, preemption-disable depth, reschedule-pending state, and local timer state.
2. Each task receives one stable logical CPU owner when it first becomes runnable. It remains pinned to that CPU until termination and safe reaping; migration and work stealing are not part of this milestone.
3. New user tasks are assigned deterministically to an eligible CPU with the lowest assigned/runnable load and a stable round-robin tie-break. Wakeups always return a task to its owner CPU.
4. A task may be Running on exactly one CPU and may be present in exactly one runnable set. Task generation and process-ID semantics remain unchanged.
5. Kernel threads, initial scheduler workers, and the privileged recovery shell remain BSP-owned. APs initially schedule ring-3 user processes only.
6. Each CPU uses its own task stack, FPU state, TSS RSP0, CR3, and idle context. Reaping waits until the owner CPU has switched away and address-space invalidation is complete.

### 2. Global process-context kernel lock

1. One non-reentrant global lock serializes process-context operations that access shared scheduler, process, memory, filesystem, IPC, pipe, TTY, or device-request state.
2. Ownership is recorded by logical CPU. Acquire/release uses Rust atomics with Acquire/Release publication and explicit recursion/ownership diagnostics.
3. Process-context acquisition may wait. While contended, it temporarily enables maskable interrupts so the CPU can service remote TLB and reschedule IPIs; it restores the caller's prior interrupt state after acquiring the lock.
4. The lock is acquired at outer process-context boundaries: user syscall dispatch, user-exception process teardown, and privileged recovery-shell command execution. Internal service helpers do not recursively acquire it.
5. The lock is released before a task parks, sleeps, waits for input, pipe capacity/data, IPC, child completion, or another task. The waiter reacquires it before inspecting or mutating shared state after wakeup.
6. The privileged recovery shell does not hold the lock while waiting for keyboard input; it holds it only while executing a command.
7. Boot-only initialization and self-tests before SMP scheduler activation retain their existing BSP-only contract.

The lock deliberately serializes kernel services; it does not claim simultaneous syscall or filesystem execution.

### 3. Interrupt and exception contexts

1. Hardware IRQ, timer, reschedule IPI, TLB IPI, NMI, and machine-check handlers never acquire or wait for the global lock.
2. Timer and reschedule paths perform at most one non-blocking lock attempt. On contention they publish a pending-reschedule flag and return the interrupted context unchanged.
3. TLB IPI handling performs only the requested local invalidation or CR3 reload, publishes its generation acknowledgement, and sends exactly one EOI. It does not allocate, block, access filesystems, write console output, or acquire the global lock.
4. IRQ-originated input notifications use bounded atomic/deferred publication. In particular, keyboard IRQ handling does not mutate the lock-protected scheduler task table.
5. NMI and machine-check paths remain terminal and lock-free. A fatal AP kernel exception remains terminal for that AP; a user-mode exception on an AP terminates only the faulting process.

### 4. Local timers and global clock

1. Every scheduler-online AP has an independently calibrated Local APIC scheduler timer. An AP is not scheduler-online until AP bring-up, timer calibration, local scheduler initialization, and the activation barrier all succeed.
2. AP calibration does not use or contend for the BSP-owned PIT channel 2 calibration resource. Calibration is bounded and uses the BSP-owned monotonic reference.
3. The BSP alone increments the global 100 Hz clock::ticks() counter. AP timer interrupts drive only their local quantum and reschedule checks.
4. A timer calibration or scheduler initialization failure excludes that AP from task assignment while preserving BSP and other eligible CPU operation.

### 5. Reschedule and TLB IPI protocol

1. The existing fixed IPI vector carries a bounded per-CPU request mailbox for reschedule and TLB invalidation while preserving the AP bring-up acknowledgement.
2. Request payload and generation are published before sending the IPI. The target uses acquire loads and publishes a matching acknowledgement with release ordering. Redundant reschedule requests are coalesced.
3. Shootdown initiators are serialized by the global kernel lock so one target mailbox cannot be overwritten by another in-flight request.
4. Address-space residency is tracked per CPU. The lock serializes CR3/current-task transitions with shootdown target selection.
5. Removing a mapping or revoking shared memory invalidates every CPU currently running the affected address space. The caller waits for the exact generation acknowledgement before reusing data or page-table frames.
6. A missing acknowledgement times out and quarantines affected resources. A timeout must never turn into premature frame reclamation.
7. Kernel-half mappings remain immutable after AP scheduler activation. PCID, INVPCID, lazy invalidation, and shootdown batching remain deferred.

### 6. Degraded operation

The BSP remains operational if an AP fails startup, timer calibration, or scheduler preparation. Failed or not-yet-active CPUs are never assigned tasks. Device interrupt routes remain BSP-owned.

## Alternatives considered

1. **Fine-grained subsystem locks immediately — rejected.** Converting the allocator, VFS, JFS, FAT32, pipes, IPC, shared memory, and process lifecycle before the first AP user task would enlarge the initial correctness surface substantially.
2. **One global lock for every context, including IRQ/IPI — rejected.** An interrupt can preempt the lock owner or be required to complete a remote operation. Waiting in interrupt context can deadlock the system.
3. **Coarse process-context lock with non-blocking interrupt paths — selected.** This provides concurrent user-mode execution while preserving a single serialized kernel-service boundary.
4. **Task migration and work stealing — deferred.** Migration adds stack, CR3, FPU, TSS, wait-queue, and wakeup ownership-transfer risks that are not necessary to demonstrate concurrent execution.

## Consequences

- Independent ring-3 processes can execute user instructions concurrently on the BSP and scheduler-online APs.
- Kernel services remain serialized. Syscall-heavy workloads may experience lock contention and increased latency; this is an intentional first-version trade-off.
- Blocking operations must suspend lock ownership before parking and reacquire it after wakeup. Missing even one such path can deadlock cross-CPU wakeup.
- Remote TLB invalidation is part of memory-safety correctness, not an optional optimization.
- Fine-grained locking is considered only after the SMP-02 correctness suite passes and measurements show that global-lock contention warrants a later stage.

## Verification requirements

The implementation is not complete until the following are demonstrated by host-side and QEMU integration tests:

- Two and four CPU boots preserve BSP recovery-shell and single-CPU behavior.
- At least two independent ring-3 workers make overlapping measurable progress on distinct CPUs.
- No task is simultaneously Running on multiple CPUs or appears in multiple runnable sets.
- Cross-CPU child wait/exit, IPC, pipe wakeup, input notification, and shared-memory revoke work without lost wakeups or stale ownership.
- Timer/reschedule handlers never spin on the kernel lock; a remote TLB IPI remains serviceable while another CPU waits to acquire the lock.
- TLB acknowledgements are generation-specific, and backing frames are retained until all required acknowledgements arrive.
- A deterministic QEMU fault-injection test suppresses one remote TLB acknowledgement while another CPU runs the affected address space; the revoke syscall returns a bounded error and the shared-object frames remain allocated and quota-charged.
- AP timer calibration failure and AP startup-timeout fault injection preserve BSP kernel-ready and shell-ready operation.
- A separate late-entry QEMU scenario delays the real AP entry function until after the BSP commits the AP's Failed state; the AP remains offline and BSP startup completes normally.
- Existing one-CPU, storage, filesystem, userland, input, exception, provisioning, and direct-UEFI regressions remain green.

**Implementation status:** complete. PR #40 merged the pinned ring-3 scheduler, serialized kernel entry, per-CPU timers, cross-CPU TLB shootdown, and quarantine-on-timeout. The merge commit is d0667f2ae172c3a360a5923697237a4412868cc0; the push-triggered Build #1063 completed with all 19 applicable jobs and the required-checks gate succeeding. CON-01 builds on this completed foundation; it does not change the accepted SMP ownership or locking model.
