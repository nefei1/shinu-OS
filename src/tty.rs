use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU64, Ordering},
};

#[path = "../abi/tty_history.rs"]
mod history;

use self::history::CommandHistory;
use crate::{keyboard, scheduler, serial_write};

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
// Zero means unowned. User PIDs are never zero; u64::MAX identifies a
// kernel-context reader, which is not subject to user-process cancellation.
static READER_OWNER: AtomicU64 = AtomicU64::new(0);

fn reader_accepts_focus(reader_owner: u64, focus_owner: u64) -> bool {
    reader_owner != 0 && (focus_owner == 0 || reader_owner == focus_owner)
}

/// The canonical TTY receives a key only while its active reader owns focus,
/// or while focus has been released to the kernel/TTY environment.
pub(crate) fn accepts_keyboard_event(focus_owner: u64) -> bool {
    reader_accepts_focus(READER_OWNER.load(Ordering::Acquire), focus_owner)
}

struct ReaderGuard {
    owner: u64,
}

impl ReaderGuard {
    fn acquire() -> Result<Self, TtyError> {
        let owner =
            scheduler::current_process_id().map_or(u64::MAX, |process_id| process_id.as_raw());
        READER_OWNER
            .compare_exchange(0, owner, Ordering::Acquire, Ordering::Relaxed)
            .map(|_| Self { owner })
            .map_err(|_| TtyError::ReaderBusy)
    }
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let _ = READER_OWNER.compare_exchange(self.owner, 0, Ordering::Release, Ordering::Relaxed);
    }
}

/// Releases a console read abandoned by a terminated user process.
///
/// A cancelled task never unwinds its kernel stack, so `ReaderGuard::drop`
/// cannot run. The scheduler calls this from its process-context reaper only
/// after the owner CPU has switched away from the task.
pub fn release_reader_for_process(process_id: u64) {
    if process_id == 0 || process_id == u64::MAX {
        return;
    }
    if READER_OWNER
        .compare_exchange(process_id, u64::MAX, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        // Keep the gate closed while resetting the canonical buffer. Otherwise
        // a new reader could enter between releasing the owner and this write.
        unsafe {
            (*STATE.0.get()).reset_input();
        }
        READER_OWNER.store(0, Ordering::Release);
    }
}

/// Reads bytes from the shared canonical console.
///
/// Input is echoed while it is edited. A completed line, including its newline,
/// remains buffered across short reads. The one-reader gate remains held while
/// waiting, so another process cannot consume characters from the active read.
pub fn read(output: &mut [u8]) -> Result<usize, TtyError> {
    if output.is_empty() {
        return Ok(0);
    }
    if !keyboard::is_initialized() {
        return Err(TtyError::DeviceUnavailable);
    }

    let _reader = ReaderGuard::acquire()?;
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
            scheduler::wait_for_input(keyboard::has_pending_tty_event)
                .map_err(|_| TtyError::SchedulerUnavailable)?;
            continue;
        };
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
    let Ok(first) = ReaderGuard::acquire() else {
        return false;
    };
    let second = ReaderGuard::acquire();
    let busy = matches!(second, Err(TtyError::ReaderBusy));
    drop(second);
    let released = READER_OWNER
        .compare_exchange(first.owner, 0, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok();
    if released {
        unsafe {
            *STATE.0.get() = TtyState::new();
        }
    }
    drop(first);

    busy && released && ReaderGuard::acquire().is_ok()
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


#[cfg(test)]
mod tests {
    use super::reader_accepts_focus;

    #[test]
    fn canonical_tty_input_follows_the_active_reader_and_focus_owner() {
        const NO_READER: u64 = 0;
        const KERNEL_READER: u64 = u64::MAX;
        const SHELL_PID: u64 = 41;
        const APP_PID: u64 = 42;

        assert!(!reader_accepts_focus(NO_READER, 0));
        assert!(!reader_accepts_focus(NO_READER, SHELL_PID));
        assert!(reader_accepts_focus(KERNEL_READER, 0));
        assert!(reader_accepts_focus(SHELL_PID, 0));
        assert!(reader_accepts_focus(SHELL_PID, SHELL_PID));
        assert!(!reader_accepts_focus(SHELL_PID, APP_PID));
        assert!(!reader_accepts_focus(KERNEL_READER, APP_PID));
    }
}
