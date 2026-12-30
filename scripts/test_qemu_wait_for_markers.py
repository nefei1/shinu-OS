from __future__ import annotations

import io
import json
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from qemu_wait_for_markers import run_until_markers
from qemu_userland_test import (
    normalize_qmp_key,
    normalize_serial_diagnostics,
    read_qmp_greeting,
    wait_for_any_log,
    wait_for_new_occurrence,
    wait_for_serial_occurrences,
    wake_event_loop,
    wait_for_perf_interval,
    wait_for_perf_report,
)


class QemuLogWaitTests(unittest.TestCase):
    def test_wait_for_any_log_accepts_each_alternative(self) -> None:
        markers = (
            "SHINU_DESK03_CLIPBOARD_TEXT_POSITION=",
            "SHINU_DESK03_CLIPBOARD_TEXT_POSITION_NOT_FOUND",
        )
        for marker in markers:
            with self.subTest(marker=marker):
                with tempfile.TemporaryDirectory() as directory:
                    path = Path(directory) / "serial.log"
                    path.write_text(f"serial output {marker}\\n")
                    result = wait_for_any_log(path, markers, 0.1)
                    self.assertIn(marker, result)

    def test_wait_for_any_log_times_out_without_an_alternative(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "serial.log"
            path.write_text("serial output without either marker")
            with self.assertRaisesRegex(TimeoutError, "did not contain any"):
                wait_for_any_log(path, ("POSITION=", "POSITION_NOT_FOUND"), 0.01)

    def test_wait_for_new_occurrence_waits_beyond_the_baseline_count(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "serial.log"
            path.write_text("TTY_READER_READY\\n")
            with self.assertRaisesRegex(TimeoutError, "expected 2"):
                wait_for_new_occurrence(path, "TTY_READER_READY", 1, 0.01)

            path.write_text("TTY_READER_READY\\nTTY_READER_READY\\n")
            result = wait_for_new_occurrence(path, "TTY_READER_READY", 1, 0.1)
            self.assertEqual(result.count("TTY_READER_READY"), 2)

    def test_normalizes_tty_readiness_marker_interleaved_into_shell_error(self) -> None:
        output = (
            "sh: pipeline spawn failed (errno -2)\n"
            "sh: pipeline spawn failed (errno SHINU_TTY_READER_READY "
            "pid=127 focus=127\n-2)\n"
        )
        normalized = normalize_serial_diagnostics(output)
        self.assertEqual(normalized.count("sh: pipeline spawn failed (errno -2)"), 2)

    def test_waits_for_interleaved_shell_error_after_normalization(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "serial.log"
            path.write_text(
                "sh: pipeline spawn failed (errno SHINU_TTY_READER_READY "
                "pid=127 focus=127\n-2)\n"
            )
            result = wait_for_serial_occurrences(
                path, "sh: pipeline spawn failed (errno -2)", 1, 0.1
            )
            self.assertIn("sh: pipeline spawn failed (errno -2)", result)


class QemuWaitForMarkersTests(unittest.TestCase):
    def test_stops_a_live_process_after_all_markers_appear(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "serial.log"
            command = [
                sys.executable,
                "-c",
                "from pathlib import Path; import os, sys, time; "
                "Path(sys.argv[1]).write_text('BOOT_READY\\nSHELL_READY\\n'); "
                "os.close(1); os.close(2); time.sleep(30)",
                str(log),
            ]
            started = time.monotonic()
            self.assertEqual(
                run_until_markers(command, log, ("BOOT_READY", "SHELL_READY"), 3), 0
            )
            self.assertLess(time.monotonic() - started, 5)

    def test_fails_if_process_exits_before_markers(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "serial.log"
            self.assertEqual(
                run_until_markers([sys.executable, "-c", "pass"], log, ("READY",), 3),
                1,
            )

    def test_fails_and_stops_process_when_deadline_expires(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "serial.log"
            command = [
                sys.executable,
                "-c",
                "import os, time; os.close(1); os.close(2); time.sleep(30)",
            ]
            started = time.monotonic()
            self.assertEqual(run_until_markers(command, log, ("NEVER",), 0.2), 1)
            self.assertLess(time.monotonic() - started, 5)




class QemuQmpWakeTests(unittest.TestCase):
    class FakeQmpStream:
        def __init__(self) -> None:
            self.responses = iter((b'{"return":{}}\n', b'{"return":{}}\n'))
            self.writes: list[bytes] = []

        def write(self, payload: bytes) -> int:
            self.writes.append(payload)
            return len(payload)

        def readline(self) -> bytes:
            return next(self.responses)

    def test_wakes_event_loop_with_no_render_insert_transition(self) -> None:
        stream = self.FakeQmpStream()
        wake_event_loop(stream)
        self.assertEqual(len(stream.writes), 2)
        events = [
            json.loads(payload)["arguments"]["events"][0]
            for payload in stream.writes
        ]
        self.assertEqual(
            [event["data"]["key"]["data"] for event in events],
            ["insert", "insert"],
        )
        self.assertEqual(
            [event["data"]["down"] for event in events],
            [True, False],
        )

    def test_retries_no_render_wake_until_perf_report_arrives(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "serial.log"
            log.write_text("")
            wake_calls = []

            def wake(_stream) -> None:
                wake_calls.append(None)
                if len(wake_calls) == 2:
                    log.write_text(
                        "SHINU_DESK03_PERF_WAKE\\nSHINU_PERF interval_ms=1000\\n"
                    )

            with patch("qemu_userland_test.wake_event_loop", side_effect=wake), patch(
                "qemu_userland_test.wait_for_perf_interval"
            ) as wait_interval:
                report_time = wait_for_perf_report(
                    log,
                    1,
                    "test workload",
                    time.monotonic() - 2.0,
                    object(),
                    2.0,
                )

            wait_interval.assert_called_once()
            self.assertEqual(len(wake_calls), 2)
            self.assertGreater(report_time, 0)

    def test_waits_until_perf_report_deadline_before_waking_guest(self) -> None:
        with patch("qemu_userland_test.time.monotonic", return_value=10.0), patch(
            "qemu_userland_test.time.sleep"
        ) as sleep:
            wait_for_perf_interval(9.0)

        sleep.assert_called_once()
        self.assertAlmostEqual(sleep.call_args.args[0], 0.25)

    def test_does_not_sleep_when_perf_report_deadline_has_passed(self) -> None:
        with patch("qemu_userland_test.time.monotonic", return_value=10.0), patch(
            "qemu_userland_test.time.sleep"
        ) as sleep:
            wait_for_perf_interval(8.0)

        sleep.assert_not_called()


class QemuQmpGreetingTests(unittest.TestCase):
    def test_skips_startup_events_before_greeting(self) -> None:
        stream = io.BytesIO(
            b'{"timestamp":{"seconds":1},"event":"RESUME"}'
            + bytes([10])
            + b'{"QMP":{"version":{},"capabilities":[]}}'
            + bytes([10])
        )
        self.assertIn("QMP", read_qmp_greeting(stream))

    def test_rejects_non_event_message_before_greeting(self) -> None:
        stream = io.BytesIO(b'{"return":{}}' + bytes([10]))
        with self.assertRaisesRegex(RuntimeError, "unexpected QMP greeting"):
            read_qmp_greeting(stream)

    def test_reports_closed_connection_before_greeting(self) -> None:
        with self.assertRaisesRegex(RuntimeError, "closed before greeting"):
            read_qmp_greeting(io.BytesIO())

    def test_normalizes_qmp_space_key_name(self) -> None:
        self.assertEqual(normalize_qmp_key("space"), "spc")
        self.assertEqual(normalize_qmp_key("spc"), "spc")
        self.assertEqual(normalize_qmp_key("ret"), "ret")

if __name__ == "__main__":
    unittest.main()
