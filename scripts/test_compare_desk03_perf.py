from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

from compare_desk03_perf import main


WORKLOADS = (
    "01-idle",
    "02-terminal-small-updates",
    "03-continuous-overlap-movement",
    "04-long-distance-movement",
    "05-resize-changing-content",
    "06-close-and-underlay-restoration",
    "07-rapid-pointer-and-cursor-overlap",
    "08-concurrent-client-updates",
    "09-resize-restore-original-size",
)


def make_report(
    commit: str,
    *,
    clock_resolution_us: int,
    close_frames: int,
    close_input: int,
    close_damage_pixels: int,
    close_render_calls: int | None = None,
    close_render_us: int | None = None,
    close_compose_us: int | None = None,
) -> dict[str, object]:
    workloads = []
    for name in WORKLOADS:
        is_close = name == "06-close-and-underlay-restoration"
        frames = close_frames if is_close else 10
        input_events = close_input if is_close else 60
        damage_pixels = close_damage_pixels if is_close else 100_000
        render_calls = (
            close_render_calls if close_render_calls is not None else frames
        ) if is_close else frames
        render_us = (
            close_render_us if close_render_us is not None else render_calls * 800
        ) if is_close else render_calls * 800
        compose_us = (
            close_compose_us if close_compose_us is not None else render_calls * 500
        ) if is_close else render_calls * 500
        aggregate = {
            "compositor_work_counters_available": 1,
            "frames": frames,
            "render_calls": render_calls,
            "render_us": render_us,
            "compose_us": compose_us,
            "no_damage": 0,
            "present_calls": frames,
            "present_errors": 0,
            "damage_pixels": damage_pixels,
            "damage_input_pixels_known": damage_pixels // 2,
            "damage_plan_tiles": 4,
            "damage_plan_skipped_tiles": 2,
            "damage_plan_full_tile": 2,
            "damage_plan_regions": 4,
            "damage_plan_us": 30,
            "damage_plan_min_call_us": 5,
            "damage_plan_max_call_us": 10,
            "present_bytes": damage_pixels * 4,
            "ipc": 0,
            "ipc_render_counters_available": 1,
            "ipc_render_requests": 5 if is_close else 3,
            "ipc_render_batches": 2 if is_close else 2,
            "input": input_events,
            "interval_ms": 1_000,
            "effective_fps": 65.0 if name == "03-continuous-overlap-movement" else float(frames),
            "active_fps": 65.0 if name == "03-continuous-overlap-movement" else float(frames),
            "active_input_hz": 66.0 if name == "03-continuous-overlap-movement" else float(input_events),
            "frame_interval_samples": 10,
            "frame_interval_p50_bucket_us": 16_000,
            "frame_interval_p50_over_1s": 0,
            "frame_interval_p95_bucket_us": 33_000,
            "frame_interval_p95_over_1s": 0,
            "render_duration_samples": 10,
            "render_duration_p50_bucket_us": 1_000,
            "render_duration_p50_over_1s": 0,
            "render_duration_p95_bucket_us": 2_000,
            "render_duration_p95_over_1s": 0,
            "input_to_present_samples": 8,
            "input_to_present_p50_bucket_us": 4_000,
            "input_to_present_p50_over_1s": 0,
            "input_to_present_p95_bucket_us": 8_000,
            "input_to_present_p95_over_1s": 0,
            "average_damage_us_per_render": 10.0,
            "average_compose_us_per_render": compose_us / max(render_calls, 1),
            "average_render_us": render_us / max(render_calls, 1),
            "average_compositor_us_per_frame": 120.0,
            "average_cursor_us_per_frame": 8.0,
            "average_compositor_text_glyphs_per_frame": 2.0,
            "average_compositor_text_pixels_per_frame": 30.0,
            "average_compositor_text_render_calls_per_frame": 0.5,
            "average_compositor_text_render_us_per_frame": 12.5,
            "average_compositor_text_render_us_per_call": 25.0,
            "terminal_perf_samples": 1,
            "terminal_render_calls": 2,
            "average_terminal_render_us": 250.0,
            "average_terminal_text_glyphs_per_render": 12.0,
            "average_terminal_text_pixels_per_render": 100.0,
            "average_terminal_text_render_calls_per_render": 3.0,
            "average_terminal_text_render_us_per_render": 7.5,
            "average_terminal_text_render_us_per_call": 2.5,
            "average_compositor_windows_examined_per_frame": 6.0,
            "average_compositor_damage_candidates_per_frame": 2.0,
            "average_compositor_occluded_candidates_per_frame": 1.0,
            "average_compositor_visible_fragments_tested_per_frame": 3.0,
            "average_compositor_client_copied_pixels_per_frame": 4_000.0,
            "average_compositor_client_copied_bytes_per_frame": 16_000.0,
            "average_bulk_copy_ops_per_frame": 3.0,
            "average_bulk_copy_pixels_per_frame": 5_000.0,
            "average_bulk_fill_ops_per_frame": 8.0,
            "average_bulk_fill_pixels_per_frame": 12_000.0,
            "average_line_ops_per_frame": 1.5,
            "average_line_pixels_per_frame": 17.0,
            "average_present_us": 400.0,
            "average_present_bytes": float(damage_pixels * 4 / max(frames, 1)),
            "active_time_percent": 1.0,
            "average_input_regions_per_render": 1.0,
            "damage_overflows": 0,
            "average_output_regions_per_frame": 1.0,
            "average_damage_pixels_per_frame": damage_pixels / max(frames, 1),
            "average_damage_input_pixels_known_per_frame": (damage_pixels // 2) / max(frames, 1),
            "average_damage_plan_us_per_tile": 5.0,
            "plan_rebuilds": 0,
            "average_plan_us": 5.0,
            "average_plan_rebuild_us": 0.0,
            "kernel_perf_available": 1 if clock_resolution_us == 1 else 0,
            "kernel_validation_us": 10.0,
            "kernel_surface_copy_us": 20.0,
            "kernel_composition_us": 30.0,
            "kernel_scanout_write_us": 40.0,
        }
        workloads.append(
            {
                "workload": name,
                "clock_resolution_us": clock_resolution_us,
                "latest_percentiles": {},
                "aggregate": aggregate,
            }
        )
    return {
        "commit": commit,
        "harness_commit": commit,
        "qemu_version": "QEMU test",
        "performance_clock_source": "test",
        "qemu_configuration": {
            "machine": "q35",
            "cpus": 4,
            "guest_ram_mb": 512,
            "firmware": "OVMF",
            "block_device": "VirtIO",
            "network_device": "e1000e",
            "virtio_mode": "modern",
            "input_cadence": 60,
            "cpu_model": "qemu64",
        },
        "resolution": {"width": 1280, "height": 800},
        "visual_checks": [{"passed": True}],
        "workloads": workloads,
    }


class Desk03ComparisonTests(unittest.TestCase):
    def test_empty_current_visual_checks_cannot_pass_acceptance(self) -> None:
        baseline = make_report(
            "baseline",
            clock_resolution_us=1_000,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current = make_report(
            "current",
            clock_resolution_us=1,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current["visual_checks"] = []

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline_path = root / "baseline.json"
            current_path = root / "current.json"
            output_path = root / "comparison.md"
            baseline_path.write_text(json.dumps(baseline), encoding="utf-8")
            current_path.write_text(json.dumps(current), encoding="utf-8")
            original_argv = sys.argv
            try:
                sys.argv = [
                    "compare_desk03_perf.py",
                    str(baseline_path),
                    str(current_path),
                    str(output_path),
                ]
                with self.assertRaisesRegex(SystemExit, "missing or failed framebuffer"):
                    main()
            finally:
                sys.argv = original_argv

    def test_terminal_text_cost_table_is_present_in_comparison(self) -> None:
        baseline = make_report(
            "baseline",
            clock_resolution_us=1_000,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current = make_report(
            "current",
            clock_resolution_us=1,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline_path = root / "baseline.json"
            current_path = root / "current.json"
            output_path = root / "comparison.md"
            baseline_path.write_text(json.dumps(baseline), encoding="utf-8")
            current_path.write_text(json.dumps(current), encoding="utf-8")
            original_argv = sys.argv
            try:
                sys.argv = [
                    "compare_desk03_perf.py",
                    str(baseline_path),
                    str(current_path),
                    str(output_path),
                ]
                with contextlib.redirect_stdout(io.StringIO()):
                    main()
            finally:
                sys.argv = original_argv

            report = output_path.read_text(encoding="utf-8")
            self.assertIn("Current-only terminal-client text raster cost", report)
            self.assertIn("250.00", report)
            self.assertIn("12.00", report)
            self.assertIn("100", report)

    def test_missing_required_workload_cannot_be_omitted_from_comparison(self) -> None:
        baseline = make_report(
            "baseline",
            clock_resolution_us=1_000,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current = make_report(
            "current",
            clock_resolution_us=1,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current["workloads"] = current["workloads"][:-1]

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline_path = root / "baseline.json"
            current_path = root / "current.json"
            output_path = root / "comparison.md"
            baseline_path.write_text(json.dumps(baseline), encoding="utf-8")
            current_path.write_text(json.dumps(current), encoding="utf-8")
            original_argv = sys.argv
            try:
                sys.argv = [
                    "compare_desk03_perf.py",
                    str(baseline_path),
                    str(current_path),
                    str(output_path),
                ]
                with self.assertRaisesRegex(SystemExit, "each of the 9 required workloads"):
                    main()
            finally:
                sys.argv = original_argv

    def test_older_reports_without_compositor_counters_show_zero(self) -> None:
        baseline = make_report(
            "baseline",
            clock_resolution_us=1_000,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current = make_report(
            "current",
            clock_resolution_us=1,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        for workload in current["workloads"]:
            aggregate = workload["aggregate"]
            for key in (
                "compositor_work_counters_available",
                "average_compositor_windows_examined_per_frame",
                "average_compositor_damage_candidates_per_frame",
                "average_compositor_occluded_candidates_per_frame",
                "average_compositor_visible_fragments_tested_per_frame",
                "average_compositor_client_copied_pixels_per_frame",
                "average_compositor_client_copied_bytes_per_frame",
                "average_compositor_text_glyphs_per_frame",
                "average_compositor_text_pixels_per_frame",
                "terminal_perf_samples",
                "terminal_render_calls",
                "average_terminal_render_us",
                "average_terminal_text_glyphs_per_render",
                "average_terminal_text_pixels_per_render",
            ):
                aggregate.pop(key)

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline_path = root / "baseline.json"
            current_path = root / "current.json"
            output_path = root / "comparison.md"
            baseline_path.write_text(json.dumps(baseline), encoding="utf-8")
            current_path.write_text(json.dumps(current), encoding="utf-8")
            original_argv = sys.argv
            try:
                sys.argv = [
                    "compare_desk03_perf.py",
                    str(baseline_path),
                    str(current_path),
                    str(output_path),
                ]
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(main(), 0)
            finally:
                sys.argv = original_argv

            report = output_path.read_text(encoding="utf-8")
            self.assertIn(
                "| 06-close-and-underlay-restoration | unavailable | 0.00 | 0.00 | 0.00 | 0.00 | 0 | 0 |",
                report,
            )
            self.assertIn("| 01-idle | 0 | — | — | — | — |", report)

    def test_render_phase_table_reports_non_overlapping_phase_columns(self) -> None:
        baseline = make_report(
            "baseline",
            clock_resolution_us=1_000,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current = make_report(
            "current",
            clock_resolution_us=1,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline_path = root / "baseline.json"
            current_path = root / "current.json"
            output_path = root / "comparison.md"
            baseline_path.write_text(json.dumps(baseline), encoding="utf-8")
            current_path.write_text(json.dumps(current), encoding="utf-8")
            original_argv = sys.argv
            try:
                sys.argv = [
                    "compare_desk03_perf.py",
                    str(baseline_path),
                    str(current_path),
                    str(output_path),
                ]
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(main(), 0)
            finally:
                sys.argv = original_argv

            report = output_path.read_text(encoding="utf-8")
            self.assertIn(
                "| 01-idle | 10.00 | 5.00 | 500.00 | 120.00 | 8.00 | 2.00 | 30 |",
                report,
            )
            self.assertIn(
                "| 03-continuous-overlap-movement | 65.00 / 65.00 | +0.0% |",
                report,
            )

    def test_report_uses_merged_histogram_percentiles_and_marks_missing_data(self) -> None:
        baseline = make_report(
            "baseline",
            clock_resolution_us=1_000,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current = make_report(
            "current",
            clock_resolution_us=1,
            close_frames=3,
            close_input=4,
            close_damage_pixels=100,
        )
        current["workloads"][1]["aggregate"]["input_to_present_samples"] = 0

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline_path = root / "baseline.json"
            current_path = root / "current.json"
            output_path = root / "comparison.md"
            baseline_path.write_text(json.dumps(baseline), encoding="utf-8")
            current_path.write_text(json.dumps(current), encoding="utf-8")
            original_argv = sys.argv
            try:
                sys.argv = [
                    "compare_desk03_perf.py",
                    str(baseline_path),
                    str(current_path),
                    str(output_path),
                ]
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(main(), 0)
            finally:
                sys.argv = original_argv

            report = output_path.read_text(encoding="utf-8")
            self.assertIn(
                "| 01-idle | 10 | ≤16,000 / ≤33,000 | ≤1,000 / ≤2,000 | ≤4,000 / ≤8,000 |",
                report,
            )
            self.assertIn(
                "| 02-terminal-small-updates | 10 | ≤16,000 / ≤33,000 | ≤1,000 / ≤2,000 | unavailable / unavailable |",
                report,
            )

    def test_report_includes_frame_counts_and_total_damage(self) -> None:
        baseline = make_report(
            "baseline",
            clock_resolution_us=1_000,
            close_frames=3,
            close_input=4,
            close_damage_pixels=608_200,
            close_render_calls=4,
            close_render_us=60_000,
            close_compose_us=50_000,
        )
        current = make_report(
            "current",
            clock_resolution_us=1,
            close_frames=2,
            close_input=4,
            close_damage_pixels=155_236,
            close_render_calls=2,
            close_render_us=13_188,
            close_compose_us=9_423,
        )

        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            baseline_path = root / "baseline.json"
            current_path = root / "current.json"
            output_path = root / "comparison.md"
            baseline_path.write_text(json.dumps(baseline), encoding="utf-8")
            current_path.write_text(json.dumps(current), encoding="utf-8")
            original_argv = sys.argv
            try:
                sys.argv = [
                    "compare_desk03_perf.py",
                    str(baseline_path),
                    str(current_path),
                    str(output_path),
                ]
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(main(), 0)
            finally:
                sys.argv = original_argv

            report = output_path.read_text(encoding="utf-8")
            self.assertIn("## Workload volume and total work", report)
            self.assertIn(
                "|---|---:|---:|---:|---:|---:|---:|---:|",
                report,
            )
            self.assertIn("## Current-only userland composition cost", report)
            self.assertIn("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|", report)
            self.assertIn("|---|---:|---:|---:|---:|---:|---:|---:|---:|", report)
            self.assertIn("## Current-only IPC render batching", report)
            self.assertIn("| Workload | Samples | Terminal render calls | Terminal render µs/call | Text glyphs/render | Text pixels/render | Text calls/render | Text raster µs/render | Text µs/call |", report)
            self.assertIn("| Workload | Copy ops/frame | Copied pixels/frame | Fill ops/frame | Filled pixels/frame | Diagonal lines/frame | Line pixels/frame |", report)
            self.assertIn("| 06-close-and-underlay-restoration | 3.00 | 5000 | 8.00 | 12000 | 1.50 | 17 |", report)
            self.assertIn("| 06-close-and-underlay-restoration | measured | 5 | 2 | 3 |", report)
            self.assertIn("| 06-close-and-underlay-restoration | 10.00 | 5.00 | 4711.50 | 120.00 | 8.00 | 2.00 | 30 | 0.50 | 12.50 | 25.00 |", report)
            self.assertIn("| 06-close-and-underlay-restoration | 1 | 2 | 250.00 | 12.00 | 100 | 3.00 | 7.50 | 2.50 |", report)
            self.assertIn("## Current-only scene candidate and client-copy work", report)
            self.assertIn(
                "| 06-close-and-underlay-restoration | measured | 6.00 | 2.00 | 1.00 | 3.00 | 4000 | 16000 |",
                report,
            )
            self.assertIn("Skipped empty tiles", report)
            self.assertIn("Planner full-tile promotions", report)
            self.assertIn(
                "| 06-close-and-underlay-restoration | 1.00 | 0 | 4 | 2 | 2 | 4 | 5.00 | 38809 | 77618 | 1.00 |",
                report,
            )
            self.assertIn(
                "| 06-close-and-underlay-restoration | — / — | n/a |",
                report,
            )
            self.assertIn(
                "| 06-close-and-underlay-restoration | 3 / 2 | 4 / 4 | 4 / 2 | 60.00 / 13.19 | 50.00 / 9.42 | 0 | 608200 / 155236 |",
                report,
            )


if __name__ == "__main__":
    unittest.main()
