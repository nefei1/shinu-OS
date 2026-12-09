# User-space terminal I/O

**Status:** Architecture brief for the next implementation feature  
**Target:** `feat/user-console-io` based on `main`, x86_64, single CPU

## Objective

Give ring-3 applications a usable console: standard input, standard output, standard error, canonical keyboard input, and scheduler-backed blocking reads. Reuse one terminal input path for the existing kernel shell and user processes.

This is the next dependency for a user-space shell. It closes the current gap between "the kernel can execute an ELF process" and "an application can interact with its user".

### In scope

- A small TTY/line-discipline layer above the existing PS/2 character queue.
- Stable standard descriptors `0`, `1`, and `2`.
- Blocking canonical reads, line editing, echo, and bounded buffering.
- An explicit scheduler wait state and keyboard-event wakeup.
- Refactoring the kernel shell to use the same TTY input path.
- QEMU integration tests for interactive ring-3 input and descriptor compatibility.

### Out of scope

- Background jobs, process groups, sessions, job control, signals, and multiple virtual consoles.
- Non-canonical/raw mode, termios configuration, input history, Ctrl+C handling, and Unicode input.
- Serial-port input, PTYs, pipes, sockets, IPC, dynamic linking, shared libraries, and a user-space shell.
- Replacing the current `int 0x80` calling convention or changing the ELF loader.

## Current state

The baseline is `main` at commit `bc36f436` after PR #5 (FAT32-backed ELF64 user processes) was merged. Its Build workflow run #232 completed successfully. The initial ELF loader, user address spaces, task lifecycle, and file syscalls are therefore already part of the base branch.

Relevant implementation:

- `src/keyboard.rs` translates PS/2 set-1 scancodes and publishes ASCII characters to a 256-slot SPSC ring queue. `pop_char()` is the consumer API.
- `src/shell.rs` consumes that queue directly and implements its own echo, backspace, and command-line buffering. `exec <path>` runs a user process in the foreground and waits for it to exit.
- `src/terminal.rs` owns the framebuffer renderer. `serial_write()` in `src/main.rs` writes to COM1 and mirrors the same bytes to the framebuffer console.
- `src/syscall.rs` currently exposes: 0 exit, 1 console write, 2 open, 3 file read, 4 close, and 5 file write. User-buffer ranges are checked before kernel access and I/O lengths are bounded to 256 bytes.
- `src/scheduler.rs` has eight fixed task slots and states `Empty`, `Ready`, `Running`, `Sleeping`, `Waiting`, and `Terminated`. It already supports blocking task waits and wakes those waiters from the timer path, but has no input-wait state.
- Each user task currently has four file slots. Open returns the first available slot number, so file descriptors currently occupy values beginning at zero. Those values must move to make room for standard streams.
- `.github/workflows/build.yml` constructs a static ELF64 fixture that exercises the existing syscall ABI and file operations. It currently expects the first opened file to have descriptor 0.

Existing behavior to preserve: user-address validation, per-process descriptor ownership, automatic descriptor closure at process exit, VFS permissions, the 256-byte syscall bounds, console output mirroring, and foreground `exec`/wait behavior.

No project-root or nested `AGENTS.md` is present in the inspected branch tree.

## Alternatives considered

1. **Poll the keyboard directly inside syscall 3.** This is the smallest patch, but a process would wake and poll repeatedly, duplicate shell editing behavior, and consume scheduler time while waiting. It also leaves no reusable input abstraction.
2. **Add a shared TTY line discipline and event-driven wait/wakeup.** This reuses the current keyboard and terminal drivers, gives kernel and user programs one consistent interface, and uses the existing scheduler rather than creating a second input mechanism. This is the selected design.
3. **Introduce a user-space terminal server, device namespace, and IPC immediately.** This is a cleaner long-term service boundary, but Shinu has no IPC or user-space service bootstrap yet. Building those foundations just to deliver basic keyboard input would enlarge the change substantially and create premature abstractions.

The selected design is the smallest coherent step that unlocks interactive user applications without committing the OS to a future microkernel or device-server model.

## Proposed design

### 1. TTY ownership and responsibilities

Add a small `tty` module. Keep the existing boundaries:

- `keyboard` remains the PS/2 hardware/scancode driver and raw character producer.
- `tty` becomes the sole consumer of the keyboard character queue. It owns canonical line editing, pending completed-line bytes, and the blocking read contract.
- `terminal` remains the framebuffer renderer.
- The existing `serial_write()` remains the common console output path because it mirrors output to COM1 and the framebuffer.
- `syscall` validates user pointers and translates syscall arguments/results; it does not implement line editing.
- `scheduler` owns task wait state and wakeup. The keyboard interrupt path only signals that input became available.

