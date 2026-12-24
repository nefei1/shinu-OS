use core::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use crate::input_abi as abi;

#[cfg(target_os = "none")]
struct QueueCriticalSection {
    restore_interrupts: bool,
}

#[cfg(target_os = "none")]
impl QueueCriticalSection {
    fn new() -> Self {
        let flags: u64;
        unsafe {
            core::arch::asm!("pushfq", "pop {}", "cli", out(reg) flags);
        }
        Self {
            restore_interrupts: flags & (1 << 9) != 0,
        }
    }
}

#[cfg(target_os = "none")]
impl Drop for QueueCriticalSection {
    fn drop(&mut self) {
        if self.restore_interrupts {
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
    }
}

#[cfg(not(target_os = "none"))]
struct QueueCriticalSection;

#[cfg(not(target_os = "none"))]
impl QueueCriticalSection {
    fn new() -> Self {
        Self
    }
}

/// A fixed-capacity SPSC queue. Each device queue has one BSP IRQ producer and
/// one serialized process-context consumer. A full queue drops the newest item.
pub struct SpscQueue<T: Copy, const N: usize> {
    slots: UnsafeCell<[MaybeUninit<T>; N]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicUsize,
}

unsafe impl<T: Copy + Send, const N: usize> Sync for SpscQueue<T, N> {}

impl<T: Copy, const N: usize> SpscQueue<T, N> {
    pub const fn new() -> Self {
        Self {
            slots: UnsafeCell::new([const { MaybeUninit::uninit() }; N]),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        }
    }

