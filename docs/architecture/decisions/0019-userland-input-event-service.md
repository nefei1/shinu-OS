# ADR 0019: Userland input event service and process focus

- **Status:** proposed
- **Date:** 2026-12-19
- **Roadmap item:** DESK-02 — Userland keyboard and pointer event service
- **Implementation brief:** [Brief 032 — Userland keyboard and pointer event service](https://github.com/nefei1/briefs/blob/main/shinu-os/briefs/032-userland-input-event-service.md)
- **Depends on:** ADR 0007 — SMP user-process execution; ADR 0008 — User-process supervision and console multitasking; ADR 0012 — Canonical TTY line editing and history; ADR 0018 — Kernel-owned display composition and synchronous surface commits

> This ADR records the proposed DESK-02 architecture. It must be reconciled with implementation and acceptance evidence before it is marked accepted.

## Context

Shinu already has normalized PS/2 keyboard and pointer paths. `src/keyboard.rs` decodes translated set-1 scancodes into key codes, press/release state, modifiers, ASCII characters, and repeat information. `src/mouse.rs` decodes bounded three-byte packets into pointer deltas and button state. `src/input.rs` provides bounded SPSC queues for keyboard, TTY, and pointer events plus an atomic pointer snapshot. The canonical TTY consumes its dedicated `TTY_EVENTS` queue through the scheduler's lost-wakeup-safe input wait path.

The kernel does not yet expose a userland input API. Existing keyboard and pointer queues are global and have no process focus ownership, cross-device ordering contract, or overflow-recovery contract. Delivering these events directly to arbitrary user processes would allow background processes to consume input intended for another application. Reading hardware or invoking userland from an IRQ handler would violate the existing interrupt-context constraints.

DESK-01 establishes the kernel-owned display surface and scanout path. DESK-03 will add window policy and focus routing. DESK-02 therefore needs a small process-level focus primitive that can be consumed by the later window system without introducing a second display or input authority.

## Proposed decision

### Kernel-owned normalized event service

Keep hardware ownership in the kernel. Device-specific drivers decode PS/2 data and publish normalized events; IRQ handlers remain bounded and non-blocking. They must not allocate, block, acquire the global kernel lock, inspect user pointers, or call userland.

The userland interface is backend-neutral. It exposes key and pointer events, not PS/2 bytes, I/O ports, IRQ vectors, PIC/APIC details, or framebuffer addresses. A future USB HID backend must publish the same normalized event model without changing the user ABI.

### Ordered bounded ingress queues

Retain the existing bounded `KEY_EVENTS` and `POINTER_EVENTS` queues as the ingress queues. Add a shared monotonically increasing sequence number and a focus-generation stamp to each normalized event. Add a non-destructive queue peek operation and merge the two queue heads in process context by sequence number.

This preserves the order between keyboard and pointer events without adding a second asynchronous worker or duplicating every event into another queue. The current `TTY_EVENTS` queue remains independent and retains its canonical editing/history behavior.

The SPSC queue contract requires both PS/2 input IRQs to be routed to the BSP. Verify that invariant in the routing implementation and tests. If the two producer paths can execute concurrently on different CPUs, pin them to the BSP or replace the ingress queues with a bounded MPSC primitive; local interrupt masking alone is not cross-CPU synchronization.

### One focused user process

Maintain one kernel-owned focused user-process ID and a monotonically increasing focus generation. Only the focused process may read application events. Focus is process-level; DESK-03 may route events within a process to its focused window.

A process may set focus to itself, release focus to the kernel/TTY environment, or grant focus to one of its live direct children. A caller may change focus only when focus is unset, belongs to itself, or belongs to one of its direct children. This supports a shell/session parent switching among its applications while preventing unrelated processes from stealing focus.

Each event captures the focus generation at publication time. On focus transition, advance the generation. The reader discards events from earlier generations, so events queued for one application can never be delivered to the next application. A process that is not focused receives a permission error and cannot consume the global queue.

When the focused process exits, restore focus to its live parent if one exists; otherwise clear focus. Perform this in process-context teardown while parent identity is still available. Do not rely on Rust destructors after faults or forced termination.

### ABI and state recovery

Add fixed-width, versioned `InputEvent` and `InputInfo` structures in `abi/input.rs`, with asserted size, alignment, and field offsets. The event structure carries event kind, key flags/code/modifiers/ASCII value, pointer coordinates/deltas/buttons, a global sequence, and focus generation. The info structure carries device capability flags, whether the caller is focused, the current pointer and keyboard state snapshot, and the number of dropped events in the current focus generation.

Use syscalls 48–50:
- 48: query input information/state;
- 49: read one ordered event, with a nonblocking flag;
- 50: set process focus under the parent/direct-child policy.

All pointer-bearing syscalls validate the complete writable user range and exact ABI structure size/version before copying output. No user pointer is retained. Blocking reads reuse the existing scheduler input-wait protocol. Both keyboard and pointer event publication, and focus transitions, wake waiters so a blocked reader can observe new events or loss of focus.

Preserve the current drop-newest queue policy. If either ingress queue reports newly dropped events, return `-EOVERFLOW` once for that observed loss. The application then queries `InputInfo`, clears its local transient state, and reconstructs pressed keys, modifiers, pointer position, and buttons from the atomic snapshot. Key/button state must be updated even when event publication fails, otherwise a dropped release can leave an application stuck in a pressed state.

If no supported input device is available, event reads return `-ENODEV`. Pointer remains optional: mouse initialization failure must not disable keyboard or TTY input.

## Alternatives considered

1. **Let applications read hardware or receive IRQ callbacks.** Rejected because it exposes privileged device state, makes user processes responsible for interrupt context, and bypasses kernel ownership and validation.
2. **Give every process an independent event queue.** Rejected for the initial desktop because it requires a queue registry, per-process queue lifecycle, and a fan-out/dispatch path even though only one process should own focus at a time. Reconsider only if later product requirements require simultaneous independent input streams.
3. **Introduce a dedicated kernel input worker.** Rejected because it adds a scheduler thread, wakeup/queue lifecycle, and another failure mode before the current two bounded IRQ queues require it. The focused process can merge the two bounded ingress queues in process context.
4. **Use one global queue with unrestricted reads.** Rejected because any background process could consume input intended for another application.
5. **Use direct-parent focus authority with a generation-tagged global stream.** Proposed because it fits the existing process-supervision model, prevents unrelated focus theft, gives deterministic stale-event invalidation, and avoids a new global capability or per-process queue subsystem.

## Consequences

- The kernel remains the sole owner of device access and normalized event publication.
- Only one user process receives application input at a time; the existing TTY path remains independent.
- A session/shell parent can transfer focus among direct child applications. DESK-03 can map its focused window to the owning process without changing this process-level ABI.
- The global event queues remain bounded and allocation-free in IRQ context.
- Queue overflow is visible and recoverable through a state snapshot rather than silently leaving stale key/button state.
- The BSP/SPSC producer invariant becomes an explicit architectural constraint that must be verified.
- The first ABI is ASCII-oriented and PS/2-backed in implementation; it does not promise Unicode input, international layouts, USB HID, touch, or window-level focus.

## Implementation status

Implementation is in progress on feature branch `input-event-service-design`. The branch now contains the versioned ABI, kernel event ingress and focus policy, syscalls, userland wrappers, foreground-shell focus handoff, and QEMU integration coverage for keyboard/pointer delivery, queue overflow, sibling focus transfer, stale-generation filtering, blocked-reader wakeup, and focus restoration. The acceptance status remains **proposed** until the host and QEMU/OVMF suites run successfully and the resulting evidence is reviewed.

## Verification required before acceptance

- Host tests for ABI layout, event sequence merge, focus-generation snapshots, stale-event rejection, direct-child authorization, process-exit restoration, overflow reporting/state recovery, key/modifier snapshots, pointer state, and absent devices.
- QEMU/OVMF tests that inject keyboard press/release/modifier events and pointer movement/button transitions through QMP.
- Focus tests with two independent processes: only the focused child can read; unrelated processes are rejected; parent focus changes invalidate stale events; child exit restores parent focus.
- Blocking/nonblocking read tests, including no lost wakeup, focus-change wakeup, and device-unavailable behavior.
- Queue saturation tests that prove overflow is observable and state can be resynchronized without stuck key/button state.
- 1/2/4-vCPU tests that verify the BSP IRQ producer invariant and preserve existing APIC/PIC paths.
- Regression tests for canonical TTY input/history, DESK-01 display behavior, process supervision, and existing QEMU/OVMF suites.

## References

- Brief 032 — Userland keyboard and pointer event service
- `src/input.rs`
- `src/keyboard.rs`
- `src/mouse.rs`
- `src/i8042.rs`
- `src/tty.rs`
- `src/scheduler.rs`
- `src/syscall.rs`
- `abi/display.rs`
- ADR 0007 — SMP user-process execution
- ADR 0008 — User-process supervision and console multitasking
- ADR 0012 — Canonical TTY line editing and history
- ADR 0018 — Kernel-owned display composition and synchronous surface commits
