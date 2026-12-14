use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{keyboard, scheduler, serial_write};

pub const LINE_CAPACITY: usize = 256;
const HISTORY_CAPACITY: usize = 16;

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
    history: [[u8; LINE_CAPACITY]; HISTORY_CAPACITY],
    history_lengths: [usize; HISTORY_CAPACITY],
    history_next: usize,
    history_count: usize,
    history_cursor: Option<usize>,
    history_draft: [u8; LINE_CAPACITY],
    history_draft_length: usize,
}

impl TtyState {
    const fn new() -> Self {
        Self {
            line: [0; LINE_CAPACITY],
            line_length: 0,
            committed_length: 0,
            read_offset: 0,
            history: [[0; LINE_CAPACITY]; HISTORY_CAPACITY],
            history_lengths: [0; HISTORY_CAPACITY],
            history_next: 0,
            history_count: 0,
            history_cursor: None,
            history_draft: [0; LINE_CAPACITY],
            history_draft_length: 0,
        }
    }

    fn reset_input(&mut self) {
        self.line_length = 0;
        self.committed_length = 0;
        self.read_offset = 0;
        self.history_cursor = None;
        self.history_draft_length = 0;
    }

    fn remember_submitted_line(&mut self) {
        if self.line_length == 0 {
            self.history_cursor = None;
            self.history_draft_length = 0;
            return;
        }
        if self.history_count != 0 {
            let newest = (self.history_next + HISTORY_CAPACITY - 1) % HISTORY_CAPACITY;
            if self.history_lengths[newest] == self.line_length
                && self.history[newest][..self.line_length] == self.line[..self.line_length]
            {
                self.history_cursor = None;
                self.history_draft_length = 0;
                return;
            }
        }
        self.history[self.history_next][..self.line_length]
            .copy_from_slice(&self.line[..self.line_length]);
        self.history_lengths[self.history_next] = self.line_length;
        self.history_next = (self.history_next + 1) % HISTORY_CAPACITY;
        self.history_count = (self.history_count + 1).min(HISTORY_CAPACITY);
        self.history_cursor = None;
        self.history_draft_length = 0;
    }

    fn navigate_history(&mut self, older: bool) -> Option<usize> {
        if self.committed_length != 0 || self.history_count == 0 {
            return None;
        }
        let next_cursor = if older {
            match self.history_cursor {
                None => {
                    self.history_draft[..self.line_length]
                        .copy_from_slice(&self.line[..self.line_length]);
                    self.history_draft_length = self.line_length;
                    Some(0)
                }
                Some(cursor) if cursor + 1 < self.history_count => Some(cursor + 1),
                Some(_) => return None,
            }
        } else {
            match self.history_cursor {
                Some(cursor) if cursor > 0 => Some(cursor - 1),
                Some(0) => None,
                None => return None,
                Some(_) => return None,
            }
        };
        let old_length = self.line_length;
        self.history_cursor = next_cursor;
        if let Some(cursor) = next_cursor {
            let index = (self.history_next + HISTORY_CAPACITY - 1 - cursor) % HISTORY_CAPACITY;
            let length = self.history_lengths[index];
            self.line[..length].copy_from_slice(&self.history[index][..length]);
            self.line_length = length;
        } else {
            let length = self.history_draft_length;
            self.line[..length].copy_from_slice(&self.history_draft[..length]);
            self.line_length = length;
            self.history_draft_length = 0;
        }
        Some(old_length)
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
        self.reset_input();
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
            (&mut *STATE.0.get()).reset_input();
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
    state.history_cursor = None;
    state.history_draft_length = 0;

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
                let older = event.code == crate::input::KeyCode::Up;
                if let Some(old_length) = state.navigate_history(older) {
                    for _ in 0..old_length {
                        serial_write(b"\x08 \x08");
                    }
                    serial_write(&state.line[..state.line_length]);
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
                // The input buffer reserves its final byte for the newline.
                state.remember_submitted_line();
                state.line[state.line_length] = b'\n';
                state.committed_length = state.line_length + 1;
                state.read_offset = 0;
                serial_write(b"\r\n");
            }
            0x08 => {
                state.history_cursor = None;
                state.history_draft_length = 0;
                if state.line_length > 0 {
                    state.line_length -= 1;
                    serial_write(b"\x08 \x08");
                }
            }
            b' '..=b'~' => {
                // Keep one byte available for Enter; excess printable input is
                // discarded until this line is committed.
                if state.append_printable(character) {
                    state.history_cursor = None;
                    state.history_draft_length = 0;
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
