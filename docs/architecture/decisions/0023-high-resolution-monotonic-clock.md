# ADR 0023: High-resolution monotonic clock access for userland diagnostics

- **Status:** Accepted
- **Date:** 2026-12-29
- **Related work:** DESK-03-PERF / Brief 034

## Context

The desktop compositor's previous timing path exposed only millisecond-resolution uptime. Short damage calculation, composition, and presentation operations were therefore quantized to zero, making it impossible to compare the cost of the actual hot paths or report useful frame/input latency distributions.

The kernel already owns a monotonic clocksource and can determine whether a calibrated invariant TSC is available. The compositor needs access to that clock for bounded diagnostics; it does not need to own or configure the hardware clocksource.

## Decision

Expose two additive userland syscalls:

- syscall 57 returns the kernel monotonic clock in nanoseconds;
- syscall 58 reports whether the clock is backed by the calibrated invariant TSC.

The userland library provides `uptime_nanos()`, `uptime_micros()`, and `high_resolution_clock_available()`. The compositor uses microseconds internally and reports the available resolution alongside measurements. When invariant TSC is unavailable, the fallback clock remains usable but its coarser resolution must be reported; consumers must not interpret a zero-duration sample as proof that an operation took no time.

The APIs are diagnostic clock access only. They do not promise VSync, scanout completion, or physical display refresh timing.

## Consequences

- Short compositor operations can be measured without changing the display ABI or buffer ownership model.
- The clocksource remains kernel-owned and monotonic.
- Userland can distinguish high-resolution timing from the coarse fallback.
- Two syscall numbers become part of the kernel/userland interface and must remain stable.
- The compositor reports kernel presentation duration as one synchronous syscall interval; GOP scanout completion is not separately observable in the current backend.
