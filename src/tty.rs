use core::cell::UnsafeCell;

#[path = "../abi/tty_history.rs"]
mod history;

use self::history::CommandHistory;
use crate::{input, keyboard, scheduler, serial_write};

pub const LINE_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TtyError {
    DeviceUnavailable,
    ReaderBusy,
    SchedulerUnavailable,
}

struct TtyState {
    line: [u8; LINE_CAPACITY],
    line_length: usize,
    committed_length: usize,
    read_offset: usize,
    history: CommandHistory,
}

impl TtyState {
    const fn new() -> Self {
        Self {
            line: [0; LINE_CAPACITY],
            line_length: 0,
            committed_length: 0,
            read_offset: 0,
            history: CommandHistory::new(),
        }
    }

    fn append_printable(&mut self, character: u8) -> bool {
        if self.line_length >= LINE_CAPACITY - 1 {
            return false;
        }

        self.line[self.line_length] = character;
        self.line_length += 1;
        true
    }

    fn clear_committed_line(&mut self) {
        self.line_length = 0;
        self.committed_length = 0;
        self.read_offset = 0;
        self.history.reset_navigation();
    }

    fn reset_input(&mut self) {
        self.line = [0; LINE_CAPACITY];
        self.line_length = 0;
        self.committed_length = 0;
        self.read_offset = 0;
        self.history.reset_navigation();
    }
}

struct TtyCell(UnsafeCell<TtyState>);

// SAFETY: The reader gate serializes all TtyState access. The IRQ producer
// touches only the keyboard queue and scheduler state, never this cell.
unsafe impl Sync for TtyCell {}

static STATE: TtyCell = TtyCell(UnsafeCell::new(TtyState::new()));
struct ReaderGuard {
    owner: u64,
}

impl ReaderGuard {
    fn acquire() -> Result<Self, TtyError> {
        let owner = scheduler::current_process_id()
            .map_or(input::TTY_READER_KERNEL_OWNER, |process_id| {
                process_id.as_raw()
            });
        input::acquire_tty_reader(owner)
            .then_some(Self { owner })
            .ok_or(TtyError::ReaderBusy)
    }
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let _ = input::release_tty_reader(self.owner);
    }
}

/// Releases a console read abandoned by a terminated user process.
///
/// A cancelled task never unwinds its kernel stack, so `ReaderGuard::drop`
/// cannot run. The scheduler calls this from its process-context reaper only
/// after the owner CPU has switched away from the task.
pub fn release_reader_for_process(process_id: u64) {
    if input::begin_tty_reader_cleanup(process_id) {
        // Keep the gate closed while resetting the canonical buffer. Otherwise
        // a new reader could enter between releasing the owner and this write.
        unsafe {
            (*STATE.0.get()).reset_input();
        }
        input::finish_tty_reader_cleanup();
    }
}

/// Reads bytes from the shared canonical console.
///
/// Input is echoed while it is edited. A completed line, including its newline,
/// remains buffered across short reads. The one-reader gate remains held while
/// waiting, so another process cannot consume characters from the active read.
fn tty_input_wait_ready(_: u64) -> bool {
    keyboard::has_pending_tty_event()
}

