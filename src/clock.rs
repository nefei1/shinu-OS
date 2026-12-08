use core::sync::atomic::{AtomicU64, Ordering};

/// Nominal scheduler/timekeeping tick frequency shared by all timer backends.
pub const TICK_HZ: u64 = 100;

const MILLIS_PER_SECOND: u64 = 1_000;

static TICKS: AtomicU64 = AtomicU64::new(0);

/// Records one elapsed timer period. Called only from the timer interrupt path.
#[inline]
pub fn on_timer_interrupt() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Returns the number of timer periods elapsed since the clock was started.
#[inline]
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Acquire)
}

/// Converts ticks to milliseconds without overflowing the intermediate product.
#[inline]
pub fn ticks_to_millis(ticks: u64) -> u64 {
    let whole_seconds = ticks / TICK_HZ;
    let remaining_ticks = ticks % TICK_HZ;

    whole_seconds
        .saturating_mul(MILLIS_PER_SECOND)
        .saturating_add(
            remaining_ticks.saturating_mul(MILLIS_PER_SECOND) / TICK_HZ,
        )
}

/// Returns monotonic uptime in milliseconds.
///
/// The current backends both target 100 Hz. The API deliberately hides the
/// interrupt-controller choice so PIT, Local APIC, HPET, or TSC-based sources
/// can be exchanged without changing clock consumers.
#[inline]
pub fn uptime_millis() -> u64 {
    ticks_to_millis(ticks())
}
