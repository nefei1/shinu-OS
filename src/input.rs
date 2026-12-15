use core::{
    cell::UnsafeCell,
    mem::MaybeUninit,
    sync::atomic::{AtomicI32, AtomicU8, AtomicUsize, Ordering},
};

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

/// A fixed-capacity SPSC queue. The interrupt handler is the sole producer;
/// normal kernel context is the sole consumer. Publication uses release/acquire
/// ordering, and a full queue drops the newest item without changing indices.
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

    pub fn push(&self, value: T) -> bool {
        let _critical_section = QueueCriticalSection::new();
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= N {
            let _ = self
                .dropped
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_add(1))
                });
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

    pub fn pop(&self) -> Option<T> {
        let _critical_section = QueueCriticalSection::new();
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }

        // SAFETY: Acquire observes the producer's initialized slot; the
        // consumer is the only reader and advances tail after copying it.
        let value = unsafe { (*self.slots.get())[tail % N].assume_init_read() };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Returns whether no published entries remain in the queue.
    ///
    /// The producer publishes `head` with Release ordering and the consumer
    /// retires `tail` with Release ordering. Reading the queue indices directly
    /// keeps readiness tied to the queue's actual state instead of maintaining
    /// a second counter that can drift during cross-CPU producer/consumer races.
    pub fn is_empty(&self) -> bool {
        let tail = self.tail.load(Ordering::Acquire);
        let head = self.head.load(Ordering::Acquire);
        tail == head
    }

    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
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
    pub const SHIFT: u8 = 1 << 0;
    pub const CONTROL: u8 = 1 << 1;
    pub const ALT: u8 = 1 << 2;
    pub const CAPS_LOCK: u8 = 1 << 3;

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

pub static KEY_EVENTS: SpscQueue<KeyEvent, 128> = SpscQueue::new();
/// Character and Up/Down key presses for the canonical TTY. Releases and
/// unrelated non-character keys remain available only through KEY_EVENTS.
pub static TTY_EVENTS: SpscQueue<KeyEvent, 128> = SpscQueue::new();
pub static POINTER_EVENTS: SpscQueue<PointerEvent, 128> = SpscQueue::new();

static POINTER_X: AtomicI32 = AtomicI32::new(0);
static POINTER_Y: AtomicI32 = AtomicI32::new(0);
static DISPLAY_WIDTH: AtomicUsize = AtomicUsize::new(0);
static DISPLAY_HEIGHT: AtomicUsize = AtomicUsize::new(0);
static POINTER_BUTTONS: AtomicU8 = AtomicU8::new(0);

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
    PointerSnapshot {
        x: POINTER_X.load(Ordering::Acquire),
        y: POINTER_Y.load(Ordering::Acquire),
        buttons: POINTER_BUTTONS.load(Ordering::Acquire),
    }
}

/// Applies already-normalized screen-space deltas and publishes one event.
/// Positive Y moves down. Coordinates remain meaningful before video setup.
pub fn publish_pointer(delta_x: i16, delta_y: i16, buttons: u8) {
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

    POINTER_X.store(x, Ordering::Release);
    POINTER_Y.store(y, Ordering::Release);
    POINTER_BUTTONS.store(buttons & 0x07, Ordering::Release);

    POINTER_EVENTS.push(PointerEvent {
        delta_x,
        delta_y,
        x,
        y,
        buttons: buttons & 0x07,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_empty_full_wrap_and_drop_newest() {
        let queue = SpscQueue::<u8, 2>::new();
        assert_eq!(queue.pop(), None);
        assert!(queue.push(1));
        assert!(queue.push(2));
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
            sync::{atomic::AtomicBool, Arc},
            thread,
        };

        // Models the keyboard IRQ producer on the BSP and the canonical TTY
        // consumer on an AP. Readiness is derived from the same queue indices
        // that publish and retire entries, so it cannot remain stale after pop.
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

            let event = queue.pop().expect("a published event must be readable");
            assert_eq!(event, expected);
            expected += 1;
        }

        producer.join().expect("event producer must finish");
        assert_eq!(expected, EVENTS);
        assert!(queue.is_empty());
    }

    #[test]
    fn pointer_clamps_and_preserves_buttons() {
        set_display_size(10, 8);
        publish_pointer(100, 100, 1);
        let edge = pointer_snapshot();
        assert_eq!((edge.x, edge.y, edge.buttons), (9, 7, 1));
        publish_pointer(-100, -100, 0);
        let origin = pointer_snapshot();
        assert_eq!((origin.x, origin.y), (0, 0));
    }
}
