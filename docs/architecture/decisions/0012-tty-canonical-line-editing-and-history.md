# ADR 0012: Canonical TTY line editing and history

- **Status:** accepted
- **Date:** 2026-12-14

## Context

The console currently exposes canonical bytes through one TTY reader. The kernel owns the input buffer, echo, Backspace, Enter, blocking/wakeup, and cancellation lifecycle. The normalized keyboard queue already preserves key press/release events for future graphical consumers, but the canonical TTY queue previously accepted only character-producing presses.

Command recall is needed by both the normal user shell and the privileged recovery shell. Adding a temporary raw-key syscall would create a second input contract immediately before DESK-02.

## Decision

- Keep the existing canonical TTY as the sole owner of line buffering, line editing, echo, and history. The byte-oriented read ABI and single-reader gate remain unchanged.
- Continue publishing all normalized keyboard events to input::KEY_EVENTS.
- Fan out pressed Up and Down navigation events to the bounded TTY queue alongside character-producing key presses. Key releases and unrelated non-character keys do not become canonical text.
- Count queued navigation events in the same pending-event accounting as character input so a blocked reader is awakened. Queue capacity and overflow behavior remain bounded; IRQ producers do not block, allocate, or draw to the framebuffer.
- Keep a volatile ring of 16 entries, each bounded to the 256-byte canonical line capacity. Record non-empty submitted commands on Enter and suppress consecutive duplicates.
- Up navigates to older entries. Down navigates to newer entries; moving past the newest restores the exact unsubmitted draft that was present when history navigation began.
- Clamp navigation at both ends. Empty history is a no-op. Enter, reader cancellation, and a new read session reset the history navigation cursor.
- History is shared console state, not per-process state. Commands entered in the kernel recovery shell and the ring-3 user shell share it while the kernel remains running.
- Before replacing the visible line, erase its previous echo and redraw the recalled bytes without erasing the shell prompt. The terminal's wrapped-row Backspace behavior is sufficient for this bounded operation; arbitrary cursor movement and a general ANSI/VT parser are not introduced.
- Keep the form-feed clear operation separate from raw keyboard input. The shell's clear command uses the existing terminal output path.

## Alternatives considered

1. **Add a raw keyboard-event syscall for the shell.** Rejected because it creates another temporary input ABI and duplicates event ownership immediately before DESK-02.
2. **Move all line editing into userland.** Rejected because ring-3 currently receives canonical bytes, not individual navigation events; doing this would require a new terminal mode and input API.
3. **Extend the existing canonical TTY with bounded history navigation.** Selected because it reuses the established single-reader, echo, wakeup, and cancellation behavior without changing userland's read contract.

## Consequences

- The history survives shell restarts but not kernel restart. It is intentionally bounded and volatile.
- A single-reader TTY remains the synchronization boundary. There is no second consumer of the canonical input queue.
- The general normalized keyboard queue remains available for the later desktop input work.
- The terminal remains a basic framebuffer/serial console, not an ANSI-compatible terminal emulator. Editing is limited to Backspace and Up/Down recall.

## Verification

- Host tests cover draft restoration, bounded history, duplicate suppression, empty-history behavior, navigation boundaries, and editing after recall.
- QEMU tests drive Up/Down through the existing keyboard, IRQ, TTY, and canonical read path. The console test also exercises a recalled command and restoration of an unsubmitted draft.
- Existing one-reader, partial-read, wakeup, cancellation, and queue-overflow tests remain part of the relevant kernel/TTY CI suites.

## References

- src/tty.rs
- src/keyboard.rs
- src/input.rs
- src/terminal.rs
- abi/tty_history.rs


### Deferred queue-overflow diagnostic

The IRQ-side producer remains bounded: it only attempts the fixed-capacity queue push and updates the atomic dropped-event count. It never writes to the framebuffer or serial port. Process-context TTY dequeue compares the dropped count with the last reported count and emits `SHINU_TTY_EVENT_QUEUE_OVERFLOW` once for each newly observed count. The diagnostic therefore makes overflow observable without adding blocking or allocation to interrupt context.

The framebuffer cursor's wrap, line advance, and backspace-position rules are shared with a host-testable policy module. This covers redraw of long history replacements without clearing the prompt.
