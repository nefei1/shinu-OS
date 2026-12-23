# ADR 0020: Userland window server and desktop session

- **Status:** proposed
- **Date:** 2026-12-20
- **Roadmap item:** DESK-03 — Window system, compositor, and graphical terminal
- **Implementation brief:** [Brief 033](https://github.com/nefei1/briefs/blob/main/shinu-os/briefs/033-window-system-compositor-and-graphical-terminal.md)
- **Depends on:** ADR 0007, ADR 0008, ADR 0012, ADR 0018, and ADR 0019

> Proposed architecture. Do not mark accepted until implementation and acceptance evidence confirm the contract.

## Context

DESK-01 provides a kernel-owned display coordinator and validated application surfaces. DESK-02 provides one process-level input focus and a bounded ordered input stream. Neither defines windows, z-order, pointer hit-testing, clipboard ownership, or a graphical terminal.

The desktop must preserve scanout ownership, process isolation, IRQ constraints, memory quotas, and the recovery console. The DESK-02 PR-head acceptance gate was rechecked against GitHub Actions: Build #1474 completed successfully, although the roadmap still records its earlier failure and needs reconciliation by the architect. Independent review of PR #55 remains pending. The separate post-merge Build #1475 AP power-transition failure remains a recorded integration follow-up, not a passing result or a DESK-03 implementation blocker under Brief 033.

## Decision

### Userland window server; kernel-owned scanout

A single userland desktop server owns window policy and software composition: hit-testing, z-order, decorations, per-window focus, pointer capture, cursor drawing, clipboard brokerage, and client lifecycle. It presents composed output through the existing DESK-01 API. The kernel display coordinator remains the sole physical scanout owner and recovery-console compositor. The server never receives a physical framebuffer address, GOP pointer, or writable scanout mapping.

Output surfaces use the revised DESK-03 capacity profile: at most 16 tiles, 256 MiB per surface, 1 GiB per process, and 3 GiB system-wide, with a maximum of 128 system surfaces. The desktop server uses only as many tiles as the active mode requires. If the mode cannot fit, startup fails cleanly and preserves the recovery console.

### Exclusive display-service capability

While a graphical session is active, only its designated desktop server may call display syscalls 44–47. Add a narrow versioned capability to process launch. The initial shell/session entry point may delegate it to one designated direct child. It is not inherited by arbitrary descendants, cannot be obtained by guessing a PID, and is checked against live process identity on every display operation.

Revocation is part of process-context teardown and occurs before ownership transfer. Server failure removes its surfaces, revokes ownership, and restores the kernel console. Existing non-desktop display behavior and explicit host-test ownership remain defined.

### Window and application model

The initial session supports at most four application windows and one top-level window per application process. Window IDs are generation-tagged and session-local. Each record includes live owner identity, bounded UTF-8 title, checked outer/client geometry, minimum size, visibility, z-order, focus, shared pixel-buffer registration, and accepted frame sequence. A client created without taking focus is inserted immediately below the currently focused window; focusing an existing window raises it to the top. This keeps initial-focus policy and visible stacking consistent even when application registration order differs from process launch order.

Pixel storage is capped at 256 MiB per window and 1 GiB per session, while the initial window count remains four. Creation and resize are transactional: validate and reserve replacement resources before publishing them. Failure preserves the existing window/frame. Stale generations, foreign senders, malformed requests, and quota violations fail closed.

The desktop server supervises its session tree. GUI sessions use an explicit descendant-termination policy separate from ADR 0008's ordinary detach-on-parent-exit behavior. Server teardown cancels session descendants through the existing owner-CPU/deferred-reaper path and releases IPC, pipe, mapping, and process resources. Ordinary processes retain ADR 0008 semantics.

### Window protocol and shared frame ownership

Add a versioned fixed-width ABI in abi/window.rs and typed userland wrappers. Messages fit the existing 64-byte IPC limit and define create, present, frame acknowledgement, title update, close, resize notification/acknowledgement, focus notification, and clipboard transfer. UTF-8 titles are limited to 64 bytes; title updates use sequence-tagged contiguous 30-byte chunks and are applied only after the complete title passes validation.

Clients create bounded shared-memory pixel buffers and grant the server read-only access. A present message identifies the window, buffer generation/frame sequence, and clipped damage rectangle. The server validates the live sender and grant, then composites only the registered damage region.

A client must not mutate a submitted frame until the matching acknowledgement. Resize validates and registers a new buffer before switching and revoking the old mapping. Closing or terminating a client revokes the mapping before releasing the window slot. IPC never carries raw pixel payloads.

### Input routing and event-loop wakeups

The server is the only process consuming the DESK-02 global input stream during a graphical session. It retains process-level focus, performs hit-testing, and routes keyboard events only to the active client. Pointer motion follows hover/capture rules; title-bar movement and resizing retain server capture until relevant buttons are released.

Mailbox pressure must not block the server. Pointer motion may be coalesced, but key/button transitions require explicit overflow state and later state resynchronization. Focus changes, close, and process exit invalidate events tagged with older window generations.

Add a scheduler-backed wait-any primitive for input, server IPC, and child/process-lifecycle notifications. The graphical terminal additionally waits for window IPC and shell-pipe readiness. Add nonblocking pipe-read/readiness so it can drain output after wakeup. Every source requires a race-free publish/check/park/wakeup protocol; timer polling and busy loops are not acceptable.

### Graphical terminal

The terminal is a normal window client. It does not read the kernel TTY or own display surfaces. It owns bounded editing, UTF-8 input, output parsing, scrollback, selection, and clipboard requests.

It creates bounded input/output pipes and starts sh.elf with pipe-backed stdin and stdout/stderr. Extend versioned spawn options without changing syscall numbers or version-1 behavior. Explicit pipeline descriptors override inherited terminal streams. EOF, backpressure, broken pipe, shell exit, and terminal shutdown have explicit cleanup behavior.

Support US English and Russian ЙЦУКЕН, including Shift, Caps Lock, punctuation, key release, and repeat. Convert Unicode scalar values to UTF-8 and edit only at code-point boundaries.

Replace the uppercase-only ASCII renderer with a bounded bitmap font covering printable ASCII and the required Cyrillic range. Implement a bounded ANSI/VT subset: SGR reset/bold/16 colours, cursor positioning, line erase, clear, CR/LF, and backspace. Decode UTF-8 incrementally across reads; malformed sequences use a visible replacement fallback without consuming a following valid byte, and a truncated scalar is flushed at stream EOF. Scrollback stores at least 2,000 logical lines within an explicit memory cap; the logical row count and scrollback viewport follow successful window resizes.

Selection and clipboard use a session-local broker. Clipboard text is UTF-8, capped at 1 MiB, and transferred through validated shared-memory grants. Single-line paste inserts without submitting. Multi-line paste always displays a preview and requires an explicit user choice before insertion or submission; it must never silently execute multiple commands.

## Alternatives considered

1. **Kernel-managed windows and per-application kernel surfaces:** rejected because this moves window policy and client lifecycle into the kernel and expands the trusted code surface.
2. **Unrestricted DESK-01 display access for clients:** rejected because applications could bypass z-order, visibility, focus, and close policy.
3. **Pixel payloads in IPC:** rejected because the 64-byte IPC limit is unsuitable for frame data; shared-memory grants provide bounded bulk transfer.
4. **Mutable buffers during composition:** rejected because concurrent mutation can produce inconsistent frames; frame acknowledgement defines ownership transfer.
5. **Polling input and pipes:** rejected because it wastes CPU and leaves lost-wakeup races unresolved; scheduler-backed wait-any is required.
6. **Turning the kernel TTY into the GUI terminal:** rejected because it couples the desktop to recovery-console semantics and risks changing the existing ABI.

## Consequences

The kernel remains the only physical scanout owner and retains recovery. Window policy and application composition remain in userland. The desktop server is a privileged session service and requires narrow display ownership, generation-safe lifecycle, and explicit descendant supervision. Shared-memory ownership, mailbox overflow recovery, and wait-any correctness are mandatory. The initial desktop is bounded to four windows, software rendering, one display mode, and a local single-user session. Resource ceilings follow ADR 0021 and Brief 033 Section 4.8; they are not pre-reservations and never override physical-memory exhaustion. The terminal provides a documented UTF-8/ANSI subset, not full Unicode shaping or full xterm compatibility.

## Verification required before acceptance

- Host tests for ABI layout, message validation, checked geometry, stale IDs, the revised 256 MiB/1 GiB window quotas, transactional replacement, and exact-once cleanup.
- Capability tests for unrelated, sibling, stale, and non-user callers; verify revocation and console fallback.
- Session tests proving GUI descendants terminate on server failure while ordinary parent-exit behavior remains unchanged.
- Shared-memory grant and frame-ack tests, including malformed messages, mailbox saturation, and process termination.
- Lost-wakeup tests for input, IPC, pipe readiness, and child lifecycle on one, two, and four CPUs.
- Terminal tests for UTF-8 boundaries, invalid sequences, keyboard layout/Shift/Caps behavior, ANSI limits, 2,000-line scrollback, selection, clipboard, and safe multi-line paste.
- QEMU/OVMF framebuffer capture assertions for two independent clients, stacking, movement, resize, cursor, focus, close/restore, terminal rendering, and failure recovery.
- Full applicable formatting, host, userland, and 1/2/4-vCPU QEMU/OVMF CI matrix, including the outstanding DESK-02 single-vCPU wait regression and existing power/storage/input/display/reliability regressions.

## References

- Brief 033 — Window system, compositor, and modern graphical terminal\n- ADR 0021 — Desktop resource-capacity and memory-commit budgets
- src/display.rs, src/input.rs, src/syscall.rs, src/scheduler.rs, src/process.rs, src/pipes.rs
- abi/display.rs and abi/input.rs
- ADR 0007, ADR 0008, ADR 0012, ADR 0018, and ADR 0019


## Implementation checkpoint — 2026-12-20

The feature branch now contains the main DESK-03 implementation:

- The kernel gates display-surface operations through a single display-service owner; the userland shell delegates that capability to one designated desktop-server child.
- GUI-session membership and session-leader teardown are tracked separately from ordinary parent/child detach semantics. The server uses a bounded wait-any loop for input, IPC, and child lifecycle notifications.
- The server composes up to four independent client windows through DESK-01 output surfaces. Clients use the versioned window IPC ABI and shared-memory grants for frame buffers, with generation checks and frame acknowledgements.
- The terminal is a separate client with pipe-backed shell stdin/stdout/stderr, nonblocking output draining, UTF-8 editing and rendering, US/Russian keyboard layouts, ANSI/VT handling, a resize-aware bounded scrollback viewport, selection, clipboard, and a visible multi-line content preview.
- Window titles support the full 64-byte UTF-8 limit through sequence-tagged chunks. Pointer hover is routed to the window under the cursor; server-side move/resize capture remains until all held buttons are released. Input overflow triggers an authoritative state resynchronization, and desktop startup rejects missing input devices rather than entering a ready-loop.
- The QEMU harness includes a two-client desktop scenario and framebuffer capture assertions for focus, stacking, movement, resize, context menu, terminal rendering/input, clipboard, paste preview, application close, and recovery-console restoration.

This checkpoint records implementation presence, not acceptance. The latest branch revision is under the full required CI matrix; the last completed run found formatting differences in the title-chunk implementation, which were corrected in a follow-up commit. Userland compilation succeeded in that run. No QEMU desktop acceptance pass, independent review, or ADR acceptance is claimed here. The ADR remains **proposed** until the complete required CI matrix and the remaining failure-path acceptance evidence are conclusive.