Do not add heap allocation to the keyboard IRQ path. Do not render text, call VFS, or block from IRQ context.

### 2. Canonical input contract

The first TTY uses one global hardware console and canonical (line-buffered) input.

- Printable ASCII characters are appended to the current line and echoed.
- Backspace removes the last uncommitted character and emits the existing terminal backspace sequence.
- Enter commits the line, echoes a newline, and makes the line readable.
- The bounded line buffer is 256 bytes including the newline. Additional printable input is discarded until the line is committed; it must not overwrite memory or corrupt the next line.
- A zero-length read returns zero without waiting.
- A non-zero `read(0, buffer, length)` blocks until a complete line is available, then returns up to `length` bytes.
- When the caller's buffer is shorter than the committed line, the unread suffix remains buffered for subsequent reads. The newline is included in the byte stream.
- An empty line is a one-byte line containing newline.
- The initial implementation accepts only the characters already translated by the current US-ASCII PS/2 driver. It does not implement EOF or terminal control characters.

Only one console reader may be active at a time. The current shell runs foreground programs synchronously, so this is sufficient for the first interactive user process. A competing reader must fail deterministically with `-EBUSY`; it must not steal bytes from the active reader. Background input ownership can be redesigned with process groups later.

### 3. User ABI and file descriptors

Keep syscall numbers and existing calling convention stable. Reserve the conventional descriptor numbers:

| Descriptor | Meaning | Read | Write | Close |
| --- | --- | --- | --- | --- |
| 0 | Standard input (TTY) | Canonical input | `-EBADF` | `-EBADF` |
| 1 | Standard output (console) | `-EBADF` | Console | `-EBADF` |
| 2 | Standard error (console) | `-EBADF` | Console | `-EBADF` |
| 3–6 | Process-owned VFS files | According to open mode | According to open mode | Yes |

The four existing per-task file slots remain the resource limit. Translate an external file descriptor to its slot using `slot = fd - 3`; do not enlarge the table merely to account for standard streams.

Preserve the existing syscall ABI:

| Number | Operation | Contract |
| --- | --- | --- |
| 0 | `exit(status)` | Unchanged |
| 1 | `write(buffer, length)` | Compatibility shorthand for writing to descriptor 1 |
| 2 | `open(path, length, flags)` | Returns the first available descriptor in 3–6 |
| 3 | `read(fd, buffer, length)` | Descriptor 0 reads the TTY; descriptors 3–6 read files |
| 4 | `close(fd)` | Closes descriptors 3–6 only |
| 5 | `write(fd, buffer, length)` | Descriptors 1–2 write to the console; descriptors 3–6 write files |

Keep the existing 256-byte read/write limits, file open flags, negative error convention, and user-buffer permission checks. Validate the complete destination range as user-writable before reading from either TTY or VFS into it. Validate the complete source range as user-accessible before console or file output.

The console output for descriptors 1 and 2 must go through the same serial-plus-framebuffer path as kernel output. Output from multiple tasks must not interleave at byte granularity; use the existing single-CPU preemption protection around the bounded output operation, and never hold that protection while waiting for input.

### 4. Blocking and wakeup

Add a scheduler state such as `WaitingInput` and a narrow API for the TTY to park the current task until a translated keyboard character is available.

The wait protocol must be race-free:

1. With local maskable interrupts disabled, check whether the keyboard queue already contains input.
2. If it does, return to the TTY read loop without sleeping.
3. Otherwise mark the current task `WaitingInput`.
4. Execute the `sti; hlt` wait sequence so an interrupt arriving between the empty check and the halt cannot be lost.
5. On IRQ1, publish the translated character first, then notify the scheduler. The scheduler changes the single eligible `WaitingInput` reader to `Ready`.
6. The timer scheduler saves the interrupted syscall/kernel frame and eventually resumes the waiting task. The syscall then copies the completed line to the already-validated user buffer and returns to ring 3.

The IRQ handler must not call the VFS or draw to the framebuffer. It may only publish input and issue a bounded wake notification. Do not hold `PreemptionGuard`, a VFS lock, or another non-sleepable lock across the wait.

If the keyboard is unavailable, stdin returns `-ENODEV` rather than blocking forever.

### 5. Kernel shell integration

Refactor `shell::run` to obtain command lines through the same TTY line-reading service. Remove its duplicate direct use of `keyboard::pop_char()`, manual character echo, and separate backspace implementation.

