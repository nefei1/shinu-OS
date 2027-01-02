use core::{
    arch::asm,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

/// Nominal scheduler/timekeeping tick frequency shared by all timer backends.
pub const TICK_HZ: u64 = 100;

const MILLIS_PER_SECOND: u64 = 1_000;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const MIN_TSC_FREQUENCY_HZ: u64 = 1_000_000;
const MAX_TSC_FREQUENCY_HZ: u64 = 10_000_000_000;

static TICKS: AtomicU64 = AtomicU64::new(0);
static TSC_ENABLED: AtomicBool = AtomicBool::new(false);
static TSC_START: AtomicU64 = AtomicU64::new(0);
static TSC_FREQUENCY_HZ: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-perf-counter")]
static PERF_TSC_ENABLED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "qemu-perf-counter")]
static PERF_TSC_FREQUENCY_HZ: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "qemu-perf-counter")]
static PERF_TSC_STARTS: [AtomicU64; crate::smp_validation::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::smp_validation::MAX_CPUS];

/// Reads the timestamp counter with execution fences on both sides.
#[inline]
pub fn read_tsc() -> u64 {
    let low: u32;
    let high: u32;
    unsafe {
        asm!(
            "lfence",
            "rdtsc",
            "lfence",
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
    }
    (u64::from(high) << 32) | u64::from(low)
}

/// Selects an invariant TSC clocksource when the CPU advertises one and its
/// frequency is known. Unsupported systems retain the interrupt-tick fallback.
pub fn initialize(invariant_tsc: bool, frequency_hz: Option<u64>) -> bool {
    TSC_ENABLED.store(false, Ordering::Relaxed);
    TSC_FREQUENCY_HZ.store(0, Ordering::Relaxed);
    #[cfg(feature = "qemu-perf-counter")]
    PERF_TSC_ENABLED.store(false, Ordering::Relaxed);

    let Some(frequency_hz) = frequency_hz
        .filter(|frequency| (MIN_TSC_FREQUENCY_HZ..=MAX_TSC_FREQUENCY_HZ).contains(frequency))
    else {
        return false;
    };

    TSC_FREQUENCY_HZ.store(frequency_hz, Ordering::Relaxed);
    if invariant_tsc {
        TSC_START.store(read_tsc(), Ordering::Relaxed);
        TSC_ENABLED.store(true, Ordering::Release);
        return true;
    }

    // QEMU TCG does not advertise invariant TSC. Its calibrated TSC is used
    // only for short, per-CPU performance intervals in the opt-in test kernel;
    // it never becomes the OS uptime clock or a scheduler timeout source.
    #[cfg(feature = "qemu-perf-counter")]
    {
        PERF_TSC_FREQUENCY_HZ.store(frequency_hz, Ordering::Relaxed);
        PERF_TSC_ENABLED.store(true, Ordering::Release);
    }
    false
}

/// Returns true when the high-resolution invariant-TSC clocksource is active.
#[inline]
pub fn uses_invariant_tsc() -> bool {
    TSC_ENABLED.load(Ordering::Acquire)
}

/// Returns true when a high-resolution counter is available for instrumentation.
#[inline]
pub fn performance_counter_available() -> bool {
    if uses_invariant_tsc() {
        return true;
    }
    #[cfg(feature = "qemu-perf-counter")]
    {
        PERF_TSC_ENABLED.load(Ordering::Acquire)
    }
    #[cfg(not(feature = "qemu-perf-counter"))]
    {
        false
    }
}

/// Returns a per-CPU performance timestamp in nanoseconds.
///
/// The non-invariant path is compiled only into the dedicated QEMU performance
/// test kernel. Ring-3 tasks are CPU-pinned, so each CPU gets an independent
/// origin and no cross-CPU TSC synchronization is assumed.
pub fn performance_counter_nanos() -> Option<u64> {
    if uses_invariant_tsc() {
        return Some(now_nanos());
    }

    #[cfg(feature = "qemu-perf-counter")]
    {
        if !PERF_TSC_ENABLED.load(Ordering::Acquire) {
            return None;
        }
        let cpu_index = crate::smp::current_cpu_index()?;
        let start = PERF_TSC_STARTS.get(cpu_index)?;
        let current = read_tsc();
        let mut encoded_start = start.load(Ordering::Relaxed);
        if encoded_start == 0 {
            let candidate = current.wrapping_add(1);
            encoded_start = match start.compare_exchange(
                0,
                candidate,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => candidate,
                Err(existing) => existing,
            };
        }
        let start_cycles = encoded_start.wrapping_sub(1);
        let cycles = current.wrapping_sub(start_cycles);
        return Some(cycles_to_nanos(
            cycles,
            PERF_TSC_FREQUENCY_HZ.load(Ordering::Relaxed),
        ));
    }

    #[cfg(not(feature = "qemu-perf-counter"))]
    {
        None
    }
}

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
        .saturating_add(remaining_ticks.saturating_mul(MILLIS_PER_SECOND) / TICK_HZ)
}

/// Converts ticks to nanoseconds, preserving the coarse 10 ms fallback cadence.
#[inline]
pub fn ticks_to_nanos(ticks: u64) -> u64 {
    let whole_seconds = ticks / TICK_HZ;
    let remaining_ticks = ticks % TICK_HZ;

    whole_seconds
        .saturating_mul(NANOS_PER_SECOND)
        .saturating_add(remaining_ticks.saturating_mul(NANOS_PER_SECOND) / TICK_HZ)
}

/// Returns monotonic nanoseconds since clock initialization.
/// Uses invariant TSC where available; otherwise resolution is one scheduler tick.
pub fn now_nanos() -> u64 {
    if !uses_invariant_tsc() {
        return ticks_to_nanos(ticks());
    }

    let frequency_hz = TSC_FREQUENCY_HZ.load(Ordering::Relaxed);
    let cycles = read_tsc().wrapping_sub(TSC_START.load(Ordering::Relaxed));
    cycles_to_nanos(cycles, frequency_hz)
}

/// Converts elapsed TSC cycles to nanoseconds without overflowing u64.
#[inline]
fn cycles_to_nanos(cycles: u64, frequency_hz: u64) -> u64 {
    if frequency_hz == 0 {
        return 0;
    }

    let whole_seconds = cycles / frequency_hz;
    let remaining_cycles = cycles % frequency_hz;

    whole_seconds
        .saturating_mul(NANOS_PER_SECOND)
        .saturating_add(remaining_cycles.saturating_mul(NANOS_PER_SECOND) / frequency_hz)
}

/// Exercises cycle/tick conversion arithmetic independently of a hardware clocksource.
pub fn arithmetic_self_test() -> bool {
    cycles_to_nanos(2_000_000_000, 2_000_000_000) == 1_000_000_000
        && cycles_to_nanos(1_000_000_000, 2_000_000_000) == 500_000_000
        && cycles_to_nanos(3, 2) == 1_500_000_000
        && cycles_to_nanos(1, 0) == 0
        && ticks_to_nanos(1) == 10_000_000
        && ticks_to_nanos(TICK_HZ) == NANOS_PER_SECOND
        && ticks_to_nanos(u64::MAX) == u64::MAX
}

/// Returns monotonic uptime in milliseconds.
#[inline]
pub fn uptime_millis() -> u64 {
    now_nanos() / 1_000_000
}
