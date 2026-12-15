# Technical debt register

This register contains concrete liabilities that create a measurable maintenance cost, reliability risk, or constraint on planned work. It is not a general TODO list.

## TD-001 — No aggregate quota across dynamic user-memory subsystems

- **Location:** `src/scheduler.rs` (`user_heap_pages`, `user_mapping_pages`, `shared_pages`, `dynamic_user_pages`); `src/user_layout.rs`; `abi/shared_memory.rs`; `abi/user_mapping.rs`.
- **Cause:** The heap and shared-memory object systems enforce separate global page ceilings. Each subsystem is bounded, but there is no aggregate counter covering all dynamic user backing pages.
- **Impact:** Their category limits can be consumed simultaneously. Adding another independently-quotaed subsystem would increase the total physical-memory commitment without a single system-wide ceiling. This makes resource-pressure behavior harder to reason about and can starve unrelated kernel allocations.
- **Priority:** medium.
- **Dependencies:** Anonymous user mappings (Architecture Brief 015).
- **Remediation direction:** Introduce one aggregate 64 MiB dynamic-user-page quota covering heap pages, anonymous mapping pages, and shared-object backing frames. Keep category-specific ceilings as additional limits. Count shared backing frames once per object, and update accounting only for frames actually retained or released.
- **Status:** resolved — aggregate accounting was integrated into `main` by PR #32 at `7cfa000f3b1bcf45b84cbd58b56f1dee8e99b567`. CI runs #741, #742, and #743 passed; the project owner confirmed independent review was completed before merge.

## TD-002 — Userland runtime overview contradicts allocator documentation

- **Location:** `README.md`, Initial userland runtime overview.
- **Cause:** Brief 014 added the `alloc` crate and a process-local global allocator, but the overview still stated that no allocator was required.
- **Impact:** The README described mutually contradictory runtime capabilities and could mislead contributors about available APIs.
- **Priority:** low.
- **Dependencies:** None.
- **Remediation direction:** Keep the runtime overview consistent with the bounded userland heap section.
- **Status:** resolved — the overview now documents `alloc` and the per-process heap allocator.

## TD-003 — FAT32-specific single-root VFS coupling

- **Location:** `src/vfs.rs`, `src/fat32.rs`, filesystem-facing syscall and shell adapters.
- **Cause:** The global mount cell, file/directory handles, identity registries, error mapping, and operation dispatch are directly typed to FAT32.
- **Impact:** A native filesystem cannot be mounted without duplicating or bypassing the VFS lifecycle. Such a bypass would risk regressions in process ownership, open-handle protection, CWD safety, and directory cursor guarantees.
- **Priority:** high.
- **Dependencies:** JFS v1 implementation (Architecture Brief 017).
- **Remediation direction:** Introduce a typed FAT32/JFS mounted-volume enum and backend-neutral file, directory, identity, and directory-entry contracts while preserving the existing syscall and userland ABI.
- **Status:** resolved on `jfs-native-filesystem`. Host-side JFS/VFS suites and the full QEMU regression workflow pass, including safe MBR/GPT provisioning, ring-3 filesystem operations, process teardown, CWD safety, and directory-handle lifecycle. A scheduler stack-layout/size defect that corrupted directory descriptors under deep filesystem calls was fixed by placing the embedded stack first with `#[repr(C)]` and increasing per-task kernel stack capacity to 64 KiB.

## TD-004 — Global kernel lock serializes process-context operations

- **Location:** `src/kernel_lock.rs` and the outer process-context entry paths, including syscall dispatch, user-exception teardown, and privileged shell command execution.
- **Cause:** The first SMP user-process execution stage uses one non-reentrant, IRQ-aware global lock to protect shared scheduler, process, memory, filesystem, IPC, pipe, TTY, and device-request state.
- **Impact:** User-mode instructions can execute concurrently on multiple CPUs, but kernel service operations remain serialized. Contention can increase syscall latency and limit throughput as concurrent process activity grows.
- **Priority:** medium.
- **Dependencies:** The SMP-02 correctness and QEMU regression suite.
- **Remediation direction:** Keep the coarse lock while it provides the simplest safe synchronization boundary. Consider fine-grained subsystem synchronization only after reproducible lock-contention and syscall-latency measurements demonstrate a material bottleneck under SMP-03.
- **Status:** planned — intentional performance trade-off; no correctness work is blocked by its replacement.

## TD-006 — No validated UEFI runtime reset path or BSP/AP quiescence protocol

- **Location:** `src/main.rs`, `src/smp.rs`, `src/scheduler.rs`, `src/interrupts.rs`, and the future UEFI runtime-services gate.
- **Cause:** The project pins Limine v12.11.3 and requests Base Revision 6, the EFI System Table, and the EFI memory map. Early BSP initialization now maps supported runtime descriptors through the physical-mode `SetVirtualAddressMap` transition and validates the converted Runtime Services table and `ResetSystem` entry point. The kernel still has no BSP-pinned firmware worker, lock-safe request/result handoff, bounded AP-quiescence acknowledgement/release protocol, or power-transition storage-flush gate.
- **Impact:** A shell task may execute on an AP, while UEFI Runtime Services must be called from BSP process context. Calling firmware directly from the current shell or stopping APs without a verified release path could leave the machine in an unsafe partially quiesced state. Consequently, guest `reboot` and `poweroff` remain explicitly unavailable; host-side QEMU relaunch is not a guest reset.
- **Priority:** high.
- **Dependencies:** ADR 0009 runtime-services mapping, ADR 0014 reset/shutdown gate, and CON-03.
- **Remediation direction:** Add a BSP-pinned process-context worker and lock-safe request/result handoff; implement generation-tagged AP-quiescence acknowledgements with timeout release; gate the transition on successful writable-root flush; and prove real QMP reset/shutdown events without host-side process termination.
- **Status:** open — blocks completion of CON-03 power-control acceptance. ADR 0014 documents the safety gate but does not implement firmware reset or shutdown.

## TD-005 — No persistent intent/recovery protocol for compound file publication

- **Location:** `src/vfs_publication.rs`, `src/vfs.rs`, JFS and FAT32 rename/removal metadata paths.
- **Cause:** Replacing an existing file uses several runtime namespace operations (backup rename, staged rename, optional rollback, backup removal) under the VFS lock. The protocol classifies operation results by inspecting current path state, but it does not persist an operation-intent record that can be reconciled after a kernel crash or power loss.
- **Impact:** A reset or storage failure can leave a staged file, backup, or incomplete backend metadata state that is not automatically reconciled at next boot. Runtime serialization and rollback do not provide power-loss atomicity.
- **Priority:** medium.
- **Dependencies:** Future storage-reliability work; no current CON-02 runtime guarantee depends on reboot recovery.
- **Remediation direction:** Design a persistent, backend-aware operation-intent/recovery protocol and validate its ordering against JFS journaling and FAT32 metadata semantics before promising automatic reboot reconciliation.
- **Status:** planned — explicitly deferred; CON-02 does not claim crash-atomic replacement or automatic post-reboot recovery.