    pub fn try_push(&self, value: T) -> bool {
        let _critical_section = QueueCriticalSection::new();
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= N {
            return false;
        }
        // SAFETY: the single producer owns the unpublished slot until head is
        // advanced with Release ordering.
        unsafe {
            (*self.slots.get())[head % N].write(value);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    pub fn push(&self, value: T) -> bool {
        if self.try_push(value) {
            true
        } else {
            self.record_drop();
            false
        }
    }

    /// Copies the oldest published entry without advancing the consumer index.
    pub fn peek(&self) -> Option<T> {
        let _critical_section = QueueCriticalSection::new();
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        // SAFETY: Acquire observes an initialized slot. T: Copy and the
        // unchanged tail prevents the producer from reusing this slot.
        Some(unsafe { (*self.slots.get())[tail % N].assume_init() })
    }

    /// Discards the currently published prefix while the predicate remains
    /// true. Items published after the initial head snapshot are preserved.
    pub fn discard_while(&self, mut predicate: impl FnMut(T) -> bool) {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        let count = head.wrapping_sub(tail).min(N);
        for _ in 0..count {
            let Some(value) = self.peek() else {
                break;
            };
            if !predicate(value) {
                break;
            }
            let _ = self.pop();
        }
    }

    pub fn pop(&self) -> Option<T> {
        let _critical_section = QueueCriticalSection::new();
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        // SAFETY: Acquire observes the producer's initialized slot; this is
        // the only consumer and advances tail after copying it.
        let value = unsafe { (*self.slots.get())[tail % N].assume_init_read() };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    pub fn is_empty(&self) -> bool {
        self.tail.load(Ordering::Acquire) == self.head.load(Ordering::Acquire)
    }

    pub fn record_drop(&self) {
        let _ = self
            .dropped
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                Some(value.saturating_add(1))
            });
    }

    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum KeyCode {
    Unknown = 0,
    Escape,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Digit0,
    Minus,
    Equal,
    Backspace,
    Tab,
    Q,
    W,
    E,
    R,
    T,
    Y,
    U,
    I,
    O,
    P,
    LeftBracket,
    RightBracket,
    Enter,
    LeftControl,
    A,
    S,
    D,
    F,
    G,
    H,
    J,
    K,
    L,
    Semicolon,
    Apostrophe,
    Grave,
    LeftShift,
    Backslash,
    Z,
    X,
    C,
    V,
    B,
    N,
    M,
    Comma,
    Period,
    Slash,
    RightShift,
    KeypadMultiply,
    LeftAlt,
    Space,
    CapsLock,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    NumLock,
    ScrollLock,
    Keypad7,
    Keypad8,
    Keypad9,
    KeypadMinus,
    Keypad4,
    Keypad5,
    Keypad6,
    KeypadPlus,
    Keypad1,
    Keypad2,
    Keypad3,
    Keypad0,
    KeypadPeriod,
    RightControl,
    RightAlt,
    KeypadEnter,
    KeypadSlash,
    Home,
    Up,
    PageUp,
    Left,
    Right,
    End,
    Down,
    PageDown,
    Insert,
    Delete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyState {
    Pressed,
    Released,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Modifiers(pub u8);

impl Modifiers {
    pub const SHIFT: u8 = abi::INPUT_MODIFIER_SHIFT;
    pub const CONTROL: u8 = abi::INPUT_MODIFIER_CONTROL;
    pub const ALT: u8 = abi::INPUT_MODIFIER_ALT;
    pub const CAPS_LOCK: u8 = abi::INPUT_MODIFIER_CAPS_LOCK;

    pub const fn contains(self, flag: u8) -> bool {
        self.0 & flag != 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyEvent {
    pub code: KeyCode,
    pub state: KeyState,
    pub modifiers: Modifiers,
    pub character: Option<u8>,
    pub repeat: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointerEvent {
    pub delta_x: i16,
    pub delta_y: i16,
    pub x: i32,
    pub y: i32,
    /// Bit 0 = left, bit 1 = right, bit 2 = middle.
    pub buttons: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointerSnapshot {
    pub x: i32,
    pub y: i32,
    pub buttons: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueuedKeyEvent {
    pub event: KeyEvent,
    pub sequence: u64,
    pub focus_generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueuedPointerEvent {
    pub event: PointerEvent,
    pub flags: u8,
    pub modifiers: u8,
    pub sequence: u64,
    pub focus_generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputReadError {
    NotFocused,
    NoDevice,
    Overflow,
}

pub static KEY_EVENTS: SpscQueue<QueuedKeyEvent, 128> = SpscQueue::new();
/// Character and Up/Down presses for the canonical TTY. This queue remains
/// independent of the application event stream and retains its own consumer.
pub static TTY_EVENTS: SpscQueue<KeyEvent, 128> = SpscQueue::new();
pub static POINTER_EVENTS: SpscQueue<QueuedPointerEvent, 128> = SpscQueue::new();

static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(1);
static LATEST_PUBLISHED_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static FOCUS_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static FOCUS_OWNER: AtomicU64 = AtomicU64::new(0);
static FOCUS_GENERATION: AtomicU64 = AtomicU64::new(1);
// One canonical TTY reader owns the shared line editor. The IRQ producer
// uses this identity to route characters only to the active reader that also
// owns application focus, without depending on the TTY module.
pub(crate) const TTY_READER_KERNEL_OWNER: u64 = u64::MAX;
const TTY_READER_CLEANUP_OWNER: u64 = u64::MAX - 1;
static TTY_READER_OWNER: AtomicU64 = AtomicU64::new(0);
// Preserve the identity of the last TTY reader across the gap between
// completed reads. This lets the shell's first key after regaining focus
// enter the canonical queue before its next read syscall acquires the gate.
static TTY_LAST_READER_OWNER: AtomicU64 = AtomicU64::new(0);
static KEY_DROPPED_BASELINE: AtomicUsize = AtomicUsize::new(0);
static POINTER_DROPPED_BASELINE: AtomicUsize = AtomicUsize::new(0);
static KEYBOARD_AVAILABLE: AtomicBool = AtomicBool::new(false);
static POINTER_AVAILABLE: AtomicBool = AtomicBool::new(false);
static KEY_STATE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static KEY_DOWN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static MODIFIER_STATE: AtomicU8 = AtomicU8::new(0);

static POINTER_STATE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static POINTER_X: AtomicI32 = AtomicI32::new(0);
static POINTER_Y: AtomicI32 = AtomicI32::new(0);
static DISPLAY_WIDTH: AtomicUsize = AtomicUsize::new(0);
static DISPLAY_HEIGHT: AtomicUsize = AtomicUsize::new(0);
static POINTER_BUTTONS: AtomicU8 = AtomicU8::new(0);

/// Encodes the physical xAPIC destination field used to pin both PS/2
/// ingress IRQs to the bootstrap CPU, preserving one producer per SPSC queue.
pub const fn bsp_irq_destination(local_apic_id: u8) -> u32 {
    (local_apic_id as u32) << 24
}

fn tty_reader_accepts_focus_owner(
    reader_owner: u64,
    focus_owner: u64,
    last_reader_owner: u64,
) -> bool {
    reader_owner != TTY_READER_CLEANUP_OWNER
        && (focus_owner == 0
            || reader_owner == focus_owner
            || (reader_owner == 0 && last_reader_owner == focus_owner))
}

/// Claims the single canonical TTY reader slot for a process or kernel reader.
pub(crate) fn acquire_tty_reader(owner: u64) -> bool {
    if owner == 0 || owner == TTY_READER_CLEANUP_OWNER {
        return false;
    }
    if TTY_READER_OWNER
        .compare_exchange(0, owner, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        TTY_LAST_READER_OWNER.store(owner, Ordering::Release);
        true
    } else {
        false
    }
}

/// Releases the canonical TTY reader slot owned by the exact caller.
pub(crate) fn release_tty_reader(owner: u64) -> bool {
    TTY_READER_OWNER
        .compare_exchange(owner, 0, Ordering::Release, Ordering::Relaxed)
        .is_ok()
}

/// Temporarily closes the TTY reader gate while a dead process's buffer is reset.
pub(crate) fn begin_tty_reader_cleanup(owner: u64) -> bool {
    owner != 0
        && owner != TTY_READER_KERNEL_OWNER
        && TTY_READER_OWNER
            .compare_exchange(
                owner,
                TTY_READER_CLEANUP_OWNER,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
}

pub(crate) fn finish_tty_reader_cleanup() {
    let _ = TTY_READER_OWNER.compare_exchange(
        TTY_READER_CLEANUP_OWNER,
        0,
        Ordering::Release,
        Ordering::Relaxed,
    );
}

/// The TTY queue is fed only for its active reader when that reader owns focus,
/// or while focus is released to the canonical TTY environment.
pub(crate) fn tty_reader_accepts_focus(focus_owner: u64) -> bool {
    tty_reader_accepts_focus_owner(
        TTY_READER_OWNER.load(Ordering::Acquire),
        focus_owner,
        TTY_LAST_READER_OWNER.load(Ordering::Acquire),
    )
}

/// Returns a consistent owner/generation pair. IRQ readers never take a lock.
pub fn focus_snapshot() -> (u64, u64) {
    loop {
        let before = FOCUS_SEQUENCE.load(Ordering::Acquire);
        if before & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        let owner = FOCUS_OWNER.load(Ordering::Relaxed);
        let generation = FOCUS_GENERATION.load(Ordering::Relaxed);
        let after = FOCUS_SEQUENCE.load(Ordering::Acquire);
        if before == after {
            return (owner, generation);
        }
    }
}

/// Changes the sole application input owner. Callers serialize writers through
/// the kernel lock; the sequence counter protects BSP IRQ publication snapshots.
pub fn set_focus(owner: u64) -> bool {
    // IRQ producers read the seqlock without taking a lock. Prevent a local
    // keyboard/mouse IRQ from observing the writer's odd sequence and spinning
    // forever while the interrupted writer cannot resume.
    let _critical = QueueCriticalSection::new();
    let (current_owner, current_generation) = focus_snapshot();
    if current_owner == owner {
        return false;
    }

    let sequence = loop {
        let value = FOCUS_SEQUENCE.load(Ordering::Acquire);
        if value & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        if FOCUS_SEQUENCE
            .compare_exchange(
                value,
                value.wrapping_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            break value;
        }
    };
    let next_generation = current_generation.saturating_add(1);
    FOCUS_OWNER.store(owner, Ordering::Relaxed);
    FOCUS_GENERATION.store(next_generation, Ordering::Relaxed);
    KEY_DROPPED_BASELINE.store(KEY_EVENTS.dropped(), Ordering::Release);
    POINTER_DROPPED_BASELINE.store(POINTER_EVENTS.dropped(), Ordering::Release);
    FOCUS_SEQUENCE.store(sequence.wrapping_add(2), Ordering::Release);

    // Events queued for the previous owner cannot be consumed by the new
    // owner. Free their bounded queue slots at the handoff so stale shell
    // input cannot cause the new owner's first keypress to be dropped.
    discard_stale_input_events(&KEY_EVENTS, &POINTER_EVENTS, next_generation);

    #[cfg(target_os = "none")]
    crate::scheduler::notify_input_ready();
    true
}

fn tty_reader_owner_after_process_exit(
    last_reader_owner: u64,
    process_id: u64,
    parent_process_id: Option<u64>,
) -> u64 {
    // Only transfer the canonical TTY session when the exiting process itself
    // was its last reader. A non-TTY child must not become the parent's TTY
    // ownership merely because process focus is restored to that parent.
    if last_reader_owner == process_id {
        parent_process_id.unwrap_or(0)
    } else {
        last_reader_owner
    }
}

/// A terminated focused process returns input to its live parent, or to the TTY.
pub fn process_exited(process_id: u64, parent_process_id: Option<u64>) {
    if process_id == 0 {
        return;
    }

    let next_owner = parent_process_id.unwrap_or(0);
    let last_reader_owner = TTY_LAST_READER_OWNER.load(Ordering::Acquire);
    let restored_tty_owner =
        tty_reader_owner_after_process_exit(last_reader_owner, process_id, parent_process_id);
    if restored_tty_owner != last_reader_owner {
        TTY_LAST_READER_OWNER.store(restored_tty_owner, Ordering::Release);
    }

    if focus_snapshot().0 == process_id {
        set_focus(next_owner);
    }
}

/// Resets the keyboard snapshot after transport corruption and reports a
/// lost input update so the focused client can resynchronize through input_info.
pub fn reset_keyboard_state() {
    KEY_STATE_SEQUENCE.fetch_add(1, Ordering::AcqRel);
    KEY_DOWN[0].store(0, Ordering::Relaxed);
    KEY_DOWN[1].store(0, Ordering::Relaxed);
    MODIFIER_STATE.store(0, Ordering::Relaxed);
    KEY_STATE_SEQUENCE.fetch_add(1, Ordering::Release);
    note_published_sequence(NEXT_SEQUENCE.load(Ordering::Acquire).saturating_sub(1));
    KEY_EVENTS.record_drop();
}

/// A corrupt mouse packet invalidates the current button snapshot.
pub fn reset_pointer_state() {
    POINTER_STATE_SEQUENCE.fetch_add(1, Ordering::AcqRel);
    POINTER_BUTTONS.store(0, Ordering::Relaxed);
    POINTER_STATE_SEQUENCE.fetch_add(1, Ordering::Release);
    note_published_sequence(NEXT_SEQUENCE.load(Ordering::Acquire).saturating_sub(1));
    POINTER_EVENTS.record_drop();
}

pub fn set_keyboard_available(available: bool) {
    KEYBOARD_AVAILABLE.store(available, Ordering::Release);
}

pub fn set_pointer_available(available: bool) {
    POINTER_AVAILABLE.store(available, Ordering::Release);
}

pub fn keyboard_available() -> bool {
    KEYBOARD_AVAILABLE.load(Ordering::Acquire)
}

pub fn pointer_available() -> bool {
    POINTER_AVAILABLE.load(Ordering::Acquire)
}

pub fn set_display_size(width: usize, height: usize) {
    if width == 0 || height == 0 {
        return;
    }
    DISPLAY_WIDTH.store(width, Ordering::Release);
    DISPLAY_HEIGHT.store(height, Ordering::Release);
    POINTER_X.store((width / 2).min(i32::MAX as usize) as i32, Ordering::Release);
    POINTER_Y.store(
        (height / 2).min(i32::MAX as usize) as i32,
        Ordering::Release,
    );
}

pub fn pointer_snapshot() -> PointerSnapshot {
    loop {
        let before = POINTER_STATE_SEQUENCE.load(Ordering::Acquire);
        if before & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        let snapshot = PointerSnapshot {
            x: POINTER_X.load(Ordering::Relaxed),
            y: POINTER_Y.load(Ordering::Relaxed),
            buttons: POINTER_BUTTONS.load(Ordering::Relaxed),
        };
        let after = POINTER_STATE_SEQUENCE.load(Ordering::Acquire);
        if before == after {
            return snapshot;
        }
    }
}

fn key_state_snapshot() -> ([u64; 2], u8) {
    loop {
        let before = KEY_STATE_SEQUENCE.load(Ordering::Acquire);
        if before & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        let keys = [
            KEY_DOWN[0].load(Ordering::Relaxed),
            KEY_DOWN[1].load(Ordering::Relaxed),
        ];
        let modifiers = MODIFIER_STATE.load(Ordering::Relaxed);
        let after = KEY_STATE_SEQUENCE.load(Ordering::Acquire);
        if before == after {
            return (keys, modifiers);
        }
    }
}

fn next_sequence() -> u64 {
    NEXT_SEQUENCE.fetch_add(1, Ordering::AcqRel)
}

fn note_published_sequence(sequence: u64) {
    LATEST_PUBLISHED_SEQUENCE.fetch_max(sequence, Ordering::AcqRel);
}

/// Publishes a normalized keyboard event and updates the authoritative key
/// snapshot before attempting bounded queue insertion, including on overflow.
pub fn publish_key_event(event: KeyEvent, key_down: [u64; 2], modifiers: Modifiers) -> bool {
    KEY_STATE_SEQUENCE.fetch_add(1, Ordering::AcqRel);
    KEY_DOWN[0].store(key_down[0], Ordering::Relaxed);
    KEY_DOWN[1].store(key_down[1], Ordering::Relaxed);
    MODIFIER_STATE.store(modifiers.0, Ordering::Relaxed);
    KEY_STATE_SEQUENCE.fetch_add(1, Ordering::Release);
    let (_, focus_generation) = focus_snapshot();
    let sequence = next_sequence();
    let queued = QueuedKeyEvent {
        event,
        sequence,
        focus_generation,
    };
    let published = KEY_EVENTS.try_push(queued);
    note_published_sequence(sequence);
    if !published {
        KEY_EVENTS.record_drop();
    }
    // IRQ producers only publish this atomic predicate. The scheduler's
    // process-context timer path performs the actual wait-any wakeup.
    #[cfg(target_os = "none")]
    crate::scheduler::notify_input_ready();
    published
}

/// Applies normalized screen-space deltas and publishes one pointer event.
pub fn publish_pointer(delta_x: i16, delta_y: i16, buttons: u8) -> bool {
    let width = DISPLAY_WIDTH.load(Ordering::Acquire);
    let height = DISPLAY_HEIGHT.load(Ordering::Acquire);
    let mut x = POINTER_X
        .load(Ordering::Relaxed)
        .saturating_add(i32::from(delta_x));
    let mut y = POINTER_Y
        .load(Ordering::Relaxed)
        .saturating_add(i32::from(delta_y));
    if width != 0 {
        x = x.clamp(0, width.saturating_sub(1).min(i32::MAX as usize) as i32);
    }
    if height != 0 {
        y = y.clamp(0, height.saturating_sub(1).min(i32::MAX as usize) as i32);
    }
    let buttons = buttons & 0x07;
    POINTER_STATE_SEQUENCE.fetch_add(1, Ordering::AcqRel);
    POINTER_X.store(x, Ordering::Relaxed);
    POINTER_Y.store(y, Ordering::Relaxed);
    let previous_buttons = POINTER_BUTTONS.swap(buttons, Ordering::Relaxed);
    POINTER_STATE_SEQUENCE.fetch_add(1, Ordering::Release);

    let (_, focus_generation) = focus_snapshot();
    let (_, modifiers) = key_state_snapshot();
    let sequence = next_sequence();
    let queued = QueuedPointerEvent {
        event: PointerEvent {
            delta_x,
            delta_y,
            x,
            y,
            buttons,
        },
        flags: pointer_transition_flags(previous_buttons, buttons),
        modifiers,
        sequence,
        focus_generation,
    };
    let published = POINTER_EVENTS.try_push(queued);
    note_published_sequence(sequence);
    if !published {
        POINTER_EVENTS.record_drop();
    }
    // Keep pointer and keyboard publication on the same lost-wakeup-safe
    // notification path, including when a full queue requires resynchronization.
    #[cfg(target_os = "none")]
    crate::scheduler::notify_input_ready();
    published
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NextQueuedEvent {
    Key(QueuedKeyEvent),
    Pointer(QueuedPointerEvent),
}

fn pop_next_event<const K: usize, const P: usize>(
    keys: &SpscQueue<QueuedKeyEvent, K>,
    pointers: &SpscQueue<QueuedPointerEvent, P>,
    current_generation: u64,
) -> Option<NextQueuedEvent> {
    loop {
        let key = keys.peek();
        let pointer = pointers.peek();
        let next = match (key, pointer) {
            (None, None) => return None,
            (Some(_), None) => NextQueuedEvent::Key(keys.pop()?),
            (None, Some(_)) => NextQueuedEvent::Pointer(pointers.pop()?),
            (Some(key), Some(pointer)) if key.sequence <= pointer.sequence => {
                NextQueuedEvent::Key(keys.pop()?)
            }
            (Some(_), Some(_)) => NextQueuedEvent::Pointer(pointers.pop()?),
        };
        let generation = match next {
            NextQueuedEvent::Key(event) => event.focus_generation,
            NextQueuedEvent::Pointer(event) => event.focus_generation,
        };
        if generation == current_generation {
            return Some(next);
        }
    }
}

fn key_event_to_abi(queued: QueuedKeyEvent) -> abi::InputEvent {
    let mut flags = match queued.event.state {
        KeyState::Pressed => abi::INPUT_EVENT_PRESSED,
        KeyState::Released => abi::INPUT_EVENT_RELEASED,
    };
    if queued.event.repeat {
        flags |= abi::INPUT_EVENT_REPEAT;
    }
    let pointer = pointer_snapshot();
    abi::InputEvent {
        version: abi::INPUT_ABI_VERSION,
        size: core::mem::size_of::<abi::InputEvent>() as u32,
        kind: abi::INPUT_EVENT_KEY,
        flags,
        key_code: queued.event.code as u16,
        modifiers: queued.event.modifiers.0,
        sequence: queued.sequence,
        focus_generation: queued.focus_generation,
        ascii: queued.event.character.unwrap_or(0),
        pointer_x: pointer.x,
        pointer_y: pointer.y,
        buttons: pointer.buttons,
        ..abi::InputEvent::default()
    }
}

fn pointer_transition_flags(previous_buttons: u8, buttons: u8) -> u8 {
    let pressed = buttons & !previous_buttons & 0x07 != 0;
    let released = previous_buttons & !buttons & 0x07 != 0;
    (if pressed { abi::INPUT_EVENT_PRESSED } else { 0 })
        | (if released {
            abi::INPUT_EVENT_RELEASED
        } else {
            0
        })
}

fn pointer_event_to_abi(queued: QueuedPointerEvent) -> abi::InputEvent {
    abi::InputEvent {
        version: abi::INPUT_ABI_VERSION,
        size: core::mem::size_of::<abi::InputEvent>() as u32,
        kind: abi::INPUT_EVENT_POINTER,
        flags: queued.flags,
        modifiers: queued.modifiers,
        sequence: queued.sequence,
        focus_generation: queued.focus_generation,
        pointer_x: queued.event.x,
        pointer_y: queued.event.y,
        delta_x: queued.event.delta_x,
        delta_y: queued.event.delta_y,
        buttons: queued.event.buttons,
        ..abi::InputEvent::default()
    }
}

fn dropped_since_baseline() -> usize {
    KEY_EVENTS
        .dropped()
        .saturating_sub(KEY_DROPPED_BASELINE.load(Ordering::Acquire))
        .saturating_add(
            POINTER_EVENTS
                .dropped()
                .saturating_sub(POINTER_DROPPED_BASELINE.load(Ordering::Acquire)),
        )
}

pub fn read_event(caller_process_id: u64) -> Result<Option<abi::InputEvent>, InputReadError> {
    let (owner, generation) = focus_snapshot();
    if caller_process_id == 0 || owner != caller_process_id {
        return Err(InputReadError::NotFocused);
    }
    if !keyboard_available() && !pointer_available() {
        return Err(InputReadError::NoDevice);
    }

    let key_dropped = KEY_EVENTS.dropped();
    let pointer_dropped = POINTER_EVENTS.dropped();
    let key_baseline = KEY_DROPPED_BASELINE.load(Ordering::Acquire);
    let pointer_baseline = POINTER_DROPPED_BASELINE.load(Ordering::Acquire);
    if key_dropped > key_baseline || pointer_dropped > pointer_baseline {
        // The snapshot is authoritative after overflow. Discard only the
        // prefix at or before the latest published sequence; newer publications
        // remain available to the reader after it resynchronizes.
        let cutoff = LATEST_PUBLISHED_SEQUENCE.load(Ordering::Acquire);
        KEY_EVENTS.discard_while(|event| event.sequence <= cutoff);
        POINTER_EVENTS.discard_while(|event| event.sequence <= cutoff);
        KEY_DROPPED_BASELINE.store(key_dropped, Ordering::Release);
        POINTER_DROPPED_BASELINE.store(pointer_dropped, Ordering::Release);
        return Err(InputReadError::Overflow);
    }

    Ok(
        match pop_next_event(&KEY_EVENTS, &POINTER_EVENTS, generation) {
            Some(NextQueuedEvent::Key(event)) => Some(key_event_to_abi(event)),
            Some(NextQueuedEvent::Pointer(event)) => Some(pointer_event_to_abi(event)),
            None => None,
        },
    )
}

/// Predicate used by the scheduler's lost-wakeup-safe input wait protocol.
fn discard_stale_input_events<const K: usize, const P: usize>(
    keys: &SpscQueue<QueuedKeyEvent, K>,
    pointers: &SpscQueue<QueuedPointerEvent, P>,
    current_generation: u64,
) {
    // Focus generations only increase. Drop the obsolete prefix, but preserve
    // newer publications that may race a focus handoff.
    keys.discard_while(|event| event.focus_generation < current_generation);
    pointers.discard_while(|event| event.focus_generation < current_generation);
}

fn input_queues_ready<const K: usize, const P: usize>(
    keys: &SpscQueue<QueuedKeyEvent, K>,
    pointers: &SpscQueue<QueuedPointerEvent, P>,
    generation: u64,
) -> bool {
    discard_stale_input_events(keys, pointers, generation);
    keys.peek()
        .is_some_and(|event| event.focus_generation == generation)
        || pointers
            .peek()
            .is_some_and(|event| event.focus_generation == generation)
        || !keys.is_empty()
        || !pointers.is_empty()
}

/// Predicate used by the scheduler's lost-wakeup-safe input wait protocol.
pub fn read_ready(caller_process_id: u64) -> bool {
    let (owner, generation) = focus_snapshot();
    if caller_process_id == 0
        || owner != caller_process_id
        || (!keyboard_available() && !pointer_available())
        || dropped_since_baseline() != 0
    {
        return true;
    }
    input_queues_ready(&KEY_EVENTS, &POINTER_EVENTS, generation)
}

/// Non-focused processes receive capability flags only; global key/pointer
/// state is exposed exclusively to the process that currently owns focus.
pub fn info(caller_process_id: u64) -> abi::InputInfo {
    let (owner, _) = focus_snapshot();
    let focused = caller_process_id != 0 && owner == caller_process_id;
    let mut output = abi::InputInfo {
        version: abi::INPUT_ABI_VERSION,
        size: core::mem::size_of::<abi::InputInfo>() as u32,
        capabilities: (if keyboard_available() {
            abi::INPUT_CAPABILITY_KEYBOARD
        } else {
            0
        }) | (if pointer_available() {
            abi::INPUT_CAPABILITY_POINTER
        } else {
            0
        }),
        ..abi::InputInfo::default()
    };
    if focused {
        let pointer = pointer_snapshot();
        output.flags |= abi::INPUT_INFO_FOCUSED;
        output.dropped_events = dropped_since_baseline().min(u64::MAX as usize) as u64;
        output.pointer_x = pointer.x;
        output.pointer_y = pointer.y;
        output.pointer_buttons = pointer.buttons;
        let (key_down, modifiers) = key_state_snapshot();
        output.modifiers = modifiers;
        output.key_down = key_down;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_irq_destination_is_the_physical_bsp_apic_id() {
        assert_eq!(bsp_irq_destination(0), 0);
        assert_eq!(bsp_irq_destination(2), 0x0200_0000);
        assert_eq!(bsp_irq_destination(0x7F), 0x7F00_0000);
    }

    #[test]
    fn try_push_defers_drop_accounting_to_publisher() {
        let queue = SpscQueue::<u64, 1>::new();
        assert!(queue.try_push(1));
        assert!(!queue.try_push(2));
        assert_eq!(queue.dropped(), 0);
        queue.record_drop();
        assert_eq!(queue.dropped(), 1);
    }

    #[test]
    fn discard_through_sequence_preserves_newer_publications() {
        let queue = SpscQueue::<u64, 4>::new();
        assert!(queue.push(10));
        assert!(queue.push(20));
        assert!(queue.push(30));
        queue.discard_while(|sequence| sequence <= 20);
        assert_eq!(queue.pop(), Some(30));
        assert!(queue.is_empty());
    }

    #[test]
    fn canonical_tty_reader_gate_is_single_owner_and_reusable() {
        const FIRST_OWNER: u64 = 41;
        const SECOND_OWNER: u64 = 42;

        assert!(acquire_tty_reader(FIRST_OWNER));
        assert!(!acquire_tty_reader(SECOND_OWNER));
        assert!(tty_reader_accepts_focus(0));
        assert!(tty_reader_accepts_focus(FIRST_OWNER));
        assert!(!tty_reader_accepts_focus(SECOND_OWNER));
        assert!(release_tty_reader(FIRST_OWNER));
        assert!(!release_tty_reader(FIRST_OWNER));

        assert!(acquire_tty_reader(SECOND_OWNER));
        assert!(begin_tty_reader_cleanup(SECOND_OWNER));
        assert!(!tty_reader_accepts_focus(0));
        assert!(!acquire_tty_reader(FIRST_OWNER));
        finish_tty_reader_cleanup();
        assert!(acquire_tty_reader(SECOND_OWNER));
        assert!(release_tty_reader(SECOND_OWNER));
    }

    #[test]
    fn canonical_tty_reader_receives_only_its_focused_input() {
        assert!(tty_reader_accepts_focus_owner(0, 0, 0));
        assert!(!tty_reader_accepts_focus_owner(0, 41, 0));
        assert!(tty_reader_accepts_focus_owner(
            TTY_READER_KERNEL_OWNER,
            0,
            0
        ));
        assert!(!tty_reader_accepts_focus_owner(
            TTY_READER_KERNEL_OWNER,
            41,
            0
        ));
        assert!(tty_reader_accepts_focus_owner(41, 0, 0));
        assert!(tty_reader_accepts_focus_owner(41, 41, 0));
        assert!(!tty_reader_accepts_focus_owner(41, 42, 0));
        assert!(!tty_reader_accepts_focus_owner(
            TTY_READER_CLEANUP_OWNER,
            0,
            0
        ));
        // The shell keeps ownership between completed reads, so it can accept
        // the first key after focus returns before the next read syscall runs.
        assert!(tty_reader_accepts_focus_owner(0, 41, 41));
        assert!(!tty_reader_accepts_focus_owner(0, 42, 41));
    }

    #[test]
    fn non_tty_child_exit_does_not_steal_canonical_tty_ownership() {
        const SHELL_PID: u64 = 41;
        const APP_PID: u64 = 42;
        const NON_TTY_CHILD_PID: u64 = 43;

        let restored =
            tty_reader_owner_after_process_exit(SHELL_PID, NON_TTY_CHILD_PID, Some(APP_PID));
        assert_eq!(restored, SHELL_PID);
        assert!(!tty_reader_accepts_focus_owner(0, APP_PID, restored));
        assert!(tty_reader_accepts_focus_owner(0, SHELL_PID, restored));
    }

    #[test]
    fn exiting_tty_reader_transfers_canonical_ownership_to_its_parent() {
        const PARENT_PID: u64 = 41;
        const CHILD_PID: u64 = 42;

        assert_eq!(
            tty_reader_owner_after_process_exit(CHILD_PID, CHILD_PID, Some(PARENT_PID)),
            PARENT_PID
        );
        assert_eq!(
            tty_reader_owner_after_process_exit(CHILD_PID, CHILD_PID, None),
            0
        );
    }

    #[test]
    fn queue_empty_full_wrap_drop_and_peek() {
        let queue = SpscQueue::<u8, 2>::new();
        assert_eq!(queue.pop(), None);
        assert!(queue.push(1));
        assert!(queue.push(2));
        assert_eq!(queue.peek(), Some(1));
        assert_eq!(queue.dropped(), 0);
        assert!(!queue.push(3));
        assert_eq!(queue.dropped(), 1);
        assert_eq!(queue.pop(), Some(1));
        assert!(queue.push(3));
        assert_eq!(queue.pop(), Some(2));
        assert_eq!(queue.pop(), Some(3));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn queue_readiness_tracks_cross_cpu_publication_and_consumption() {
        use std::{
            sync::{Arc, atomic::AtomicBool},
            thread,
        };
        const EVENTS: usize = 50_000;
        let queue = Arc::new(SpscQueue::<usize, 8>::new());
        let producer_done = Arc::new(AtomicBool::new(false));
        let producer_queue = Arc::clone(&queue);
        let producer_done_flag = Arc::clone(&producer_done);
        let producer = thread::spawn(move || {
            for event in 0..EVENTS {
                while !producer_queue.push(event) {
                    thread::yield_now();
                }
            }
            producer_done_flag.store(true, Ordering::Release);
        });
        let mut expected = 0;
        loop {
            if queue.is_empty() {
                if producer_done.load(Ordering::Acquire) {
                    break;
                }
                thread::yield_now();
                continue;
            }
            assert_eq!(queue.pop(), Some(expected));
            expected += 1;
        }
        producer.join().expect("event producer must finish");
        assert_eq!(expected, EVENTS);
        assert!(queue.is_empty());
    }

    #[test]
    fn ordered_merge_preserves_cross_device_sequence_and_discards_stale_generation() {
        let keys = SpscQueue::<QueuedKeyEvent, 4>::new();
        let pointers = SpscQueue::<QueuedPointerEvent, 4>::new();
        let key = KeyEvent {
            code: KeyCode::A,
            state: KeyState::Pressed,
            modifiers: Modifiers(0),
            character: Some(b'a'),
            repeat: false,
        };
        let pointer = PointerEvent {
            delta_x: 1,
            delta_y: 2,
            x: 3,
            y: 4,
            buttons: 1,
        };
        assert!(keys.push(QueuedKeyEvent {
            event: key,
            sequence: 2,
            focus_generation: 7
        }));
        assert!(keys.push(QueuedKeyEvent {
            event: key,
            sequence: 4,
            focus_generation: 6
        }));
        assert!(pointers.push(QueuedPointerEvent {
            event: pointer,
            flags: 0,
            modifiers: 0,
            sequence: 1,
            focus_generation: 7
        }));
        assert!(pointers.push(QueuedPointerEvent {
            event: pointer,
            flags: 0,
            modifiers: 0,
            sequence: 3,
            focus_generation: 7
        }));

        assert!(
            matches!(pop_next_event(&keys, &pointers, 7), Some(NextQueuedEvent::Pointer(e)) if e.sequence == 1)
        );
        assert!(
            matches!(pop_next_event(&keys, &pointers, 7), Some(NextQueuedEvent::Key(e)) if e.sequence == 2)
        );
        assert!(
            matches!(pop_next_event(&keys, &pointers, 7), Some(NextQueuedEvent::Pointer(e)) if e.sequence == 3)
        );
        assert_eq!(pop_next_event(&keys, &pointers, 7), None);
        assert!(keys.is_empty());
    }

    #[test]
    fn readiness_discards_stale_focus_prefix_and_preserves_newer_events() {
        let keys = SpscQueue::<QueuedKeyEvent, 4>::new();
        let pointers = SpscQueue::<QueuedPointerEvent, 4>::new();
        let key = KeyEvent {
            code: KeyCode::A,
            state: KeyState::Pressed,
            modifiers: Modifiers(0),
            character: Some(b'a'),
            repeat: false,
        };
        let pointer = PointerEvent {
            delta_x: 1,
            delta_y: 2,
            x: 3,
            y: 4,
            buttons: 0,
        };

        assert!(keys.push(QueuedKeyEvent {
            event: key,
            sequence: 1,
            focus_generation: 6,
        }));
        assert!(keys.push(QueuedKeyEvent {
            event: key,
            sequence: 2,
            focus_generation: 7,
        }));
        assert!(pointers.push(QueuedPointerEvent {
            event: pointer,
            flags: 0,
            modifiers: 0,
            sequence: 3,
            focus_generation: 6,
        }));
        assert!(pointers.push(QueuedPointerEvent {
            event: pointer,
            flags: 0,
            modifiers: 0,
            sequence: 4,
            focus_generation: 7,
        }));

        assert!(input_queues_ready(&keys, &pointers, 7));
        assert_eq!(keys.peek().map(|event| event.sequence), Some(2));
        assert_eq!(pointers.peek().map(|event| event.sequence), Some(4));

        let stale_only = SpscQueue::<QueuedKeyEvent, 2>::new();
        let empty_pointers = SpscQueue::<QueuedPointerEvent, 2>::new();
        assert!(stale_only.push(QueuedKeyEvent {
            event: key,
            sequence: 5,
            focus_generation: 6,
        }));
        assert!(!input_queues_ready(&stale_only, &empty_pointers, 7));
        assert!(stale_only.is_empty());

        let future = SpscQueue::<QueuedKeyEvent, 2>::new();
        assert!(future.push(QueuedKeyEvent {
            event: key,
            sequence: 6,
            focus_generation: 8,
        }));
        assert!(input_queues_ready(&future, &empty_pointers, 7));
        assert_eq!(future.peek().map(|event| event.focus_generation), Some(8));
    }

    #[test]
    fn keyboard_state_and_event_flags_are_represented_in_the_abi() {
        let queued = QueuedKeyEvent {
            event: KeyEvent {
                code: KeyCode::A,
                state: KeyState::Pressed,
                modifiers: Modifiers(Modifiers::SHIFT),
                character: Some(b'A'),
                repeat: true,
            },
            sequence: 42,
            focus_generation: 9,
        };
        let event = key_event_to_abi(queued);
        assert_eq!(event.kind, abi::INPUT_EVENT_KEY);
        assert_eq!(
            event.flags,
            abi::INPUT_EVENT_PRESSED | abi::INPUT_EVENT_REPEAT
        );
        assert_eq!(event.key_code, KeyCode::A as u16);
        assert_eq!(event.ascii, b'A');
        assert_eq!(event.sequence, 42);
        assert_eq!(event.focus_generation, 9);
        assert_eq!(event.reserved0, [0; 3]);
        assert_eq!(event.reserved1, [0; 3]);
        assert_eq!(event.reserved2, [0; 7]);
    }

    #[test]
    fn pointer_button_transitions_are_preserved_in_the_abi() {
        let pointer = PointerEvent {
            delta_x: 0,
            delta_y: 0,
            x: 100,
            y: 120,
            buttons: 2,
        };
        let pressed = pointer_event_to_abi(QueuedPointerEvent {
            event: pointer,
            flags: pointer_transition_flags(0, 2),
            modifiers: 0,
            sequence: 10,
            focus_generation: 3,
        });
        assert_eq!(pressed.flags, abi::INPUT_EVENT_PRESSED);
        assert_eq!(pressed.buttons, 2);

        let released = pointer_event_to_abi(QueuedPointerEvent {
            event: PointerEvent {
                buttons: 0,
                ..pointer
            },
            flags: pointer_transition_flags(2, 0),
            modifiers: 0,
            sequence: 11,
            focus_generation: 3,
        });
        assert_eq!(released.flags, abi::INPUT_EVENT_RELEASED);
        assert_eq!(released.buttons, 0);

        let motion = pointer_event_to_abi(QueuedPointerEvent {
            event: PointerEvent {
                delta_x: 4,
                ..pointer
            },
            flags: pointer_transition_flags(2, 2),
            modifiers: 0,
            sequence: 12,
            focus_generation: 3,
        });
        assert_eq!(motion.flags, 0);
        assert_eq!(motion.delta_x, 4);
    }

    #[test]
    fn pointer_clamps_and_preserves_buttons() {
        set_display_size(10, 8);
        let _ = publish_pointer(100, 100, 1);
        let edge = pointer_snapshot();
        assert_eq!((edge.x, edge.y, edge.buttons), (9, 7, 1));
        let _ = publish_pointer(-100, -100, 0);
        let origin = pointer_snapshot();
        assert_eq!((origin.x, origin.y), (0, 0));
    }
}