pub fn read(output: &mut [u8]) -> Result<usize, TtyError> {
    if output.is_empty() {
        return Ok(0);
    }
    if !keyboard::is_initialized() {
        return Err(TtyError::DeviceUnavailable);
    }

    let _reader = ReaderGuard::acquire()?;
    #[cfg(feature = "smp-test-hooks")]
    {
        let focus_owner = input::focus_snapshot().0;
        serial_write(b"SHINU_TTY_READER_READY pid=");
        crate::serial_write_u64_raw(_reader.owner);
        serial_write(b" focus=");
        crate::serial_write_u64_raw(focus_owner);
        serial_write(b"\n");
    }
    // SAFETY: READER_OWNER guarantees that this is the only reader and the
    // IRQ handler never accesses the TTY state.
    let state = unsafe { &mut *STATE.0.get() };

    loop {
        if state.read_offset < state.committed_length {
            let available = state.committed_length - state.read_offset;
            let count = available.min(output.len());
            output[..count]
                .copy_from_slice(&state.line[state.read_offset..state.read_offset + count]);
            state.read_offset += count;

            if state.read_offset == state.committed_length {
                state.clear_committed_line();
            }
            return Ok(count);
        }

        let Some(event) = keyboard::pop_tty_event() else {
            scheduler::wait_for_input(tty_input_wait_ready, 0)
                .map_err(|_| TtyError::SchedulerUnavailable)?;
            continue;
        };
        #[cfg(feature = "smp-test-hooks")]
        if event.state == crate::input::KeyState::Pressed
            && event.code == crate::input::KeyCode::Enter
        {
            serial_write(b"SHINU_TTY_ENTER_EVENT_RECEIVED\n");
        }
        if event.state != crate::input::KeyState::Pressed {
            continue;
        }
        match event.code {
            crate::input::KeyCode::Up | crate::input::KeyCode::Down => {
                let previous_length = state.line_length;
                let older = event.code == crate::input::KeyCode::Up;
                let committed_length = state.committed_length;
                if let Some(new_length) = state.history.navigate(
                    older,
                    &mut state.line,
                    &mut state.line_length,
                    committed_length,
                ) {
                    for _ in 0..previous_length {
                        serial_write(b"\x08 \x08");
                    }
                    serial_write(&state.line[..new_length]);
                }
                continue;
            }
            _ => {}
        }
        let Some(character) = event.character else {
            continue;
        };

        match character {
            b'\n' => {
                state.history.remember(&state.line[..state.line_length]);
                // The input buffer reserves its final byte for the newline.
                state.line[state.line_length] = b'\n';
                state.committed_length = state.line_length + 1;
                state.read_offset = 0;
                serial_write(b"\r\n");
            }
            0x08 => {
                if state.line_length > 0 {
                    state.history.reset_navigation();
                    state.line_length -= 1;
                    serial_write(b"\x08 \x08");
                }
            }
            b' '..=b'~' => {
                // Keep one byte available for Enter; excess printable input is
                // discarded until this line is committed.
                if state.append_printable(character) {
                    state.history.reset_navigation();
                    serial_write(&[character]);
                }
            }
            _ => {}
        }
    }
}

fn reader_gate_self_test() -> bool {
    const FIRST_OWNER: u64 = input::TTY_READER_KERNEL_OWNER;
    const SECOND_OWNER: u64 = input::TTY_READER_KERNEL_OWNER - 2;

    if !input::acquire_tty_reader(FIRST_OWNER) {
        return false;
    }
    let busy = !input::acquire_tty_reader(SECOND_OWNER);
    let released = input::release_tty_reader(FIRST_OWNER);
    if released {
        unsafe {
            *STATE.0.get() = TtyState::new();
        }
    }
    let reacquired = input::acquire_tty_reader(FIRST_OWNER);
    let released_again = input::release_tty_reader(FIRST_OWNER);

    busy && released && reacquired && released_again
}

/// Pure boundary checks for the fixed-size canonical line representation.
pub fn self_test_passed() -> bool {
    if !reader_gate_self_test() {
        return false;
    }

    let mut state = TtyState::new();
    for _ in 0..LINE_CAPACITY - 1 {
        if state.line_length >= LINE_CAPACITY - 1 {
            return false;
        }
        state.line[state.line_length] = b'a';
        state.line_length += 1;
    }

    // A further printable character is rejected while the newline slot remains
    // reserved at the end of the canonical line buffer.
    if state.append_printable(b'b') || state.line_length != LINE_CAPACITY - 1 {
        return false;
    }

    // The final slot remains available for the line terminator even when the
    // maximum number of printable bytes has been accepted.
    state.line[state.line_length] = b'\n';
    state.committed_length = state.line_length + 1;
    if state.committed_length != LINE_CAPACITY || state.line[LINE_CAPACITY - 1] != b'\n' {
        return false;
    }

    let mut prefix = [0; 3];
    let count = (state.committed_length - state.read_offset).min(prefix.len());
    prefix.copy_from_slice(&state.line[..count]);
    state.read_offset += count;
    if count != 3 || prefix != [b'a'; 3] {
        return false;
    }

    let remaining = state.committed_length - state.read_offset;
    if remaining != LINE_CAPACITY - 3 {
        return false;
    }
    state.clear_committed_line();
    state.line_length == 0 && state.committed_length == 0 && state.read_offset == 0
}
