from __future__ import annotations

import unittest

from qemu_userland_test import (
    aggregate_perf_histogram,
    has_compositor_work_counters,
    parse_perf_report_chunk,
    parse_terminal_perf_reports,
    sum_perf_counter,
    xrgb8888_copy_bytes,
)


class GuestPerfReportParserTests(unittest.TestCase):
    def test_parses_compositor_fields_from_multiline_perf_report(self) -> None:
        chunk = (
            "frames=4 render_calls=4 present_calls=4 pixels=128\n"
            "SHINU_PERF_LOOP ipc=9 ipc_render_requests=4 ipc_render_batches=2\n"
            "SHINU_PERF_DAMAGE planner_tiles=2 planner_us=6100 "
            "planner_min_us=45 planner_max_us=6055\n"
            "SHINU_PERF_COMPOSITOR window_us=900 cursor_us=80 "
            "windows_examined=24 damage_candidates=8 occluded_candidates=4 "
            "visible_fragments_tested=12 copied_pixels=4096 text_glyphs=7 text_pixels=128 text_render_us=41 text_render_calls=2 line_ops=3 line_pixels=17\n"
            "SHINU_PERF_PRESENTATION present_us=700 present_bytes=512\n"
            "SHINU_PERF_HIST fi0=2 fi1=0 fi2=1 fi15=0"
        )

        parsed = parse_perf_report_chunk(chunk)

        self.assertEqual(parsed["frames"], "4")
        self.assertEqual(parsed["ipc_render_requests"], "4")
        self.assertEqual(parsed["ipc_render_batches"], "2")
        self.assertEqual(parsed["planner_tiles"], "2")
        self.assertEqual(parsed["planner_us"], "6100")
        self.assertEqual(parsed["planner_min_us"], "45")
        self.assertEqual(parsed["planner_max_us"], "6055")
        self.assertEqual(parsed["window_us"], "900")
        self.assertEqual(parsed["windows_examined"], "24")
        self.assertEqual(parsed["damage_candidates"], "8")
        self.assertEqual(parsed["occluded_candidates"], "4")
        self.assertEqual(parsed["visible_fragments_tested"], "12")
        self.assertEqual(parsed["copied_pixels"], "4096")
        self.assertEqual(parsed["text_glyphs"], "7")
        self.assertEqual(parsed["text_pixels"], "128")
        self.assertEqual(parsed["text_render_us"], "41")
        self.assertEqual(parsed["text_render_calls"], "2")
        self.assertEqual(parsed["line_ops"], "3")
        self.assertEqual(parsed["line_pixels"], "17")
        self.assertEqual(parsed["present_bytes"], "512")
        self.assertEqual(parsed["fi0"], "2")
        self.assertEqual(parsed["fi2"], "1")
        self.assertEqual(parsed["fi15"], "0")

    def test_terminal_perf_records_are_parsed_separately_from_compositor_reports(self) -> None:
        log = (
            "SHINU_PERF_TERMINAL interval_ms=1200 render_calls=3 render_us=900 "
            "text_glyphs=80 text_pixels=640 text_render_us=120 text_render_calls=4\n"
            "SHINU_PERF frames=4 render_calls=4\n"
            "SHINU_PERF_TERMINAL interval_ms=1000 render_calls=2 render_us=500 "
            "text_glyphs=20 text_pixels=160 text_render_us=80 text_render_calls=2\n"
        )

        terminal = parse_terminal_perf_reports(log)

        self.assertEqual(len(terminal), 2)
        self.assertEqual(sum_perf_counter(terminal, "render_calls"), 5)
        self.assertEqual(sum_perf_counter(terminal, "render_us"), 1400)
        self.assertEqual(sum_perf_counter(terminal, "text_glyphs"), 100)
        self.assertEqual(sum_perf_counter(terminal, "text_pixels"), 800)
        self.assertEqual(sum_perf_counter(terminal, "text_render_us"), 200)
        self.assertEqual(sum_perf_counter(terminal, "text_render_calls"), 6)

    def test_sums_compositor_counters_across_report_intervals(self) -> None:
        samples = [
            {
                "windows_examined": "12",
                "copied_pixels": "2048",
                "ipc_render_requests": "3",
                "ipc_render_batches": "2",
            },
            {
                "windows_examined": "8",
                "copied_pixels": "1024",
                "text_glyphs": "3",
                "text_pixels": "50",
                "line_ops": "2",
                "line_pixels": "9",
                "ipc_render_requests": "4",
                "ipc_render_batches": "1",
            },
        ]

        self.assertEqual(sum_perf_counter(samples, "windows_examined"), 20)
        self.assertEqual(sum_perf_counter(samples, "ipc_render_requests"), 7)
        self.assertEqual(sum_perf_counter(samples, "ipc_render_batches"), 3)
        self.assertEqual(sum_perf_counter(samples, "copied_pixels"), 3072)
        self.assertEqual(sum_perf_counter(samples, "text_glyphs"), 3)
        self.assertEqual(sum_perf_counter(samples, "text_pixels"), 50)
        self.assertEqual(sum_perf_counter(samples, "line_ops"), 2)
        self.assertEqual(sum_perf_counter(samples, "line_pixels"), 9)

    def test_counter_availability_distinguishes_legacy_reports_from_measured_zero(self) -> None:
        self.assertFalse(has_compositor_work_counters([{"frames": "0"}]))
        self.assertTrue(has_compositor_work_counters([{"windows_examined": "0"}]))
        self.assertTrue(
            has_compositor_work_counters(
                [{"frames": "0"}, {"windows_examined": "0"}]
            )
        )

    def test_xrgb8888_pixel_count_converts_to_exact_byte_volume(self) -> None:
        self.assertEqual(xrgb8888_copy_bytes(0), 0)
        self.assertEqual(xrgb8888_copy_bytes(17), 68)

    def test_histogram_buckets_are_merged_before_workload_percentiles(self) -> None:
        samples = [
            {"fi0": "2", "fi4": "1", "fi15": "0"},
            {"fi0": "1", "fi4": "2", "fi15": "1"},
        ]

        result = aggregate_perf_histogram(samples, "fi")

        self.assertEqual(result, {
            "samples": 7,
            "p50_bucket_us": 1_000,
            "p50_over_1s": 0,
            "p95_bucket_us": 1_000_000,
            "p95_over_1s": 1,
        })

    def test_empty_or_legacy_histogram_is_explicitly_unavailable(self) -> None:
        result = aggregate_perf_histogram([{"frames": "5"}], "fi")

        self.assertEqual(result, {
            "samples": 0,
            "p50_bucket_us": 0,
            "p50_over_1s": 0,
            "p95_bucket_us": 0,
            "p95_over_1s": 0,
        })

    def test_missing_counters_default_to_zero_and_legacy_fallback_is_preserved(self) -> None:
        samples = [{"frames": "2"}, {"frames": "3", "render_ms": "4"}]

        self.assertEqual(sum_perf_counter(samples, "windows_examined"), 0)
        self.assertEqual(sum_perf_counter(samples, "render_us", "render_ms", 1000), 4000)


if __name__ == "__main__":
    unittest.main()
