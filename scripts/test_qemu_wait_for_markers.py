from __future__ import annotations

import io
import sys
import tempfile
import time
import unittest
from pathlib import Path

from qemu_wait_for_markers import run_until_markers
from qemu_userland_test import (
    normalize_qmp_key,
    read_qmp_greeting,
    wait_for_any_log,
    wait_for_new_occurrence,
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

    def test_wait_for_new_occurrence_requires_a_marker_after_the_baseline(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "serial.log"
            path.write_text("TTY_READER_READY\\n")
            with self.assertRaisesRegex(TimeoutError, "expected 2"):
                wait_for_new_occurrence(path, "TTY_READER_READY", 1, 0.01)

            path.write_text("TTY_READER_READY\\nTTY_READER_READY\\n")
            result = wait_for_new_occurrence(path, "TTY_READER_READY", 1, 0.1)
            self.assertEqual(result.count("TTY_READER_READY"), 2)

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