Keep command parsing, prompt rendering, and command execution in `shell`. The TTY owns only character editing and byte delivery. This makes the TTY the single consumer of the SPSC queue and prevents kernel shell and user processes from implementing different keyboard semantics.

## Execution flow

For a user process calling `read(0, buf, n)`:

1. The ring-3 application enters vector `0x80`.
2. `syscall::dispatch` verifies the descriptor and validates the full writable user range.
3. `tty` checks its completed-line buffer. If empty, it waits using the scheduler protocol.
4. IRQ1 translates a PS/2 scancode and publishes the character. The interrupt path wakes the TTY waiter.
5. The scheduler resumes the task on its own kernel stack and in its own address space.
6. `tty` performs canonical editing until Enter is received, then returns at most `n` bytes.
7. Any remainder stays buffered. The syscall writes the byte count to the saved RAX slot and returns to ring 3.

For `write(1, buf, n)` or legacy syscall 1, the kernel validates the source range and sends the bytes through the common console output path. For `read/write(fd >= 3)`, the existing process-owned VFS path remains in use.

## Implementation sequence

1. Add the TTY module and its bounded line state. Keep the keyboard driver as a raw producer and make TTY the only consumer.
2. Add scheduler input waiting/wakeup and connect it to the IRQ1 event path. Prove the empty-check/park/wakeup ordering before wiring user syscalls.
3. Reserve descriptors 0–2, move file slots to descriptors 3–6, and update `open/read/write/close` dispatch while preserving syscall numbers.
4. Refactor the kernel shell to use the TTY service, removing its duplicate input editing.
5. Extend the QEMU ELF fixture and QMP test to exercise interactive stdin, standard output/error, and file descriptors after the renumbering.
6. Update the architecture overview and README only after the behavior is verified.

Keep these changes together as one user-console feature on the existing coherent development line; do not create a branch for each implementation substep.

## Verification and acceptance criteria

The feature is complete only when all of the following are verified:

- The existing QEMU shell tests still pass using the shared TTY path.
- A ring-3 ELF blocks on stdin, receives characters injected through QMP, handles backspace and Enter, and verifies the exact returned bytes.
- A read whose buffer is shorter than the input line returns a prefix; a subsequent read returns the remaining bytes including newline.
- Empty-line and maximum-length input cases do not overflow the TTY buffer.
- A waiting input task is not continuously requeued by timer ticks; other runnable tasks continue to make progress while it waits.
- Input arriving at the empty-check/park boundary is not lost.
- Syscall 1 and writes to descriptors 1 and 2 reach COM1 and the framebuffer console.
- The first four opened files return descriptors 3, 4, 5, and 6; a fifth open returns the existing descriptor-table-full error.
- File read/write, permission checks, close-on-exit, and invalid user-pointer tests continue to pass with the new descriptor numbering.
- Reads from stdout/stderr, writes to stdin, and attempts to close standard descriptors fail deterministically.
- The full current QEMU matrix, including modern-only and legacy-only VirtIO plus GPT fallback cases, remains green.

No quantitative performance claim is required for this capability. The meaningful baseline is functional: user processes currently have no keyboard stdin and the kernel shell owns the only consumer path.

## Risks and mitigations

- **Lost wakeup:** check queue state and publish `WaitingInput` with interrupts disabled; use the `sti; hlt` sequence and wake only after the character is visible.
- **Multiple readers:** enforce the initial single-reader contract and return `-EBUSY` for a competing reader. Do not silently let two tasks race on the SPSC queue.
- **Descriptor compatibility:** update the ELF fixture and every test that currently assumes descriptor 0 is the first open file. Keep syscall numbers stable.
- **Kernel/user output interleaving:** serialize bounded output on the current single CPU; never print from IRQ context.
- **Scheduler assumptions:** the current scheduler has no general idle thread. The implementation must verify that a blocked reader always has a safe runnable/idle path and must not assume that the two current self-test workers are a permanent scheduler design.

## Research references

- AMD64 System V ABI, process initialization and stack layout: https://course.ccs.neu.edu/cs3650sp23/l/02/x86-64-sysv-abi.pdf
- Linux kernel N_TTY documentation, canonical line discipline and bounded input handling: https://kernel.org/doc/html/latest/driver-api/tty/n_tty.html
- OSDev Wiki, blocking tasks and why event-based waiting is preferable to busy waiting: https://wiki.osdev.org/Blocking_Process

These references inform the ABI and line-discipline/waiting concepts. Shinu's first TTY remains a deliberately smaller, project-specific interface; it does not claim POSIX terminal compatibility.
