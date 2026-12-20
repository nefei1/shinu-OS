# ADR 0020: Userland window server and desktop session

- **Status:** proposed
- **Date:** 2026-12-20
- **Roadmap item:** DESK-03 — Window system, compositor, and graphical terminal
- **Implementation brief:** [Brief 033](https://github.com/nefei1/briefs/blob/main/shinu-os/briefs/033-window-system-compositor-and-graphical-terminal.md)
- **Depends on:** ADR 0007, ADR 0008, ADR 0012, ADR 0018, and ADR 0019

> Proposed architecture. Do not mark accepted until implementation and acceptance evidence confirm the contract.

## Context

DESK-01 provides a kernel-owned display coordinator and validated application surfaces. DESK-02 provides one process-level input focus and a bounded ordered input stream. Neither defines windows, z-order, pointer hit-testing, clipboard ownership, or a graphical terminal.

The desktop must preserve scanout ownership, process isolation, IRQ constraints, memory quotas, and the recovery console. The DESK-02 baseline also has an unresolved single-vCPU Ring-3 background-process/wait regression. DESK-03 implementation includes a targeted correction and regression coverage; the failed baseline run is not acceptance evidence.

## Decision

### Userland window server; kernel-owned scanout

A single userland desktop server owns window policy and software composition: hit-testing, z-order, decorations, per-window focus, pointer capture, cursor drawing, clipboard brokerage, and client lifecycle. It presents composed output through the existing DESK-01 API. The kernel display coordinator remains the sole physical scanout owner and recovery-console compositor. The server never receives a physical framebuffer address, GOP pointer, or writable scanout mapping.

Output surfaces remain within DESK-01 quotas: at most four tiles, each within the existing per-surface limit, and within existing per-process and system-wide committed-storage limits. If the current display mode cannot fit, startup fails cleanly and preserves the recovery console.

### Exclusive display-service capability

While a graphical session is active, only its designated desktop server may call display syscalls 44–47. Add a narrow versioned capability to process launch. The initial shell/session entry point may delegate it to one designated direct child. It is not inherited by arbitrary descendants, cannot be obtained by guessing a PID, and is checked against live process identity on every display operation.

Revocation is part of process-context teardown and occurs before ownership transfer. Server failure removes its surfaces, revokes ownership, and restores the kernel console. Existing non-desktop display behavior and explicit host-test ownership remain defined.

### Window and application model

The initial session supports at most four application windows and one top-level window per application process. Window IDs are generation-tagged and session-local. Each record includes live owner identity, bounded UTF-8 title, checked outer/client geometry, minimum size, visibility, z-order, focus, shared pixel-buffer registration, and accepted frame sequence.

Pixel storage is capped at 4 MiB per window and 16 MiB per session. Creation and resize are transactional: validate and reserve replacement resources before publishing them. Failure preserves the existing window/frame. Stale generations, foreign senders, malformed requests, and quota violations fail closed.

The desktop server supervises its session tree. GUI sessions use an explicit descendant-termination policy separate from ADR 0008's ordinary detach-on-parent-exit behavior. Server teardown cancels session descendants through the existing owner-CPU/deferred-reaper path and releases IPC, pipe, mapping, and process resources. Ordinary processes retain ADR 0008 semantics.

### Window protocol and shared frame ownership

Add a versioned fixed-width ABI in abi/window.rs and typed userland wrappers. Messages fit the existing 64-byte IPC limit and define create, present, frame acknowledgement, title update, close, resize notification/acknowledgement, focus notification, and clipboard transfer.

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

Replace the uppercase-only ASCII renderer with a bounded bitmap font covering printable ASCII and the required Cyrillic range. Implement a bounded ANSI/VT subset: SGR reset/bold/16 colours, cursor positioning, line erase, clear, CR/LF, and backspace. Decode UTF-8 incrementally across reads; malformed sequences use a visible replacement fallback. Scrollback stores at least 2,000 logical lines within an explicit memory cap.

Selection and clipboard use a session-local broker. Clipboard text is UTF-8, capped at 1 MiB, and transferred through validated shared-memory grants. Single-line paste inserts without submitting. Multi-line paste always displays a preview and requires an explicit user choice before insertion or submission; it must never silently execute multiple commands.

## Alternatives considered

1. **Kernel-managed windows and per-application kernel surfaces:** rejected because this moves window policy and client lifecycle into the kernel and expands the trusted code surface.
2. **Unrestricted DESK-01 display access for clients:** rejected because applications could bypass z-order, visibility, focus, and close policy.
3. **Pixel payloads in IPC:** rejected because the 64-byte IPC limit is unsuitable for frame data; shared-memory grants provide bounded bulk transfer.
4. **Mutable buffers during composition:** rejected because concurrent mutation can produce inconsistent frames; frame acknowledgement defines ownership transfer.
5. **Polling input and pipes:** rejected because it wastes CPU and leaves lost-wakeup races unresolved; scheduler-backed wait-any is required.
6. **Turning the kernel TTY into the GUI terminal:** rejected because it couples the desktop to recovery-console semantics and risks changing the existing ABI.

## Consequences

The kernel remains the only physical scanout owner and retains recovery. Window policy and application composition remain in userland. The desktop server is a privileged session service and requires narrow display ownership, generation-safe lifecycle, and explicit descendant supervision. Shared-memory ownership, mailbox overflow recovery, and wait-any correctness are mandatory. The initial desktop is bounded to four windows, software rendering, one display mode, and a local single-user session. The terminal provides a documented UTF-8/ANSI subset, not full Unicode shaping or full xterm compatibility.

## Verification required before acceptance

- Host tests for ABI layout, message validation, checked geometry, stale IDs, quotas, transactional replacement, and exact-once cleanup.
- Capability tests for unrelated, sibling, stale, and non-user callers; verify revocation and console fallback.
- Session tests proving GUI descendants terminate on server failure while ordinary parent-exit behavior remains unchanged.
- Shared-memory grant and frame-ack tests, including malformed messages, mailbox saturation, and process termination.
- Lost-wakeup tests for input, IPC, pipe readiness, and child lifecycle on one, two, and four CPUs.
- Terminal tests for UTF-8 boundaries, invalid sequences, keyboard layout/Shift/Caps behavior, ANSI limits, 2,000-line scrollback, selection, clipboard, and safe multi-line paste.
- QEMU/OVMF framebuffer capture assertions for two independent clients, stacking, movement, resize, cursor, focus, close/restore, terminal rendering, and failure recovery.
- Full applicable formatting, host, userland, and 1/2/4-vCPU QEMU/OVMF CI matrix, including the outstanding DESK-02 single-vCPU wait regression and existing power/storage/input/display/reliability regressions.

## References

- Brief 033 — Window system, compositor, and modern graphical terminal
- src/display.rs, src/input.rs, src/syscall.rs, src/scheduler.rs, src/process.rs, src/pipes.rs
- abi/display.rs and abi/input.rs
- ADR 0007, ADR 0008, ADR 0012, ADR 0018, and ADR 0019


## Implementation checkpoint — 2026-12-20

This record remains **proposed**. The feature branch now contains a versioned 64-byte window-message ABI with sender/window/buffer-generation validation, checked damage rectangles, a bounded four-window manager, per-process one-window ownership checks, transactional frame updates, display-bound move/resize clamping, software title-bar/border/close-control rendering, and host-test coverage for those models.

The graphical-terminal foundation now includes UTF-8-aware editing and cursor movement, bounded command history, a 2,000-line scrollback ring, ANSI/VT parsing, US/Russian layout translation with Ctrl+Shift+Space switching, a bounded clipboard model, and explicit multi-line paste review state. These are reusable models and are not evidence of a running terminal application.

The following architectural obligations remain unimplemented and are not waived by this checkpoint: kernel-enforced exclusive display-service capability and revocation; session-leader descendant teardown; shared-memory frame grants and acknowledgement transport; a running desktop-server process and separate application clients; scheduler wait-any and nonblocking pipe readiness; terminal.elf and shell stdio integration; pointer capture/event resynchronization; QEMU framebuffer assertions and failure-injection coverage. ADR acceptance and DESK-03 completion are therefore not claimed.

The owner authorized DESK-03 implementation to proceed while the DESK-02 single-core Ring-3 PR-head regression remains unresolved. That authorization permits implementation work only; it does not convert the failed DESK-02 result into a pass or waive DESK-03 acceptance tests.
