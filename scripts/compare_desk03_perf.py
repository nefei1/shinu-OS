#!/usr/bin/env python3
"""Compare pinned DESK-03 baseline and current QEMU workload reports."""

from __future__ import annotations

import json
import sys
from pathlib import Path


def ratio(numerator: float, denominator: float) -> float | None:
    return numerator / denominator if denominator else None


def delta_percent(current: float, baseline: float) -> str:
    if baseline == 0:
        return "n/a"
    return f"{(current / baseline - 1) * 100:+.1f}%"


def fmt(value: float | None, digits: int = 2) -> str:
    return "n/a" if value is None else f"{value:.{digits}f}"

def histogram_percentile_label(
    aggregate: dict[str, object], metric: str, percentile: int
) -> str:
    if aggregate.get(f"{metric}_samples", 0) == 0:
        return "unavailable"
    if aggregate.get(f"{metric}_p{percentile}_over_1s", 0) == 1:
        return ">1,000,000"
    value = aggregate.get(f"{metric}_p{percentile}_bucket_us", 0)
    return f"≤{value:,}"


def main() -> int:
    if len(sys.argv) != 4:
        raise SystemExit("usage: compare_desk03_perf.py BASELINE.json CURRENT.json OUTPUT.md")
    baseline = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    current = json.loads(Path(sys.argv[2]).read_text(encoding="utf-8"))
    output = Path(sys.argv[3])

    if baseline["qemu_version"] != current["qemu_version"]:
        raise SystemExit("baseline/current QEMU versions differ")
    if baseline["resolution"] != current["resolution"]:
        raise SystemExit("baseline/current framebuffer resolutions differ")
    for field in ("machine", "cpus", "guest_ram_mb", "firmware", "block_device", "network_device", "virtio_mode", "input_cadence"):
        if baseline["qemu_configuration"].get(field) != current["qemu_configuration"].get(field):
            raise SystemExit(f"baseline/current QEMU configuration differs: {field}")
    # Older baseline artifacts predate explicit CPU-model recording. Their
    # omitted model is QEMU's documented x86_64 default, qemu64.
    baseline_cpu_model = baseline["qemu_configuration"].get("cpu_model", "qemu64")
    current_cpu_model = current["qemu_configuration"].get("cpu_model", "qemu64")
    if baseline_cpu_model != current_cpu_model:
        raise SystemExit(
            f"baseline/current QEMU CPU model differs: {baseline_cpu_model!r} != {current_cpu_model!r}"
        )

    required_workloads = {
        "01-idle",
        "02-terminal-small-updates",
        "03-continuous-overlap-movement",
        "04-long-distance-movement",
        "05-resize-changing-content",
        "06-close-and-underlay-restoration",
        "07-rapid-pointer-and-cursor-overlap",
        "08-concurrent-client-updates",
        "09-resize-restore-original-size",
    }

    def workload_index(report: dict[str, object], label: str) -> dict[str, dict[str, object]]:
        workload_items = report.get("workloads")
        if not isinstance(workload_items, list):
            raise SystemExit(f"{label} report has no workload list")
        workload_names = [
            item.get("workload") if isinstance(item, dict) else None
            for item in workload_items
        ]
        if (
            any(not isinstance(name, str) for name in workload_names)
            or len(workload_names) != len(required_workloads)
            or len(set(workload_names)) != len(required_workloads)
            or set(workload_names) != required_workloads
        ):
            raise SystemExit(
                f"{label} report must contain each of the 9 required workloads exactly once"
            )
        return {item["workload"]: item for item in workload_items}

    base_workloads = workload_index(baseline, "baseline")
    current_workloads = workload_index(current, "current")
    names = sorted(required_workloads)
    baseline_visual_checks = baseline.get("visual_checks")
    current_visual_checks = current.get("visual_checks")
    baseline_visual_ok = bool(baseline_visual_checks) and all(
        item.get("passed") is True for item in baseline_visual_checks
    )
    current_visual_ok = bool(current_visual_checks) and all(
        item.get("passed") is True for item in current_visual_checks
    )
    if not current_visual_ok:
        raise SystemExit(
            "current compositor has missing or failed framebuffer restoration checks"
        )

    primary = current_workloads["03-continuous-overlap-movement"]["aggregate"]
    primary_fps = primary.get("active_fps", primary["effective_fps"])
    primary_input_hz = primary.get(
        "active_input_hz",
        primary.get("input", 0) * 1_000 / max(primary.get("interval_ms", 0), 1),
    )
    kernel_perf_available = all(
        item["aggregate"].get("kernel_perf_available", 0) == 1
        for item in current["workloads"]
    )
    minimum_status = (
        "met" if primary_fps >= 30.0 and primary_input_hz >= 30.0 else "not met"
    )
    target_status = (
        "met" if primary_fps >= 60.0 and primary_input_hz >= 60.0 else "not met"
    )
    lines = [
        "# DESK-03-PERF baseline comparison",
        "",
        f"- Baseline guest commit: `{baseline['commit']}`",
        f"- Current guest commit: `{current['commit']}`",
        f"- Harness commit: `{current['harness_commit']}`",
        f"- QEMU: {current['qemu_version']}",
        f"- Performance clock: {current.get('performance_clock_source', 'legacy-unknown')}.",
        f"- Kernel component timing: {'available' if kernel_perf_available else 'unavailable'}.",
        f"- Configuration: q35, CPU qemu64, 4 vCPU, 512 MiB, OVMF, VirtIO modern, e1000e, {current['resolution']['width']}x{current['resolution']['height']}",
        f"- Primary continuous-movement workload: {primary_fps:.2f} FPS; 30 FPS minimum {minimum_status}; 60 FPS target {target_status}.",
        f"- Primary input stimulus: {primary_input_hz:.2f} events/s; 30 Hz minimum {'met' if primary_input_hz >= 30.0 else 'not met'}; 60 Hz target {'met' if primary_input_hz >= 60.0 else 'not met'}.",
        f"- Clock resolution: baseline {baseline['workloads'][0]['clock_resolution_us']} µs; current {current['workloads'][0]['clock_resolution_us']} µs.",
        f"- Framebuffer restoration checks: baseline {'PASS' if baseline_visual_ok else 'FAIL'}; current {'PASS' if current_visual_ok else 'FAIL'}.",
        "- Baseline timing is millisecond-quantized; compare common counters/rates, not sub-ms operation times. Current-only latency percentiles, kernel-path timings, and present-byte counts are reported separately.",
        "",
        "| Workload | Active FPS baseline/current (continuous only) | FPS Δ | Render µs/call baseline/current | Present µs/call baseline/current | Presents/frame baseline/current | Damage px/frame baseline/current | Present bytes/call current | Effective present MB/s current | Kernel validation/copy/compose/scanout µs/interval current | Desktop active time baseline/current |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]

    for name in names:
        b = base_workloads[name]["aggregate"]
        c = current_workloads[name]["aggregate"]
        if name in {"03-continuous-overlap-movement", "04-long-distance-movement"}:
            b_fps = b.get("active_fps", b["effective_fps"])
            c_fps = c.get("active_fps", c["effective_fps"])
            b_fps_text = f"{b_fps:.2f}"
            c_fps_text = f"{c_fps:.2f}"
            fps_delta_text = delta_percent(c_fps, b_fps)
        else:
            # Finite input/client event sequences are not sustained frame
            # stimuli; frames per interval is not a throughput measurement.
            b_fps_text = "—"
            c_fps_text = "—"
            fps_delta_text = "n/a"
        b_ppf = ratio(b["present_calls"], b["frames"])
        c_ppf = ratio(c["present_calls"], c["frames"])
        b_damage = ratio(b["damage_pixels"], b["frames"])
        c_damage = ratio(c["damage_pixels"], c["frames"])
        effective_present_mbps = ratio(
            c["average_present_bytes"], c["average_present_us"]
        )
        kernel_present = " / ".join(
            fmt(c[key], 1)
            for key in (
                "kernel_validation_us",
                "kernel_surface_copy_us",
                "kernel_composition_us",
                "kernel_scanout_write_us",
            )
        )
        lines.append(
            f"| {name} | {b_fps_text} / {c_fps_text} | {fps_delta_text} | "
            f"{b['average_render_us']:.1f} / {c['average_render_us']:.1f} | "
            f"{b['average_present_us']:.1f} / {c['average_present_us']:.1f} | "
            f"{fmt(b_ppf)} / {fmt(c_ppf)} | {fmt(b_damage, 0)} / {fmt(c_damage, 0)} | "
            f"{c['average_present_bytes']:.1f} | "
            f"{fmt(effective_present_mbps, 1)} | "
            f"{kernel_present} | "
            f"{b.get('active_time_percent', 0.0):.1f}% / {c.get('active_time_percent', 0.0):.1f}% |"
        )

    volume_rows = []
    for name in names:
        b = base_workloads[name]["aggregate"]
        c = current_workloads[name]["aggregate"]
        b_render_calls = int(b.get("render_calls", b.get("frames", 0)))
        c_render_calls = int(c.get("render_calls", c.get("frames", 0)))
        b_render_us = float(b.get("render_us", b.get("average_render_us", 0.0) * b_render_calls))
        c_render_us = float(c.get("render_us", c.get("average_render_us", 0.0) * c_render_calls))
        b_compose_us = float(
            b.get("compose_us", b.get("average_compose_us_per_render", 0.0) * b_render_calls)
        )
        c_compose_us = float(
            c.get("compose_us", c.get("average_compose_us_per_render", 0.0) * c_render_calls)
        )
        volume_rows.append(
            f"| {name} | {b.get('frames', 0)} / {c.get('frames', 0)} | "
            f"{b.get('input', 0)} / {c.get('input', 0)} | "
            f"{b_render_calls} / {c_render_calls} | "
            f"{b_render_us / 1_000.0:.2f} / {c_render_us / 1_000.0:.2f} | "
            f"{b_compose_us / 1_000.0:.2f} / {c_compose_us / 1_000.0:.2f} | "
            f"{c.get('pointer_motion_coalesced', 0)} | "
            f"{b.get('damage_pixels', 0)} / {c.get('damage_pixels', 0)} |"
        )

    lines.extend([
        "",
        "## Workload volume and total work",
        "",
        "FPS is meaningful only for the two sustained movement workloads. Event-driven workloads are compared by frame and render-call counts, total render/compose time, damage volume, and input-to-present latency.",
        "",
        "| Workload | Frames baseline/current | Input events baseline/current | Render calls baseline/current | Total render ms baseline/current | Total compose ms baseline/current | Coalesced pointer motions current | Total damage pixels baseline/current |",
        "|---|---:|---:|---:|---:|---:|---:|---:|",
        *volume_rows,
    ])

    damage_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        damage_rows.append(
            f"| {name} | {aggregate.get('average_input_regions_per_render', 0.0):.2f} | "
            f"{aggregate.get('damage_overflows', 0)} | "
            f"{aggregate.get('damage_plan_tiles', 0)} | "
            f"{aggregate.get('damage_plan_skipped_tiles', 0)} | "
            f"{aggregate.get('damage_plan_full_tile', 0)} | "
            f"{aggregate.get('damage_plan_regions', 0)} | "
            f"{aggregate.get('average_damage_plan_us_per_tile', 0.0):.2f} | "
            f"{aggregate.get('average_damage_input_pixels_known_per_frame', 0.0):.0f} | "
            f"{aggregate.get('average_damage_pixels_per_frame', 0.0):.0f} | "
            f"{aggregate.get('average_output_regions_per_frame', 0.0):.2f} |"
        )

    plan_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        plan_rows.append(
            f"| {name} | {aggregate.get('average_plan_us', 0.0):.2f} | "
            f"{aggregate.get('plan_rebuilds', 0)} | "
            f"{aggregate.get('average_plan_rebuild_us', 0.0):.2f} |"
        )

    composition_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        composition_rows.append(
            f"| {name} | {aggregate.get('average_damage_us_per_render', 0.0):.2f} | "
            f"{aggregate.get('average_plan_us', 0.0):.2f} | "
            f"{aggregate.get('average_compose_us_per_render', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_us_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_cursor_us_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_text_glyphs_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_text_pixels_per_frame', 0.0):.0f} | "
            f"{aggregate.get('average_compositor_text_render_calls_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_text_render_us_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_text_render_us_per_call', 0.0):.2f} |"
        )

    terminal_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        terminal_samples = aggregate.get("terminal_perf_samples", 0)
        if terminal_samples:
            terminal_rows.append(
                f"| {name} | {terminal_samples} | {aggregate.get('terminal_render_calls', 0)} | "
                f"{aggregate.get('average_terminal_render_us', 0.0):.2f} | "
                f"{aggregate.get('average_terminal_text_glyphs_per_render', 0.0):.2f} | "
                f"{aggregate.get('average_terminal_text_pixels_per_render', 0.0):.0f} | "
                f"{aggregate.get('average_terminal_text_render_calls_per_render', 0.0):.2f} | "
                f"{aggregate.get('average_terminal_text_render_us_per_render', 0.0):.2f} | "
                f"{aggregate.get('average_terminal_text_render_us_per_call', 0.0):.2f} |"
            )
        else:
            terminal_rows.append(f"| {name} | 0 | — | — | — | — | — | — | — |")

    ipc_batch_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        available = aggregate.get("ipc_render_counters_available", 0) == 1
        requests = aggregate.get("ipc_render_requests", 0)
        batches = aggregate.get("ipc_render_batches", 0)
        coalesced = max(0, requests - batches)
        if available:
            ipc_batch_rows.append(
                f"| {name} | measured | {requests} | {batches} | {coalesced} |"
            )
        else:
            ipc_batch_rows.append(f"| {name} | unavailable | — | — | — |")

    raster_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        raster_rows.append(
            f"| {name} | {aggregate.get('average_bulk_copy_ops_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_bulk_copy_pixels_per_frame', 0.0):.0f} | "
            f"{aggregate.get('average_bulk_fill_ops_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_bulk_fill_pixels_per_frame', 0.0):.0f} | "
            f"{aggregate.get('average_line_ops_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_line_pixels_per_frame', 0.0):.0f} |"
        )

    latency_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        latency_rows.append(
            f"| {name} | {aggregate.get('frame_interval_samples', 0)} | "
            f"{histogram_percentile_label(aggregate, 'frame_interval', 50)} / "
            f"{histogram_percentile_label(aggregate, 'frame_interval', 95)} | "
            f"{histogram_percentile_label(aggregate, 'render_duration', 50)} / "
            f"{histogram_percentile_label(aggregate, 'render_duration', 95)} | "
            f"{histogram_percentile_label(aggregate, 'input_to_present', 50)} / "
            f"{histogram_percentile_label(aggregate, 'input_to_present', 95)} |"
        )

    candidate_work_rows = []
    for name in names:
        aggregate = current_workloads[name]["aggregate"]
        counter_status = (
            "measured"
            if aggregate.get("compositor_work_counters_available", 0) == 1
            else "unavailable"
        )
        candidate_work_rows.append(
            f"| {name} | {counter_status} | "
            f"{aggregate.get('average_compositor_windows_examined_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_damage_candidates_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_occluded_candidates_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_visible_fragments_tested_per_frame', 0.0):.2f} | "
            f"{aggregate.get('average_compositor_client_copied_pixels_per_frame', 0.0):.0f} | "
            f"{aggregate.get('average_compositor_client_copied_bytes_per_frame', 0.0):.0f} |"
        )

    lines.extend([
        "",
        "## Current-only IPC render batching",
        "",
        "Requests count IPC messages that changed retained visual state; batches count end-of-event-loop compositions requested by IPC. The difference is the number of IPC render requests absorbed into an existing batch. Creation's synchronous initial-frame handshake is excluded.",
        "",
        "| Workload | Counter availability | IPC render requests | IPC render batches | Requests coalesced |",
        "|---|---|---:|---:|---:|",
        *ipc_batch_rows,
    ])

    lines.extend([
        "",
        "## Current-only bulk raster work",
        "",
        "Counts are collected only while each output tile is being composed and its cursor damage is drawn. They cover Canvas row-copy, fill/clear, and diagonal line operations. Pixel counts are actual clipped destination pixels, not damage-area estimates.",
        "",
        "| Workload | Copy ops/frame | Copied pixels/frame | Fill ops/frame | Filled pixels/frame | Diagonal lines/frame | Line pixels/frame |",
        "|---|---:|---:|---:|---:|---:|---:|",
        *raster_rows,
    ])

    lines.extend([
        "",
        "## Current-only userland composition cost",
        "",
        "Damage bookkeeping, retained-plan preparation, and the remaining composition phase are reported as non-overlapping portions of render time. Compositor and cursor timings are nested detail within the composition phase; kernel presentation is excluded.",
        "",
        "| Workload | Damage µs/render call | Plan µs/render call | Compose µs/render call | Compositor µs/frame | Cursor µs/frame | Text glyphs/frame | Text pixels/frame | Text calls/frame | Text raster µs/frame | Text µs/call |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        *composition_rows,
    ])

    lines.extend([
        "",
        "## Current-only terminal-client text raster cost",
        "",
        "Terminal counters are emitted by the separate terminal process. Their reporting intervals are event-driven and can straddle workload boundaries; treat these as attribution signals, not exact per-workload timing comparisons. Render time covers the terminal's complete Canvas render call, while glyph/pixel/time values count terminal-owned text rasterization.",
        "",
        "| Workload | Samples | Terminal render calls | Terminal render µs/call | Text glyphs/render | Text pixels/render | Text calls/render | Text raster µs/render | Text µs/call |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
        *terminal_rows,
    ])

    lines.extend([
        "",
        "## Current-only scene candidate and client-copy work",
        "",
        "Candidate counters are accumulated during damage composition. Windows examined counts retained render-plan elements visited during candidate discovery; damage candidates counts outer bounds intersecting the clipped damage; occluded candidates counts intersecting candidates skipped below the opaque z-order floor; visible fragments tested counts precomputed fragments considered for each intersecting client damage; client copied pixels counts clipped client-buffer pixels submitted to row-copy operations. These are operation/work counters, not elapsed time. Client copied bytes are derived from copied pixels using the XRGB8888 four-byte pixel width. Missing fields in older guest reports are shown as zero with counter availability marked as unavailable.",
        "",
        "| Workload | Counter availability | Windows examined/frame | Damage candidates/frame | Occluded candidates/frame | Visible fragments tested/frame | Client copied pixels/frame | Client copied bytes/frame (XRGB8888) |",
        "|---|---|---:|---:|---:|---:|---:|---:|",
        *candidate_work_rows,
    ])

    lines.extend([
        "",
        "## Current-only damage representation",
        "",
        "The pinned baseline predates input-region and overflow instrumentation. Planner tiles counts only tiles with intersecting damage; skipped empty tiles avoid the planner and compositor. Full-tile promotions are separate from overflow fallbacks. Input pixels are exact clipped union area for planned non-overflow tiles; planned pixels include conservative full-tile repaint area and count overlap only once.",
        "",
        "| Workload | Input regions/render | Overflow fallbacks | Planner tiles | Skipped empty tiles | Planner full-tile promotions | Planner region tiles | Planner µs/tile | Known input px/frame | Planned px/frame | Output regions/frame |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        *damage_rows,
        "",
        "## Current-only retained-plan cost",
        "",
        "The pinned baseline predates retained-plan instrumentation. Plan preparation includes the cached-plan check and any scene rebuild; average rebuild time is measured only on intervals where the plan was rebuilt.",
        "",
        "| Workload | Plan preparation µs/render current | Plan rebuilds current | Average rebuild µs current |",
        "|---|---:|---:|---:|",
        *plan_rows,
        "",
        "## Current-only latency distributions",
        "",
        "Percentiles are calculated after merging fixed guest histogram buckets across every captured report interval, rather than averaging interval-level percentiles. Values are inclusive bucket upper bounds; >1,000,000 denotes the open-ended bucket above one second. unavailable means the artifact predates bucket telemetry or contains no samples.",
        "",
        "| Workload | Frame interval samples | Frame interval p50/p95 µs | Render duration p50/p95 µs | Input-to-present p50/p95 µs |",
        "|---|---:|---:|---:|---:|",
        *latency_rows,
        "",
        "## Interpretation notes",
        "",
        "- `FPS` is frames divided by the guest monotonic wall interval (`interval_ms`), except movement workloads 03 and 04, which use the host-measured active drag duration so report-wake idle time does not dilute movement throughput; neither value is a VSync rate.",
        "- Active FPS is displayed only for sustained movement workloads 03 and 04; finite event-driven workloads are not throughput tests.",
        "- Guest phase timings are elapsed per-CPU TSC intervals, not task CPU-cycle accounting; preemption and interrupt/scheduler delays can inflate a short stage. Treat planner_us as attribution telemetry, not isolated algorithm CPU cost.",
        "- The 30/60 FPS status also requires the desktop to receive at least 30/60 input events per second during the measured primary drag; otherwise the result is stimulus-limited.",
        "- Desktop active time is measured against the full guest wall interval; unaccounted time includes scheduler time outside the desktop event loop.",
        "- `Present µs/call` measures the synchronous userland-to-kernel display syscall/output path; physical scanout completion is not observable.",
        "- `Presents/frame` is useful for detecting repeated output submissions. `Damage px/frame` is the exact planned union area after per-tile damage planning; `Known input px/frame` excludes frames that required the conservative overflow fallback.",
        "- `Present bytes/call` is available only in the current high-resolution instrumentation and measures the sum of submitted damage-region bytes before the kernel copy/scanout path.",
        "- Effective present MB/s is submitted damage bytes divided by synchronous present time; it is an end-to-end throughput indicator, not a standalone scanout bandwidth measurement.",
        "- Kernel validation, surface copy, composition, and scanout-write times are measured inside the synchronous display path. Physical scanout completion remains unobservable.",
        "- Screenshots and raw SHINU_PERF samples are stored beside these reports in the CI artifact.",
        "",
    ])
    output.write_text("\n".join(lines), encoding="utf-8")
    print("\n".join(lines))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
