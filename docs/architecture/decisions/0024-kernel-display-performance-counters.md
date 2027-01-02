# ADR 0024: Kernel display-path performance counters

- **Status:** proposed
- **Date:** 2026-12-29
- **Roadmap item:** DESK-03-PERF
- **Implementation brief:** [Brief 034](https://github.com/nefei1/briefs/blob/main/shinu-os/briefs/034-desktop-compositor-correctness-and-performance.md)
- **Depends on:** ADR 0018 — Kernel-owned display composition; ADR 0022 — Batched multi-rectangle display presentation; ADR 0023 — High-resolution monotonic clock access for userland diagnostics

> Proposed diagnostic ABI. Do not mark accepted until the host tests, kernel/userland build, QEMU visual assertions, and the required 4-vCPU benchmark pass.

## Context

The userland compositor can measure damage calculation, its own composition, and the complete synchronous display syscall. The complete present_us interval does not independently identify kernel request validation, copying into the kernel-owned surface, software output composition, or the final synchronous GOP write path. Inferring those components from the userland duration would be misleading.

DESK-03-PERF needs component timings at sub-millisecond resolution while preserving the kernel-owned scanout boundary. The current GOP path does not expose a page-flip, vblank, or physical scanout-completion event.

## Decision

Add syscall 60, restricted to the active display service, to read interval deltas from kernel display-path counters.

The versioned repr(C) DisplayPerfCounters result has version 1 and an exact size field. It contains:
- a flags word; bit 0 means the calibrated high-resolution performance clock is available;
- cumulative nanoseconds spent validating successful surface-present requests;
- cumulative nanoseconds copying and normalizing submitted pixels into the kernel-owned surface;
- cumulative nanoseconds in damage transformation and software composition, excluding the separately measured output-present interval;
- cumulative nanoseconds in the synchronous output backend's scanout-write path for userland display-service composition/presentation only. Kernel console mirroring and diagnostic text output are deliberately excluded; otherwise serial diagnostics would be counted as compositor scanout work.

The renderer carries an explicit measurement-scope flag to the output backend. Userland display-service composition enables scanout timing; kernel console composition disables it. This keeps the kernel component interval aligned with the userland compositor's own present calls and prevents the terminal mirror of performance logs from contaminating the next sample.

The seven performance diagnostic lines are batched into one bounded stderr write. The next measurement interval starts after that write completes, so console mirroring is neither included in scanout totals nor charged to the next compositor-throughput interval.

Counters use monotonic atomic totals. A successful read returns the delta since the previous read; it does not reset the underlying totals. This keeps composition's scanout subtraction valid if a report read races with a display operation. The userland desktop reads once per reporting interval, not once per frame. Timing hooks are compiled only for the freestanding kernel target when the qemu-perf-counter feature is enabled; other builds keep the versioned syscall available but return a clock-invalid zero snapshot.

The syscall validates the exact output-structure size, validates the complete user output range as writable, and checks the existing display-service capability before copying the result. It does not expose a framebuffer pointer or grant additional display ownership.

scanout_write_ns measures the synchronous backend write call, including the GOP framebuffer writes. It does not represent physical scanout completion, vblank, or monitor refresh. The existing SurfacePresentRequest ABI v2 and its ownership/synchronization semantics remain unchanged.

## Alternatives considered

- Keep only userland present_us: preserves the ABI but cannot distinguish kernel validation/copy/composition/scanout costs.
- Emit a serial timing line for every present: perturbs the measured path, creates high-volume logs, and makes interval correlation with the desktop workloads unreliable. Even interval-level diagnostic output is mirrored to the kernel console, so console scanout must be excluded from the compositor-specific counter rather than treated as userland presentation.
- Extend SurfacePresentRequest: mixes diagnostic output with the established request ABI and changes every client request for data that is naturally interval-scoped.
- Infer kernel component times by subtracting userland measurements: cannot reliably isolate nested synchronous work and would report estimates as measurements.

## Consequences

- Syscall number 60 and the version-1 48-byte result structure become a narrow diagnostic kernel/userland contract.
- The display-service capability remains the authorization boundary; other processes cannot read the counters.
- One syscall per performance-report interval adds negligible steady-state overhead compared with per-frame tracing.
- The QEMU harness can report kernel validation, surface-copy, composition, and scanout-write totals alongside userland timings and submitted damage bytes.
- The current GOP backend still cannot report physical scanout completion. No VSync or 60 Hz presentation guarantee is introduced.
- The ABI remains proposed until the complete DESK-03-PERF verification matrix passes.
