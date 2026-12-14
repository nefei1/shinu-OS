use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU64, Ordering},
};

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
}

impl TtyState {
    const fn new() -> Self {
        Self {
            line: [0; LINE_CAPACITY],
            line_length: 0,
            committed_length: 0,
            read_offset: 0,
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
            *STATE.0.get() = TtyState::new();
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
        let Some(character) = event.character else {
            continue;
        };

        match character {
            b'\n' => {
                // The input buffer reserves its final byte for the newline.
                state.line[state.line_length] = b'\n';
                state.committed_length = state.line_length + 1;
                state.read_offset = 0;
                serial_write(b"\r\n");
            }
            0x08 => {
                if state.line_length > 0 {
                    state.line_length -= 1;
                    serial_write(b"\x08 \x08");
                }
            }
            b' '..=b'~' => {
                // Keep one byte available for Enter; excess printable input is
                // discarded until this line is committed.
                if state.append_printable(character) {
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
    use super::*;

    #[test]
    fn history_navigation_preserves_the_unsubmitted_draft() {
        let mut state = TtyState::new();
        state.line[..5].copy_from_slice(b"first");
        state.line_length = 5;
        state.remember_submitted_line();
        state.line[..6].copy_from_slice(b"second");
        state.line_length = 6;
        state.remember_submitted_line();
        state.line[..7].copy_from_slice(b"working");
        state.line_length = 7;

        assert_eq!(state.navigate_history(true), Some(7));
        assert_eq!(&state.line[..state.line_length], b"second");
        assert_eq!(state.navigate_history(true), Some(6));
        assert_eq!(&state.line[..state.line_length], b"first");
        assert_eq!(state.navigate_history(true), None);
        assert_eq!(state.navigate_history(false), Some(5));
        assert_eq!(&state.line[..state.line_length], b"second");
        assert_eq!(state.navigate_history(false), Some(6));
        assert_eq!(&state.line[..state.line_length], b"working");
    }

    #[test]
    fn history_is_bounded_and_consecutive_duplicates_are_ignored() {
        let mut state = TtyState::new();
        for index in 0..HISTORY_CAPACITY + 3 {
            state.line_length = 1;
            state.line[0] = b'a' + index as u8;
            state.remember_submitted_line();
        }
        assert_eq!(state.history_count, HISTORY_CAPACITY);
        let newest = (state.history_next + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY;
        let newest_byte = state.history[newest][0];
        state.line[0] = newest_byte;
        state.line_length = 1;
        state.remember_submitted_line();
        assert_eq!(state.history_count, HISTORY_CAPACITY);
        assert_eq!(
            state.history[(state.history_next + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY][0],
            newest_byte
        );
    }

    #[test]
    fn empty_history_and_navigation_boundaries_are_harmless() {
        let mut state = TtyState::new();
        assert_eq!(state.navigate_history(true), None);
        assert_eq!(state.navigate_history(false), None);
        state.line[..3].copy_from_slice(b"abc");
        state.line_length = 3;
        assert_eq!(state.navigate_history(true), None);
        assert_eq!(&state.line[..3], b"abc");
    }
}
