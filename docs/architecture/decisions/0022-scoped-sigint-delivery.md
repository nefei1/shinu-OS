# ADR 0022: Scoped SIGINT Delivery for Terminal Foreground Commands

- **Status:** Accepted
- **Date:** 2026-12-23

## Context

The graphical terminal previously used Ctrl+Shift+C for selection copying and
sent a literal ETX byte for Ctrl+C. That byte was ordinary input data, so it
could be appended to a command rather than interrupting the shell or its
foreground child. The terminal already owns selection state and a clipboard
channel, while the shell owns the foreground child and pipeline process IDs.

A full POSIX signal subsystem, process groups, sessions, and job control are
outside the current desktop milestone.

## Decision

1. **Terminal shortcut:** Ctrl+C copies a non-empty scrollback selection. With
   no non-empty selection, it sends SIGINT to its direct child shell and clears
   the local command editor. Ctrl+Shift+V remains the paste shortcut.
2. **Process ABI:** SIGINT is the only supported process signal and has value
   `2`. A process may signal only one of its direct children. Each process has
   one pending-SIGINT bit; repeated sends coalesce until userland consumes it
   through `take_signal()`.
3. **Interruptible operations:** pipe reads/writes, child waits, and sleep
   return `-EINTR` when SIGINT interrupts the blocked operation. A blocked
   target is made runnable so it can observe the pending signal. CPU-bound
   programs must poll at safe points; the kernel does not inject an
   asynchronous user-context handler.
4. **Shell behavior:** at the prompt, the shell consumes SIGINT, discards the
   current input line, and sets status 130. While waiting for a foreground
   child or pipeline, it consumes SIGINT and forwards it to each direct child
   in that foreground command. Background children are not implicitly
   signaled.
5. **Language runtimes:** a runtime such as Python is responsible for mapping
   the consumed SIGINT to its native `KeyboardInterrupt` exception at a safe
   point. The kernel and shell provide delivery; they do not implement a
   language-level exception.

## Consequences

- This is not a general POSIX signal API: there are no process groups,
  sessions, signal masks, dispositions, handlers, or job-control semantics.
- Signal delivery is cooperative for running processes. The currently
  interruptible blocking operations are pipe I/O, child wait, and sleep; other
  blocking facilities may be extended deliberately when required.
- The direct-parent restriction keeps the API aligned with the current
  parent/child supervision model and avoids introducing process-group
  semantics prematurely.
- The Asterinas signal implementation was reviewed at revision
  `f25d7e84d85d28dcf97960d403882a56f1c635f9` for signal coalescing and
  interruptible-wait design. Shinu adopts only those relevant concepts, not
  Asterinas' full signal subsystem or POSIX surface.
