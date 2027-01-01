#!/usr/bin/env python3
"""Exercise the ring-3 shell through QEMU's QMP keyboard interface."""

from __future__ import annotations

import argparse
import json
import re
import socket
import subprocess
import sys
import time
import tomllib
from pathlib import Path



def wait_for_log(path: Path, markers: tuple[str, ...], timeout: float) -> str:
    deadline = time.monotonic() + timeout
    last = ""
    initial_shell_prompt_count = 0
    try:
        initial_shell_prompt_count = path.read_text(errors="replace").count("shinu$ ")
    except FileNotFoundError:
        pass
    while time.monotonic() < deadline:
        try:
            last = path.read_text(errors="replace")
        except FileNotFoundError:
            pass
        if all(marker in last for marker in markers):
            # A foreground command can print its exit status just before the
            # shell has emitted the next prompt and resumed its input loop.
            # Do not inject the next command during that transition.
            if any("exit status" in marker for marker in markers):
                status_markers = [marker for marker in markers if "exit status" in marker]
                status_position = max(last.rfind(marker) for marker in status_markers)
                # The shell appends SHINU_TTY_READER_READY to the prompt line,
                # so the log does not end with the bare "shinu$ " token.
                # Require a prompt after this command's exit status.
                prompt_position = last.find("shinu$ ", status_position + 1)
                if prompt_position < 0:
                    last = wait_for_occurrences(
                        path, "shinu$ ", initial_shell_prompt_count + 1, timeout
                    )
                time.sleep(0.1)
            return last
        time.sleep(0.1)
    raise TimeoutError(f"serial log did not contain {markers!r}; last output:\\n{last}")



def wait_for_any_log(path: Path, markers: tuple[str, ...], timeout: float) -> str:
    if not markers:
        raise ValueError("at least one marker is required")
    deadline = time.monotonic() + timeout
    last = ""
    while time.monotonic() < deadline:
        try:
            last = path.read_text(errors="replace")
        except FileNotFoundError:
            pass
        if any(marker in last for marker in markers):
            return last
        time.sleep(0.1)
    raise TimeoutError(f"serial log did not contain any of {markers!r}; last output:\n{last}")


def wait_for_new_occurrence(
    path: Path, marker: str, previous_count: int, timeout: float
) -> str:
    """Wait until marker appears at least once after the supplied baseline."""
    return wait_for_occurrences(path, marker, previous_count + 1, timeout)


def wait_for_occurrences(path: Path, marker: str, count: int, timeout: float) -> str:
    # Serial markers can arrive just after the guest-side deadline under a
    # contended QEMU runner; allow a small host scheduling/flush grace period.
    deadline = time.monotonic() + timeout + 5.0
    last = ""
    while time.monotonic() < deadline:
        try:
            last = path.read_text(errors="replace")
        except FileNotFoundError:
            pass
        if last.count(marker) >= count:
            return last
        time.sleep(0.1)
    raise TimeoutError(
        f"serial log contained {last.count(marker)} occurrences of {marker!r}, expected {count}; "
        f"last output:\n{last}"
    )

XRGB8888_BYTES_PER_PIXEL = 4
PERF_FIELD_PATTERN = re.compile(r"([A-Za-z0-9_]+)=([^\s]+)")


def parse_perf_report_chunk(chunk: str) -> dict[str, str]:
    """Parse all key/value fields in one SHINU_PERF multi-line report."""
    return {key: value for key, value in PERF_FIELD_PATTERN.findall(chunk)}


def parse_terminal_perf_reports(log: str) -> list[dict[str, str]]:
    """Parse terminal-client intervals independently from desktop compositor reports."""
    prefix = "SHINU_PERF_TERMINAL "
    return [
        parse_perf_report_chunk(line[len(prefix):])
        for line in log.splitlines()
        if line.startswith(prefix)
    ]


def sum_perf_counter(
    samples: list[dict[str, str]],
    key: str,
    legacy_key: str | None = None,
    multiplier: int = 1,
) -> int:
    """Sum a report counter, falling back to its legacy name when absent/zero."""
    value = sum(int(item.get(key, "0")) for item in samples)
    if value == 0 and legacy_key is not None:
        value = sum(int(item.get(legacy_key, "0")) for item in samples) * multiplier
    return value


def has_compositor_work_counters(samples: list[dict[str, str]]) -> bool:
    """Distinguish a measured zero from a report predating compositor counters."""
    return any("windows_examined" in sample for sample in samples)


def xrgb8888_copy_bytes(pixel_count: int) -> int:
    """Return the client-buffer byte volume represented by XRGB8888 pixels."""
    return pixel_count * XRGB8888_BYTES_PER_PIXEL

PERF_HISTOGRAM_BUCKET_LIMITS_US = (
    50, 100, 250, 500, 1_000, 2_000, 4_000, 8_000,
    16_000, 33_000, 66_000, 100_000, 250_000, 500_000,
    1_000_000, 1_000_000,
)


def aggregate_perf_histogram(
    samples: list[dict[str, str]], prefix: str
) -> dict[str, int]:
    """Merge guest histogram buckets before calculating workload percentiles."""
    counts = [
        sum(int(sample.get(f"{prefix}{index}", "0")) for sample in samples)
        for index in range(len(PERF_HISTOGRAM_BUCKET_LIMITS_US))
    ]
    total = sum(counts)

    def percentile(percent: int) -> tuple[int, int]:
        if total == 0:
            return 0, 0
        rank = (total * percent + 99) // 100
        cumulative = 0
        for index, count in enumerate(counts):
            cumulative += count
            if cumulative >= max(rank, 1):
                return (
                    PERF_HISTOGRAM_BUCKET_LIMITS_US[index],
                    int(index == len(counts) - 1),
                )
        return 1_000_000, 1

    p50, p50_over_1s = percentile(50)
    p95, p95_over_1s = percentile(95)
    return {
        "samples": total,
        "p50_bucket_us": p50,
        "p50_over_1s": p50_over_1s,
        "p95_bucket_us": p95,
        "p95_over_1s": p95_over_1s,
    }


def normalize_serial_diagnostics(output: str) -> str:
    """Remove asynchronous TTY readiness diagnostics interleaved into shell output."""
    return re.sub(r"SHINU_TTY_READER_READY pid=\d+ focus=\d+\r?\n?", "", output)


def wait_for_serial_occurrences(
    path: Path, marker: str, count: int, timeout: float
) -> str:
    """Wait for shell output while ignoring known interleaved TTY diagnostics."""
    deadline = time.monotonic() + timeout + 5.0
    last = ""
    while time.monotonic() < deadline:
        try:
            raw = path.read_text(errors="replace")
            last = normalize_serial_diagnostics(raw)
        except FileNotFoundError:
            pass
        if last.count(marker) >= count:
            return last
        time.sleep(0.1)
    raise TimeoutError(
        f"normalized serial log contained {last.count(marker)} occurrences of {marker!r}, "
        f"expected {count}; last output:\\n{last}"
    )

def qmp_command(stream, command: str, arguments: dict | None = None) -> dict:
    payload = {"execute": command}
    if arguments is not None:
        payload["arguments"] = arguments
    stream.write((json.dumps(payload) + "\r\n").encode())
    while True:
        response = json.loads(stream.readline())
        if "return" in response:
            return response
        if "error" in response:
            raise RuntimeError(f"QMP {command} failed: {response['error']}")


def qmp_send_command_async(
    stream, command: str, arguments: dict, command_id: int
) -> None:
    payload = {"execute": command, "arguments": arguments, "id": command_id}
    stream.write((json.dumps(payload) + "\r\n").encode())


def qmp_wait_for_responses(stream, command_ids: list[int]) -> None:
    pending = set(command_ids)
    while pending:
        line = stream.readline()
        if not line:
            raise RuntimeError("QMP connection closed while waiting for input events")
        response = json.loads(line)
        if "event" in response:
            continue
        command_id = response.get("id")
        if command_id not in pending:
            raise RuntimeError(f"unexpected QMP response while draining input events: {response}")
        if "error" in response:
            raise RuntimeError(f"QMP input-send-event failed: {response['error']}")
        if "return" not in response:
            raise RuntimeError(f"unexpected QMP input-send-event response: {response}")
        pending.remove(command_id)


def read_qmp_greeting(stream):
    while True:
        line = stream.readline()
        if not line:
            raise RuntimeError("QMP connection closed before greeting")
        message = json.loads(line)
        if not isinstance(message, dict):
            raise RuntimeError(f"unexpected QMP greeting: {message}")
        if "QMP" in message:
            return message
        # QEMU can publish an asynchronous startup event (for example RESUME)
        # immediately after accepting the socket, before the greeting arrives.
        if "event" in message:
            continue
        raise RuntimeError(f"unexpected QMP greeting: {message}")


def select_ps2_mouse(stream) -> None:
    mice = qmp_command(stream, "query-mice").get("return", [])
    ps2_mice = [mouse for mouse in mice if "PS/2" in mouse.get("name", "")]
    if not ps2_mice:
        raise RuntimeError(f"QEMU did not expose a PS/2 mouse: {mice!r}")
    selected = next((mouse for mouse in ps2_mice if mouse.get("current")), ps2_mice[0])
    qmp_command(
        stream,
        "human-monitor-command",
        {"command-line": f"mouse_set {selected['index']}"},
    )


def ppm_image(path: Path) -> tuple[int, int, bytes]:
    data = path.read_bytes()
    cursor = 0

    def token() -> bytes:
        nonlocal cursor
        while cursor < len(data):
            if data[cursor] in b" \t\r\n":
                cursor += 1
            elif data[cursor] == ord("#"):
                while cursor < len(data) and data[cursor] not in b"\r\n":
                    cursor += 1
            else:
                break
        start = cursor
        while cursor < len(data) and data[cursor] not in b" \t\r\n#":
            cursor += 1
        if start == cursor:
            raise RuntimeError(f"invalid PPM header: {path}")
        return data[start:cursor]

    if token() != b"P6":
        raise RuntimeError(f"unsupported QEMU screenshot format: {path}")
    width, height, maximum = int(token()), int(token()), int(token())
    if maximum != 255:
        raise RuntimeError(f"unexpected PPM component range {maximum}")
    if cursor >= len(data) or data[cursor] not in b" \t\r\n":
        raise RuntimeError("missing PPM header separator")
    if data[cursor:cursor + 2] == b"\r\n":
        cursor += 2
    else:
        cursor += 1
    pixels = data[cursor:]
    if len(pixels) != width * height * 3:
        raise RuntimeError(f"truncated PPM screenshot: {path}")
    return width, height, pixels


def assert_screen_pixel(path: Path, x: int, y: int, expected: tuple[int, int, int]) -> None:
    width, height, pixels = ppm_image(path)
    if not (0 <= x < width and 0 <= y < height):
        raise RuntimeError(f"screen sample ({x}, {y}) is outside {width}x{height}")
    offset = (y * width + x) * 3
    actual = tuple(pixels[offset:offset + 3])
    if actual != expected:
        left, top = max(0, x - 2), max(0, y - 2)
        right, bottom = min(width, x + 3), min(height, y + 3)
        counts: dict[tuple[int, int, int], int] = {}
        for sample_y in range(top, bottom):
            for sample_x in range(left, right):
                sample_offset = (sample_y * width + sample_x) * 3
                color = tuple(pixels[sample_offset:sample_offset + 3])
                counts[color] = counts.get(color, 0) + 1
        region = ", ".join(
            f"{color}:{count}" for color, count in sorted(
                counts.items(), key=lambda item: (-item[1], item[0])
            )
        )
        raise RuntimeError(
            f"framebuffer pixel ({x}, {y}) was {actual}, expected {expected}; "
            f"5x5 neighborhood colors: {region}"
        )


def screen_pixel(path: Path, x: int, y: int) -> tuple[int, int, int]:
    width, height, pixels = ppm_image(path)
    if not (0 <= x < width and 0 <= y < height):
        raise RuntimeError(f"screen sample ({x}, {y}) is outside {width}x{height}")
    offset = (y * width + x) * 3
    return tuple(pixels[offset:offset + 3])


def capture_screen(stream, path: Path) -> tuple[int, int]:
    path.parent.mkdir(parents=True, exist_ok=True)
    qmp_command(stream, "screendump", {"filename": str(path.resolve())})
    width, height, _ = ppm_image(path)
    return width, height


def wait_for_screen_pixel(
    stream,
    path: Path,
    x: int,
    y: int,
    expected: tuple[int, int, int],
    timeout: float,
) -> None:
    """Wait for an asynchronously composed framebuffer update to reach scanout."""
    deadline = time.monotonic() + timeout
    last_error: str | None = None
    while True:
        capture_screen(stream, path)
        try:
            assert_screen_pixel(path, x, y, expected)
            return
        except RuntimeError as error:
            last_error = str(error)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(
                f"framebuffer pixel ({x}, {y}) did not reach {expected} "
                f"within {timeout:.1f}s; last sample: {last_error}"
            )
        time.sleep(min(0.1, remaining))


def screen_region_pixels(
    path: Path, x: int, y: int, width: int, height: int
) -> bytes:
    screen_width, screen_height, pixels = ppm_image(path)
    if (
        x < 0 or y < 0 or width <= 0 or height <= 0
        or x + width > screen_width or y + height > screen_height
    ):
        raise RuntimeError(
            f"screen region ({x}, {y}, {width}, {height}) is outside "
            f"{screen_width}x{screen_height}"
        )
    stride = screen_width * 3
    return b"".join(
        pixels[(y + row) * stride + x * 3:(y + row) * stride + (x + width) * 3]
        for row in range(height)
    )


def wait_for_screen_region_change(
    stream,
    path: Path,
    baseline_path: Path,
    x: int,
    y: int,
    width: int,
    height: int,
    timeout: float,
) -> None:
    baseline = screen_region_pixels(baseline_path, x, y, width, height)
    deadline = time.monotonic() + timeout
    while True:
        capture_screen(stream, path)
        current = screen_region_pixels(path, x, y, width, height)
        if current != baseline:
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(
                f"framebuffer region ({x}, {y}, {width}, {height}) "
                f"did not change within {timeout:.1f}s"
            )
        time.sleep(min(0.05, remaining))


def normalize_qmp_key(key: str) -> str:
    # QEMU's QKeyCode enum calls the space bar "spc", not "space".
    return {"space": "spc"}.get(key, key)


def send_key_event(stream, key: str, down: bool) -> None:
    key = normalize_qmp_key(key)
    qmp_command(
        stream,
        "input-send-event",
        {
            "events": [
                {
                    "type": "key",
                    "data": {
                        "down": down,
                        "key": {"type": "qcode", "data": key},
                    },
                }
            ]
        },
    )


def wait_for_perf_interval(last_report_host_time: float) -> None:
    # The desktop checks its one-second report deadline only after wait_any
    # returns. wait_any has no timer deadline, so an early input event can be
    # consumed before the report is due and leave the guest asleep indefinitely.
    remaining = 1.25 - (time.monotonic() - last_report_host_time)
    if remaining > 0:
        time.sleep(remaining)


def wake_event_loop(stream) -> None:
    # Insert is intercepted by the QEMU self-test desktop before it is counted
    # or forwarded to clients. It wakes wait_any without rendering or changing
    # the measured workload.
    send_key_event(stream, "insert", True)
    send_key_event(stream, "insert", False)


def wait_for_perf_report(
    log_path: Path,
    expected_count: int,
    context: str,
    last_report_host_time: float,
    stream,
    timeout: float,
    allow_missing_wake_ack: bool = False,
    legacy_wake_key: str | None = None,
) -> float:
    def perf_count() -> int:
        try:
            return log_path.read_text(errors="replace").count("SHINU_PERF ")
        except FileNotFoundError:
            return 0

    if perf_count() >= expected_count:
        if legacy_wake_key is not None:
            send_key_event(stream, legacy_wake_key, False)
        return time.monotonic()

    wait_for_perf_interval(last_report_host_time)
    if perf_count() >= expected_count:
        if legacy_wake_key is not None:
            send_key_event(stream, legacy_wake_key, False)
        return time.monotonic()

    if legacy_wake_key is not None:
        # The pinned guest does not expose the newer Insert wake hook. Repeat
        # the armed key-down to notify wait_any, then release it after the
        # report arrives so the next workload starts with a clean key state.
        send_key_event(stream, legacy_wake_key, True)
        deadline = time.monotonic() + min(timeout, 30.0)
        while perf_count() < expected_count:
            if time.monotonic() >= deadline:
                last = log_path.read_text(errors="replace") if log_path.exists() else ""
                raise RuntimeError(
                    f"{context}: legacy key-down wake did not produce the expected "
                    f"SHINU_PERF report; last output:\n{last[-1000:]}"
                )
            time.sleep(0.02)
        send_key_event(stream, legacy_wake_key, False)
        return time.monotonic()

    deadline = time.monotonic() + min(timeout, 30.0)
    wake_marker = "SHINU_DESK03_PERF_WAKE"
    while perf_count() < expected_count:
        try:
            wake_count = log_path.read_text(errors="replace").count(wake_marker)
        except FileNotFoundError:
            wake_count = 0
        wake_event_loop(stream)
        poll_deadline = min(deadline, time.monotonic() + 0.25)
        while time.monotonic() < poll_deadline:
            try:
                current_log = log_path.read_text(errors="replace")
            except FileNotFoundError:
                current_log = ""
            if current_log.count("SHINU_PERF ") >= expected_count:
                return time.monotonic()
            if (
                not allow_missing_wake_ack
                and current_log.count(wake_marker) > wake_count
            ):
                # The guest consumed this no-render wake. Give the same event
                # loop turn time to emit its due report before retrying.
                while perf_count() < expected_count and time.monotonic() < poll_deadline:
                    time.sleep(0.02)
                break
            time.sleep(0.02)
        if perf_count() >= expected_count:
            return time.monotonic()
        if time.monotonic() >= deadline:
            last = log_path.read_text(errors="replace") if log_path.exists() else ""
            raise RuntimeError(
                f"{context}: serial log contained {perf_count()} occurrences "
                f"of 'SHINU_PERF ', expected {expected_count}; "
                f"last output:\n{last[-1000:]}"
            )
    return time.monotonic()


def press_keys(stream, keys: list[str], hold_seconds: float | None = None) -> None:
    # QMP acknowledging input-send-event only confirms that QEMU accepted the
    # event; it does not mean the guest has serviced the PS/2 IRQ. Keep the key
    # down long enough for a contended one-vCPU guest to observe it before the
    # release. Modifier transitions remain separated so chords are unambiguous.
    for index, key in enumerate(keys):
        send_key_event(stream, key, True)
        if len(keys) > 1 and index + 1 < len(keys):
            time.sleep(0.25)
    if hold_seconds is None:
        hold_seconds = 0.2 if len(keys) > 1 else 0.1
    time.sleep(hold_seconds)
    for index, key in enumerate(reversed(keys)):
        send_key_event(stream, key, False)
        if len(keys) > 1 and index + 1 < len(keys):
            time.sleep(0.25)
    time.sleep(0.05)


def press_key(stream, key: str, hold_seconds: float = 0.1) -> None:
    press_keys(stream, [key], hold_seconds=hold_seconds)
    if key == "ret":
        # Let the shell consume the completed line and restore its input wait
        # before the next command begins arriving.
        time.sleep(0.1)


def press_enter_until_tty_receives(
    stream, log_path: Path, expected_count: int, timeout: float
) -> None:
    marker = "SHINU_TTY_ENTER_EVENT_RECEIVED"
    deadline = time.monotonic() + timeout
    attempts = 0
    while time.monotonic() < deadline:
        current = log_path.read_text(errors="replace").count(marker)
        if current >= expected_count:
            return
        if attempts % 3 == 2:
            # QMP input-send-event can be acknowledged before a contended
            # headless guest services the PS/2 IRQ. Use the monitor's sendkey
            # path periodically as an independent injection route; it still
            # exercises the guest keyboard controller and IRQ handler.
            qmp_command(
                stream,
                "human-monitor-command",
                {"command-line": "sendkey ret 500"},
            )
        else:
            press_key(stream, "ret", hold_seconds=0.3)
        attempts += 1
        retry_deadline = min(deadline, time.monotonic() + 1.0)
        while time.monotonic() < retry_deadline:
            current = log_path.read_text(errors="replace").count(marker)
            if current >= expected_count:
                return
            time.sleep(0.05)
    raise TimeoutError(
        f"TTY did not receive Enter; expected {expected_count} occurrences of {marker}"
    )

def press_enter_until_marker(
    stream, log_path: Path, expected_marker: str, timeout: float
) -> None:
    # A previous foreground reader can still own the canonical TTY gate while
    # the next display-test process is starting. Release whichever reader is
    # active, retrying until the target process acknowledges the Enter.
    deadline = time.monotonic() + timeout + 5.0
    enter_marker = "SHINU_TTY_ENTER_EVENT_RECEIVED"
    while time.monotonic() < deadline:
        log = log_path.read_text(errors="replace")
        if expected_marker in log:
            return
        enter_count = log.count(enter_marker)
        remaining = deadline - time.monotonic()
        try:
            press_enter_until_tty_receives(
                stream, log_path, enter_count + 1, min(2.0, remaining)
            )
        except TimeoutError:
            continue
        # Give the target process time to acknowledge this byte before sending
        # another Enter to a reader that may have just changed ownership.
        acknowledgement_deadline = min(deadline, time.monotonic() + 1.0)
        while time.monotonic() < acknowledgement_deadline:
            if expected_marker in log_path.read_text(errors="replace"):
                return
            time.sleep(0.05)
    raise TimeoutError(
        f"TTY did not advance display test; expected marker {expected_marker}"
    )


def type_text(stream, text: str) -> None:
    # Completion markers can be emitted just before the shell/editor returns
    # to its blocking input loop. Let the guest finish that transition before
    # the first QMP key event so it cannot be dropped during the hand-off.
    time.sleep(0.2)
    mapping = {" ": "spc", "/": "slash", ".": "dot", "-": "minus", "'": "apostrophe"}
    shifted_keys = {"|": "backslash", "&": "7", "!": "1", "_": "minus"}
    for index, character in enumerate(text):
        # The first character follows a prompt/command transition most often;
        # give that key a wider service window on contended QEMU runners.
        hold_seconds = 0.2 if index == 0 else 0.1
        shifted_key = shifted_keys.get(character)
        if shifted_key is not None:
            press_keys(stream, ["shift", shifted_key], hold_seconds=0.2)
            continue
        if character.isalpha() and character.isupper():
            press_keys(stream, ["shift", character.lower()], hold_seconds=hold_seconds)
            continue
        key = mapping.get(character, character)
        press_key(stream, key, hold_seconds=hold_seconds)


def latest_task_table(path: Path) -> str:
    output = path.read_text(errors="replace")
    start = output.rfind("SHINU_SHELL_TASKS_BEGIN")
    end = output.find("SHINU_SHELL_TASKS_END", start)
    if start < 0 or end < 0:
        raise RuntimeError("recovery shell did not print a complete task table")
    return output[start:end]


def last_background_pid(path: Path, timeout: float = 60.0) -> int:
    deadline = time.monotonic() + timeout
    last = ""
    while time.monotonic() < deadline:
        try:
            last = path.read_text(errors="replace")
        except FileNotFoundError:
            time.sleep(0.05)
            continue
        expected = last.count("background PID:")
        # A newly scheduled child may write to the shared serial stream between
        # the parent's "background PID: " prefix and its numeric PID. Accept
        # either a same-line PID or a standalone numeric continuation line, and
        # do not return an older PID while the newest launch is still printing.
        matches = re.findall(
            r"background PID:\s*([0-9]+)(?=\s|$)|"
            r"background PID:[^\r\n]*\r?\n\s*([0-9]+)\s*(?:\r?\n|$)",
            last,
        )
        pids = [int(first or second) for first, second in matches]
        if expected and len(pids) >= expected:
            return pids[-1]
        time.sleep(0.05)
    raise TimeoutError(
        f"background launch did not finish printing its PID; "
        f"found {len(re.findall(r'background PID:', last))} launch prefixes; "
        f"last output:\\n{last}"
    )


def kernel_package_version() -> str:
    manifest = Path(__file__).resolve().parents[1] / "Cargo.toml"
    with manifest.open("rb") as source:
        return tomllib.load(source)["package"]["version"]


def run_desktop_perf_suite(
    stream,
    log_path: Path,
    timeout: float,
    guest_commit: str | None = None,
    harness_commit: str | None = None,
    cpu_model: str = "qemu64",
    baseline_compat: bool = False,
) -> None:
    """Run the bounded nine-workload compositor sample on the 4-vCPU guest."""
    log_text = log_path.read_text(errors="replace")
    pointer_x_match = re.search(r"SHINU_DESK03_POINTER_BASELINE_X=(-?\d+)", log_text)
    pointer_y_match = re.search(r"SHINU_DESK03_POINTER_BASELINE_Y=(-?\d+)", log_text)
    if pointer_x_match is None or pointer_y_match is None:
        raise RuntimeError("desktop did not report its initial pointer snapshot")
    pointer_x = int(pointer_x_match.group(1))
    pointer_y = int(pointer_y_match.group(1))

    # The performance path returns before the general desktop interaction
    # tests, so it must select the relative PS/2 mouse explicitly here.
    # Otherwise QMP relative events may be sent to an absolute tablet and
    # never reach the guest's PS/2 IRQ/input path.
    select_ps2_mouse(stream)

    artifact_prefix = f"{log_path.stem}-desk03-perf"
    initial_screen = log_path.with_name(f"{artifact_prefix}-initial.ppm")
    screen_width, screen_height = capture_screen(stream, initial_screen)
    demo_width, demo_height = 360, 200
    title_height = 22
    demo_left = 440
    demo_top = min(560, screen_height - demo_height - title_height)
    samples: list[dict] = []
    visual_checks: list[dict] = []
    last_report_host_time = time.monotonic()
    try:
        last_terminal_report_count = len(
            parse_terminal_perf_reports(log_path.read_text(errors="replace"))
        )
    except FileNotFoundError:
        last_terminal_report_count = 0

    def perf_count() -> int:
        return log_path.read_text(errors="replace").count("SHINU_PERF ")

    def wait_for_next_perf_report(
        expected_count: int, context: str, release_legacy_wake: bool = False
    ) -> None:
        nonlocal last_report_host_time
        last_report_host_time = wait_for_perf_report(
            log_path, expected_count, context, last_report_host_time, stream, timeout,
            allow_missing_wake_ack=baseline_compat,
            legacy_wake_key="scroll_lock" if release_legacy_wake else None,
        )

    legacy_wake_armed = False

    def begin_workload() -> int:
        nonlocal legacy_wake_armed
        if baseline_compat:
            if legacy_wake_armed:
                raise RuntimeError("legacy performance wake key was not released")
            send_key_event(stream, "scroll_lock", True)
            # Flush any client-side key-down redraw outside the measured
            # interval, then hold ScrollLock until the post-interval key-up.
            wait_for_next_perf_report(
                perf_count() + 1, "legacy performance wake arming"
            )
            legacy_wake_armed = True
        else:
            # Start every current-guest workload on a clean report boundary.
            wait_for_next_perf_report(
                perf_count() + 1, "performance workload boundary"
            )
        return perf_count()

    def move_pointer_to(
        target_x: int, target_y: int, step_delay_s: float = 0.02
    ) -> bool:
        nonlocal pointer_x, pointer_y
        target_x = max(0, min(screen_width - 1, target_x))
        target_y = max(0, min(screen_height - 1, target_y))
        delta_x = target_x - pointer_x
        delta_y = target_y - pointer_y
        moved = delta_x != 0 or delta_y != 0
        while delta_x != 0 or delta_y != 0:
            step_x = max(-127, min(127, delta_x))
            step_y = max(-127, min(127, delta_y))
            qmp_command(
                stream,
                "input-send-event",
                {"events": [
                    {"type": "rel", "data": {"axis": "x", "value": step_x}},
                    {"type": "rel", "data": {"axis": "y", "value": step_y}},
                ]},
            )
            delta_x -= step_x
            delta_y -= step_y
            if step_delay_s > 0:
                time.sleep(step_delay_s)
        pointer_x, pointer_y = target_x, target_y
        return moved

    def switch_to_terminal() -> None:
        marker = "SHINU_DESK03_TERMINAL_FOCUS_OK"
        previous = log_path.read_text(errors="replace").count(marker)
        press_keys(stream, ["alt", "tab"])
        wait_for_occurrences(
            log_path, marker, previous + 1, timeout
        )

    next_qmp_command_id = 1

    def move_pointer_to_async(
        target_x: int, target_y: int, pending_ids: list[int]
    ) -> None:
        nonlocal pointer_x, pointer_y, next_qmp_command_id
        target_x = max(0, min(screen_width - 1, target_x))
        target_y = max(0, min(screen_height - 1, target_y))
        delta_x = target_x - pointer_x
        delta_y = target_y - pointer_y
        while delta_x != 0 or delta_y != 0:
            step_x = max(-127, min(127, delta_x))
            step_y = max(-127, min(127, delta_y))
            command_id = next_qmp_command_id
            next_qmp_command_id += 1
            qmp_send_command_async(
                stream,
                "input-send-event",
                {"events": [
                    {"type": "rel", "data": {"axis": "x", "value": step_x}},
                    {"type": "rel", "data": {"axis": "y", "value": step_y}},
                ]},
                command_id,
            )
            pending_ids.append(command_id)
            pointer_x += step_x
            pointer_y += step_y
            delta_x -= step_x
            delta_y -= step_y

    def button(name: str, down: bool) -> None:
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": down, "button": name}}]},
        )

    drag_start_index = 0

    def drag_path(
        start_x: int,
        start_y: int,
        waypoints: list[tuple[int, int]],
        expect_window_move: bool = True,
        begin_workload_at_start: bool = False,
    ) -> tuple[float, int | None]:
        nonlocal drag_start_index
        steps_sent = 0
        if not move_pointer_to(start_x, start_y, step_delay_s=0):
            # A no-op move sends no pointer-position event. Nudge one pixel and
            # return so the guest sees a fresh position before the button press.
            refresh_x = start_x + 1 if start_x + 1 < screen_width else start_x - 1
            move_pointer_to(refresh_x, start_y, step_delay_s=0)
            move_pointer_to(start_x, start_y, step_delay_s=0)
        # QMP acknowledging the relative-motion command does not prove that the
        # guest PS/2 path has delivered it. Confirm the software cursor is at the
        # requested grab point before pressing, otherwise a drag can silently
        # become a click and leave the next workload waiting for a frame.
        drag_start_index += 1
        drag_start_screen = log_path.with_name(
            f"{artifact_prefix}-drag-start-{drag_start_index}.ppm"
        )
        wait_for_screen_pixel(
            stream, drag_start_screen, start_x, start_y, (255, 255, 255),
            min(timeout, 5.0),
        )
        button("left", True)
        # Wait for pointer capture before synchronizing the measured workload.
        time.sleep(0.1)
        before_count = begin_workload() if begin_workload_at_start else None
        # Both the counter snapshot and timer start after pointer positioning,
        # screenshot verification, and the button-capture warmup.
        drag_started = time.monotonic()
        current_x, current_y = start_x, start_y
        pending_ids: list[int] = []
        drag_move_marker = "SHINU_DESK03_WINDOW_DRAG_MOVED "
        drag_move_count = log_path.read_text(errors="replace").count(drag_move_marker)
        first_motion_sent = False
        for end_x, end_y in waypoints:
            delta_x = end_x - current_x
            delta_y = end_y - current_y
            distance = max(abs(delta_x), abs(delta_y))
            if distance == 0:
                continue
            steps = max(6, min(24, (distance + 31) // 32))
            for step in range(1, steps + 1):
                target_x = current_x + delta_x * step // steps
                target_y = current_y + delta_y * step // steps
                move_pointer_to_async(target_x, target_y, pending_ids)
                steps_sent += 1
                if not first_motion_sent:
                    # QMP acceptance is not guest input acknowledgement. For
                    # window moves, wait until the compositor applies the first
                    # step before queueing the rest of the path. Resize gestures
                    # have their own post-release composed acknowledgement.
                    qmp_wait_for_responses(stream, pending_ids)
                    pending_ids.clear()
                    if expect_window_move:
                        if baseline_compat:
                            first_move_screen = log_path.with_name(
                                f"{artifact_prefix}-drag-first-{drag_start_index}.ppm"
                            )
                            wait_for_screen_pixel(
                                stream,
                                first_move_screen,
                                target_x + 240,
                                target_y + 4,
                                (230, 181, 102),
                                min(timeout, 5.0),
                            )
                        else:
                            wait_for_occurrences(
                                log_path,
                                drag_move_marker,
                                drag_move_count + 1,
                                min(timeout, 5.0),
                            )
                            drag_move_count += 1
                    first_motion_sent = True
                # Drive above the 60 FPS acceptance target so host-side QMP
                # scheduling does not cap the measured guest throughput.
                time.sleep(1 / 75)
            current_x, current_y = end_x, end_y
        qmp_wait_for_responses(stream, pending_ids)
        if first_motion_sent and expect_window_move:
            expected_left = demo_left + current_x - start_x
            expected_top = demo_top + current_y - start_y
            if baseline_compat:
                final_move_screen = log_path.with_name(
                    f"{artifact_prefix}-drag-final-{drag_start_index}.ppm"
                )
                wait_for_screen_pixel(
                    stream,
                    final_move_screen,
                    expected_left + 340,
                    expected_top + 10,
                    (230, 181, 102),
                    min(timeout, 5.0),
                )
            else:
                final_drag_marker = (
                    f"{drag_move_marker}X={expected_left} Y={expected_top}"
                )
                wait_for_occurrences(
                    log_path, final_drag_marker, 1, min(timeout, 5.0)
                )
        drag_elapsed_seconds = time.monotonic() - drag_started
        button("left", False)
        time.sleep(0.05)
        print(
            f"DESK03_HOST_DRAG waypoints={len(waypoints)} steps={steps_sent} "
            f"host_elapsed_ms={drag_elapsed_seconds * 1000:.1f}"
        )
        return drag_elapsed_seconds, before_count

    def drag(
        start_x: int,
        start_y: int,
        end_x: int,
        end_y: int,
        expect_window_move: bool = True,
    ) -> None:
        drag_path(
            start_x, start_y, [(end_x, end_y)],
            expect_window_move=expect_window_move,
        )

    def record_workload(
        label: str, before_count: int, active_duration_s: float | None = None
    ) -> None:
        nonlocal legacy_wake_armed, last_report_host_time, last_terminal_report_count
        # A report can arrive while a workload is still running. Re-anchor the
        # host-side interval deadline at workload completion so a legacy key-up
        # wake is never sent before the guest's next report interval is due.
        workload_end_count = perf_count()
        last_report_host_time = time.monotonic()
        if baseline_compat:
            if not legacy_wake_armed:
                raise RuntimeError(f"{label}: legacy performance wake key was not armed")
            wait_for_next_perf_report(
                workload_end_count + 1, label, release_legacy_wake=True
            )
            legacy_wake_armed = False
        else:
            wait_for_next_perf_report(workload_end_count + 1, label)
        current_log = log_path.read_text(errors="replace")
        report_chunks = current_log.split("SHINU_PERF ")[1:]
        new_report_chunks = report_chunks[before_count:]
        if not new_report_chunks:
            raise RuntimeError(f"no SHINU_PERF sample was captured for {label}")
        legacy_metrics = "render_ms=" in new_report_chunks[-1]
        if not legacy_metrics:
            complete_report_count = perf_count()
            wait_for_occurrences(
                log_path, "SHINU_PERF_LATENCY", complete_report_count,
                min(timeout, 5.0),
            )
            if not baseline_compat:
                wait_for_occurrences(
                    log_path, "SHINU_PERF_PRESENTATION", complete_report_count,
                    min(timeout, 5.0),
                )
                wait_for_occurrences(
                    log_path, "SHINU_PERF_KERNEL", complete_report_count,
                    min(timeout, 5.0),
                )
            current_log = log_path.read_text(errors="replace")
            report_chunks = current_log.split("SHINU_PERF ")[1:]
            new_report_chunks = report_chunks[before_count:]
        parsed = [parse_perf_report_chunk(chunk) for chunk in new_report_chunks]
        terminal_reports = parse_terminal_perf_reports(current_log)
        new_terminal_reports = terminal_reports[last_terminal_report_count:]
        last_terminal_report_count = len(terminal_reports)
        terminal_parsed = new_terminal_reports
        if label != "01-idle":
            # Ignore a trailing boundary interval with no rendered frames;
            # it may contain only the no-damage wake used to close the sample.
            while parsed and int(parsed[-1].get("frames", "0")) == 0:
                parsed.pop()
                new_report_chunks.pop()
        if not parsed:
            raise RuntimeError(f"{label}: no active SHINU_PERF sample was captured")
        new_lines = ["SHINU_PERF " + chunk for chunk in new_report_chunks]
        latest = parse_perf_report_chunk(new_report_chunks[-1])
        clock_resolution_us = int(latest.get(
            "clock_resolution_us", "1000" if legacy_metrics else "999999"
        ))
        if not legacy_metrics and "SHINU_PERF_CLOCK_READY" not in current_log:
            raise RuntimeError(f"kernel did not expose a high-resolution performance counter during {label}")
        if not legacy_metrics and clock_resolution_us > 1_000:
            raise RuntimeError(f"high-resolution clock unavailable during {label}: {latest}")
        kernel_perf_available = int(latest.get("available", "0"))
        if not baseline_compat and not legacy_metrics and kernel_perf_available != 1:
            raise RuntimeError(f"kernel display-path counters unavailable during {label}: {latest}")
        if any(int(item.get("present_errors", "0")) != 0 for item in parsed):
            raise RuntimeError(f"display presentation failed during {label}: {parsed}")

        def total(key: str, legacy_key: str | None = None, multiplier: int = 1) -> int:
            return sum_perf_counter(parsed, key, legacy_key, multiplier)

        aggregate = {
            "compositor_work_counters_available": int(
                has_compositor_work_counters(parsed)
            ),
            "frames": total("frames"),
            "render_calls": total("render_calls"),
            "no_damage": total("no_damage"),
            "present_calls": total("present_calls"),
            "present_errors": total("present_errors"),
            "damage_regions": total("regions"),
            "damage_pixels": total("pixels", "damage_pixels"),
            "damage_input_pixels_known": total("input_pixels_known"),
            "damage_plan_tiles": total("planner_tiles"),
            "damage_plan_skipped_tiles": total("planner_skipped_tiles"),
            "damage_plan_full_tile": total("planner_full_tile"),
            "damage_plan_regions": total("planner_regions"),
            "damage_plan_us": total("planner_us"),
            "damage_plan_min_call_us": min(
                (
                    int(sample.get("planner_min_us", "0"))
                    for sample in parsed
                    if int(sample.get("planner_tiles", "0")) > 0
                ),
                default=0,
            ),
            "damage_plan_max_call_us": max(
                (int(sample.get("planner_max_us", "0")) for sample in parsed),
                default=0,
            ),
            "present_bytes": total("present_bytes"),
            "ipc": total("ipc"),
            "ipc_render_counters_available": int(
                any(
                    "ipc_render_requests" in sample and "ipc_render_batches" in sample
                    for sample in parsed
                )
            ),
            "ipc_render_requests": total("ipc_render_requests"),
            "ipc_render_batches": total("ipc_render_batches"),
            "input": max(
                0, total("input") - (2 if baseline_compat else 0)
            ),
            "synthetic_wake_input_events_excluded": (
                2 if baseline_compat else 0
            ),
            "interval_ms": total("interval_ms"),
            "wait_us": total("wait_us", "wait_ms", 1_000),
            "active_us": total("active_us", "active_ms", 1_000),
            "loops": total("loops"),
            "input_to_present_samples": total("input_to_present_samples"),
            "pointer_motion_coalesced": total("pointer_motion_coalesced"),
            "render_us": total("render_us", "render_ms", 1_000),
            "compose_us": total("compose_us", "compose_ms", 1_000),
            "compositor_us": total("compositor_us"),
            "cursor_us": total("cursor_us"),
            "compositor_windows_examined": total("windows_examined"),
            "compositor_damage_candidates": total("damage_candidates"),
            "compositor_occluded_candidates": total("occluded_candidates"),
            "compositor_visible_fragments_tested": total("visible_fragments_tested"),
            "compositor_client_copied_pixels": total("copied_pixels"),
            "compositor_text_glyphs": total("text_glyphs"),
            "compositor_text_pixels": total("text_pixels"),
            "compositor_text_us": total("text_render_us"),
            "compositor_text_calls": total("text_render_calls"),
            "bulk_copy_ops": total("bulk_copy_ops"),
            "bulk_copy_pixels": total("bulk_copy_pixels"),
            "bulk_fill_ops": total("bulk_fill_ops"),
            "bulk_fill_pixels": total("bulk_fill_pixels"),
            "line_ops": total("line_ops"),
            "line_pixels": total("line_pixels"),
            "present_us": total("present_us", "present_ms", 1_000),
            "damage_us": total("damage_us"),
            "damage_input_regions": total("input_regions"),
            "damage_overflows": total("overflow_fallbacks"),
            "plan_us": total("plan_us"),
            "plan_rebuild_us": total("plan_rebuild_us"),
            "plan_rebuilds": total("plan_rebuilds"),
            "kernel_validation_us": total("validation_us"),
            "kernel_surface_copy_us": total("surface_copy_us"),
            "kernel_composition_us": total("composition_us"),
            "kernel_scanout_write_us": total("scanout_write_us"),
            "kernel_perf_available": kernel_perf_available,
            "terminal_perf_samples": len(terminal_parsed),
            "terminal_interval_ms": sum_perf_counter(terminal_parsed, "interval_ms"),
            "terminal_render_calls": sum_perf_counter(terminal_parsed, "render_calls"),
            "terminal_render_us": sum_perf_counter(terminal_parsed, "render_us"),
            "terminal_text_glyphs": sum_perf_counter(terminal_parsed, "text_glyphs"),
            "terminal_text_pixels": sum_perf_counter(terminal_parsed, "text_pixels"),
            "terminal_text_render_us": sum_perf_counter(terminal_parsed, "text_render_us"),
            "terminal_text_render_calls": sum_perf_counter(terminal_parsed, "text_render_calls"),
        }
        for metric, prefix in (
            ("frame_interval", "fi"),
            ("render_duration", "rd"),
            ("input_to_present", "il"),
        ):
            histogram = aggregate_perf_histogram(parsed, prefix)
            for field, value in histogram.items():
                aggregate[f"{metric}_{field}"] = value

        # Client buffers use four-byte XRGB8888 pixels; this is transferred
        # byte volume derived from the exact clipped pixel-copy count.
        aggregate["average_compositor_text_glyphs_per_frame"] = (
            round(aggregate["compositor_text_glyphs"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_text_render_calls_per_frame"] = (
            round(aggregate["compositor_text_calls"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_text_render_us_per_call"] = (
            round(aggregate["compositor_text_us"] / aggregate["compositor_text_calls"], 2)
            if aggregate["compositor_text_calls"] else 0.0
        )
        aggregate["average_compositor_text_render_us_per_frame"] = (
            round(aggregate["compositor_text_us"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_terminal_text_render_calls_per_render"] = (
            round(aggregate["terminal_text_render_calls"] / aggregate["terminal_render_calls"], 2)
            if aggregate["terminal_render_calls"] else 0.0
        )
        aggregate["average_terminal_text_render_us_per_call"] = (
            round(aggregate["terminal_text_render_us"] / aggregate["terminal_text_render_calls"], 2)
            if aggregate["terminal_text_render_calls"] else 0.0
        )
        aggregate["average_terminal_text_render_us_per_render"] = (
            round(aggregate["terminal_text_render_us"] / aggregate["terminal_render_calls"], 2)
            if aggregate["terminal_render_calls"] else 0.0
        )
        aggregate["average_compositor_text_pixels_per_frame"] = (
            round(aggregate["compositor_text_pixels"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_terminal_render_us"] = (
            round(aggregate["terminal_render_us"] / aggregate["terminal_render_calls"], 2)
            if aggregate["terminal_render_calls"] else 0.0
        )
        aggregate["average_terminal_text_glyphs_per_render"] = (
            round(aggregate["terminal_text_glyphs"] / aggregate["terminal_render_calls"], 2)
            if aggregate["terminal_render_calls"] else 0.0
        )
        aggregate["average_terminal_text_pixels_per_render"] = (
            round(aggregate["terminal_text_pixels"] / aggregate["terminal_render_calls"], 2)
            if aggregate["terminal_render_calls"] else 0.0
        )
        aggregate["compositor_client_copied_bytes"] = xrgb8888_copy_bytes(
            aggregate["compositor_client_copied_pixels"]
        )
        accounted_elapsed_us = aggregate["wait_us"] + aggregate["active_us"]
        wall_elapsed_us = aggregate["interval_ms"] * 1_000
        elapsed_us = wall_elapsed_us or accounted_elapsed_us
        aggregate["accounted_elapsed_us"] = accounted_elapsed_us
        aggregate["unaccounted_elapsed_us"] = max(0, elapsed_us - accounted_elapsed_us)
        aggregate["effective_fps"] = (
            round(aggregate["frames"] * 1_000_000 / elapsed_us, 3)
            if elapsed_us else 0.0
        )
        if active_duration_s is not None and active_duration_s > 0:
            aggregate["active_duration_seconds"] = round(active_duration_s, 3)
            aggregate["active_fps"] = round(
                aggregate["frames"] / active_duration_s, 3
            )
            aggregate["active_input_hz"] = round(
                aggregate["input"] / active_duration_s, 3
            )
        aggregate["active_time_percent"] = (
            round(aggregate["active_us"] * 100 / elapsed_us, 2)
            if elapsed_us else 0.0
        )
        aggregate["accounted_time_percent"] = (
            round(accounted_elapsed_us * 100 / elapsed_us, 2)
            if elapsed_us else 0.0
        )
        aggregate["average_render_us"] = (
            round(aggregate["render_us"] / aggregate["render_calls"], 2)
            if aggregate["render_calls"] else 0.0
        )
        aggregate["average_damage_us_per_render"] = (
            round(aggregate["damage_us"] / aggregate["render_calls"], 2)
            if aggregate["render_calls"] else 0.0
        )
        aggregate["average_compose_us_per_render"] = (
            round(aggregate["compose_us"] / aggregate["render_calls"], 2)
            if aggregate["render_calls"] else 0.0
        )
        aggregate["average_compositor_us_per_frame"] = (
            round(aggregate["compositor_us"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_cursor_us_per_frame"] = (
            round(aggregate["cursor_us"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_windows_examined_per_frame"] = (
            round(aggregate["compositor_windows_examined"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_damage_candidates_per_frame"] = (
            round(aggregate["compositor_damage_candidates"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_occluded_candidates_per_frame"] = (
            round(aggregate["compositor_occluded_candidates"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_visible_fragments_tested_per_frame"] = (
            round(aggregate["compositor_visible_fragments_tested"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_client_copied_pixels_per_frame"] = (
            round(aggregate["compositor_client_copied_pixels"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_compositor_client_copied_bytes_per_frame"] = (
            round(aggregate["compositor_client_copied_bytes"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_bulk_copy_ops_per_frame"] = (
            round(aggregate["bulk_copy_ops"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_bulk_copy_pixels_per_frame"] = (
            round(aggregate["bulk_copy_pixels"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_bulk_fill_ops_per_frame"] = (
            round(aggregate["bulk_fill_ops"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_bulk_fill_pixels_per_frame"] = (
            round(aggregate["bulk_fill_pixels"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_line_ops_per_frame"] = (
            round(aggregate["line_ops"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_line_pixels_per_frame"] = (
            round(aggregate["line_pixels"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_input_regions_per_render"] = (
            round(aggregate["damage_input_regions"] / aggregate["render_calls"], 2)
            if aggregate["render_calls"] else 0.0
        )
        aggregate["average_output_regions_per_frame"] = (
            round(aggregate["damage_regions"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_damage_input_pixels_known_per_frame"] = (
            round(aggregate["damage_input_pixels_known"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_damage_plan_us_per_tile"] = (
            round(
                aggregate["damage_plan_us"]
                / aggregate["damage_plan_tiles"],
                2,
            )
            if aggregate["damage_plan_tiles"] else 0.0
        )
        aggregate["average_damage_pixels_per_frame"] = (
            round(aggregate["damage_pixels"] / aggregate["frames"], 2)
            if aggregate["frames"] else 0.0
        )
        aggregate["average_plan_us"] = (
            round(aggregate["plan_us"] / aggregate["render_calls"], 2)
            if aggregate["render_calls"] else 0.0
        )
        aggregate["average_plan_rebuild_us"] = (
            round(aggregate["plan_rebuild_us"] / aggregate["plan_rebuilds"], 2)
            if aggregate["plan_rebuilds"] else 0.0
        )
        aggregate["average_present_us"] = (
            round(aggregate["present_us"] / aggregate["present_calls"], 2)
            if aggregate["present_calls"] else 0.0
        )
        aggregate["average_present_bytes"] = (
            round(aggregate["present_bytes"] / aggregate["present_calls"], 2)
            if aggregate["present_calls"] else 0.0
        )
        screenshot = log_path.with_name(f"{artifact_prefix}-{label}.ppm")
        capture_screen(stream, screenshot)
        samples.append({
            "workload": label,
            "screenshot": screenshot.name,
            "instrumentation_version": (
                "legacy-ms"
                if legacy_metrics
                else (
                    "high-resolution-kernel-split"
                    if kernel_perf_available
                    else "high-resolution"
                )
            ),
            "clock_resolution_us": clock_resolution_us,
            "presentation_scope": (
                "legacy synchronous present counters" if legacy_metrics
                else latest.get("scope", "sync_syscall_kernel_copy_output")
            ),
            "scanout_completion": "not_separately_observable",
            "samples": new_lines,
            "aggregate": aggregate,
            "guest_interval_seconds": round(elapsed_us / 1_000_000, 3),
            "latest_percentiles": {
                key: value for key, value in latest.items()
                if "p50_" in key or "p95_" in key
            },
        })
        last_report_host_time = time.monotonic()

    # Keep the pointer in an empty desktop corner for deterministic
    # background/cursor checks; no window can receive events at this position.
    empty_corner_x = min(16, screen_width - 1)
    empty_corner_y = min(16, screen_height - 1)
    move_pointer_to(empty_corner_x, empty_corner_y)
    capture_screen(stream, initial_screen)

    # Discard startup composition and obtain a clean report boundary.
    # The newer guest also emits a presentation marker; the pinned baseline
    # exposes only the legacy SHINU_PERF summary.
    warmup_before = perf_count()
    wait_for_next_perf_report(warmup_before + 1, "performance warmup")
    warmup_report_count = perf_count()
    if not baseline_compat:
        wait_for_occurrences(
            log_path, "SHINU_PERF_PRESENTATION", warmup_report_count,
            min(timeout, 5.0),
        )
    last_report_host_time = time.monotonic()

    # 1. A true idle interval. The compatibility wake is a no-render event
    # for the pinned baseline and remains intercepted by the newer guest.
    before = begin_workload()
    record_workload("01-idle", before)
    idle = samples[-1]["aggregate"]
    if (
        idle["frames"]
        or idle["present_calls"]
        or idle["render_calls"] != idle["no_damage"]
        or idle["damage_regions"]
        or idle["damage_pixels"]
        or idle["present_bytes"]
    ):
        raise RuntimeError(f"idle desktop performed damage or presentation work: {idle}")
    # Keep a quiet gap between the idle sample and the terminal-update workload.
    time.sleep(1.1)

    # 2. Small-area terminal updates.
    before = begin_workload()
    for index in range(3):
        type_text(stream, f"echo PERF_SMALL_{index}")
        press_key(stream, "ret")
    record_workload("02-terminal-small-updates", before)
    if samples[-1]["aggregate"]["frames"] == 0:
        raise RuntimeError("terminal update workload produced no frames")

    # Raise the demo from its exposed client area so its title bar is available.
    before_focus = log_path.read_text(errors="replace").count("SHINU_DESK03_DEMO_FOCUS_OK")
    move_pointer_to(min(760, screen_width - 40), screen_height - 20)
    button("left", True)
    button("left", False)
    if baseline_compat:
        focus_screen = log_path.with_name(f"{artifact_prefix}-demo-raised.ppm")
        wait_for_screen_pixel(
            stream, focus_screen, min(700, screen_width - 20), demo_top + 10,
            (230, 181, 102), min(timeout, 5.0),
        )
    else:
        wait_for_occurrences(
            log_path, "SHINU_DESK03_DEMO_FOCUS_OK", before_focus + 1, timeout
        )

    # 3. Continuous movement over both the static desktop and overlapping terminal.
    initial_demo_left, initial_demo_top = demo_left, demo_top
    # The initial desktop capture has the terminal in front of the demo.
    # After the demo is raised and moved away, its old bounds must reveal that
    # terminal scene. Capturing here would instead include the demo itself
    # (now focused above the terminal) and make the expected pixels wrong.
    switch_to_terminal()
    press_keys(stream, ["alt", "tab"])
    destinations = [
        (max(0, screen_width - demo_width - 16), max(0, screen_height - demo_height - title_height - 16)),
        (16, 24),
        (max(0, screen_width // 2 - demo_width // 2), max(0, screen_height // 3)),
        (max(0, screen_width - demo_width - 16), max(0, screen_height // 3)),
    ]
    grab_x, grab_y = demo_left + 100, demo_top + 6
    drag_elapsed_seconds, before = drag_path(
        grab_x,
        grab_y,
        [
            (destination_left + 100, destination_top + 6)
            for destination_left, destination_top in destinations
        ],
        begin_workload_at_start=True,
    )
    demo_left, demo_top = destinations[-1]
    if before is None:
        raise RuntimeError("continuous movement workload did not capture its active start")
    record_workload(
        "03-continuous-overlap-movement", before,
        active_duration_s=drag_elapsed_seconds,
    )
    if samples[-1]["aggregate"]["frames"] == 0:
        raise RuntimeError("continuous movement workload produced no frames")

    movement_screen = log_path.with_name(f"{artifact_prefix}-movement-restored.ppm")
    capture_screen(stream, movement_screen)
    final_bounds = (
        demo_left,
        demo_top,
        demo_left + demo_width,
        demo_top + title_height + demo_height,
    )
    movement_points = [
        ("titlebar", initial_demo_left + 8, initial_demo_top + 8),
        (
            "client-center",
            initial_demo_left + demo_width // 2,
            initial_demo_top + title_height + demo_height // 2,
        ),
        (
            "client-lower-right",
            initial_demo_left + demo_width - 8,
            initial_demo_top + title_height + demo_height - 8,
        ),
    ]
    movement_checks = []
    for label, x, y in movement_points:
        if not (0 <= x < screen_width and 0 <= y < screen_height):
            continue
        if final_bounds[0] <= x < final_bounds[2] and final_bounds[1] <= y < final_bounds[3]:
            continue
        expected = screen_pixel(initial_screen, x, y)
        actual = screen_pixel(movement_screen, x, y)
        movement_checks.append({
            "label": label,
            "x": x,
            "y": y,
            "underlay_pixel": expected,
            "restored_pixel": actual,
            "passed": actual == expected,
        })
    movement_passed = bool(movement_checks) and all(
        item["passed"] for item in movement_checks
    )
    visual_checks.append({
        "workload": "movement-old-bounds-restoration",
        "samples": movement_checks,
        "passed": movement_passed,
    })
    if not movement_passed and not baseline_compat:
        raise RuntimeError(
            "window movement did not restore its previous bounds: "
            f"{movement_checks}"
        )

    # 4. A single long-distance movement across the output.
    long_old_left, long_old_top = demo_left, demo_top
    long_underlay = log_path.with_name(f"{artifact_prefix}-long-move-underlay.ppm")
    switch_to_terminal()
    capture_screen(stream, long_underlay)
    press_keys(stream, ["alt", "tab"])
    long_left = 16 if demo_left > screen_width // 2 else max(0, screen_width - demo_width - 16)
    long_top = 24
    drag_elapsed_seconds, before = drag_path(
        demo_left + 100,
        demo_top + 6,
        [(long_left + 100, long_top + 6)],
        begin_workload_at_start=True,
    )
    demo_left, demo_top = long_left, long_top
    if before is None:
        raise RuntimeError("long-distance movement workload did not capture its active start")
    record_workload(
        "04-long-distance-movement",
        before,
        active_duration_s=drag_elapsed_seconds,
    )
    long_screen = log_path.with_name(f"{artifact_prefix}-long-move-restored.ppm")
    capture_screen(stream, long_screen)
    # The demo starts to the right of the terminal, so its vacated bounds
    # should reveal the desktop background rather than the pre-move window.
    long_background_pixel = screen_pixel(long_underlay, 48, 48)
    long_final_bounds = (
        demo_left,
        demo_top,
        demo_left + demo_width,
        demo_top + title_height + demo_height,
    )
    long_points = [
        ("titlebar", long_old_left + 8, long_old_top + 8),
        (
            "client-center",
            long_old_left + demo_width // 2,
            long_old_top + title_height + demo_height // 2,
        ),
        (
            "client-lower-right",
            long_old_left + demo_width - 8,
            long_old_top + title_height + demo_height - 8,
        ),
    ]
    long_checks = []
    for label, x, y in long_points:
        if not (0 <= x < screen_width and 0 <= y < screen_height):
            continue
        if (
            long_final_bounds[0] <= x < long_final_bounds[2]
            and long_final_bounds[1] <= y < long_final_bounds[3]
        ):
            continue
        expected = long_background_pixel
        actual = screen_pixel(long_screen, x, y)
        long_checks.append({
            "label": label,
            "x": x,
            "y": y,
            "background_pixel": expected,
            "restored_pixel": actual,
            "passed": actual == expected,
        })
    long_passed = bool(long_checks) and all(
        item["passed"] for item in long_checks
    )
    visual_checks.append({
        "workload": "long-distance-movement-old-bounds-restoration",
        "samples": long_checks,
        "passed": long_passed,
    })
    if not long_passed and not baseline_compat:
        raise RuntimeError(
            "long-distance movement did not restore its previous bounds: "
            f"{long_checks}"
        )

    # 5. Shrink the window while its content changes, then verify the
    # newly exposed right/bottom strips match the scene underneath it.
    resize_underlay = log_path.with_name(f"{artifact_prefix}-resize-underlay.ppm")
    switch_to_terminal()
    capture_screen(stream, resize_underlay)
    press_keys(stream, ["alt", "tab"])
    resize_start_x = min(screen_width - 4, demo_left + demo_width - 10)
    resize_start_y = min(screen_height - 4, demo_top + title_height + demo_height - 10)
    resize_end_x = max(demo_left + 96, resize_start_x - 48)
    resize_end_y = max(demo_top + title_height + 64, resize_start_y - 32)
    resize_dx = resize_start_x - resize_end_x
    resize_dy = resize_start_y - resize_end_y
    before = begin_workload()
    demo_key_marker = "SHINU_DESK03_DEMO_KEY_RECEIVED"
    demo_key_count = log_path.read_text(errors="replace").count(demo_key_marker)
    if baseline_compat:
        # The old demo draws its input counter near the bottom of its original
        # 200-pixel client surface. Send the key before shrinking that surface,
        # then verify the counter pixels changed before the resize begins.
        demo_key_before = log_path.with_name(f"{artifact_prefix}-demo-key-before.ppm")
        demo_key_after = log_path.with_name(f"{artifact_prefix}-demo-key-after.ppm")
        capture_screen(stream, demo_key_before)
        press_key(stream, "a")
        wait_for_screen_region_change(
            stream, demo_key_after, demo_key_before,
            demo_left + 170, demo_top + title_height + 178, 60, 20,
            min(timeout, 5.0),
        )
    else:
        press_key(stream, "a")
        wait_for_occurrences(
            log_path, demo_key_marker, demo_key_count + 1, min(timeout, 5.0)
        )
    before_resize = log_path.read_text(errors="replace").count("SHINU_DESK03_RESIZE_COMPOSED")
    drag(
        resize_start_x, resize_start_y, resize_end_x, resize_end_y,
        expect_window_move=False,
    )
    wait_for_occurrences(
        log_path, "SHINU_DESK03_RESIZE_COMPOSED", before_resize + 1, timeout
    )
    record_workload("05-resize-changing-content", before)

    resize_screen = log_path.with_name(f"{artifact_prefix}-resize-restored.ppm")
    capture_screen(stream, resize_screen)
    # The pre-resize screenshot contains the window being shrunk. It is a
    # valid expected underlay only where another window (the terminal) covers
    # the exposed strip; elsewhere the correct scene is the desktop background.
    desktop_background = screen_pixel(initial_screen, screen_width - 8, 8)
    terminal_outer_bounds = (80, 72, 880, 574)
    resize_points = []
    if resize_dx > 0:
        exposed_x = demo_left + demo_width - resize_dx // 2
        resize_points.extend([
            ("right-titlebar-exposed-strip", exposed_x, demo_top + 8),
            (
                "right-client-exposed-strip",
                exposed_x,
                demo_top + title_height + demo_height // 2,
            ),
        ])
    if resize_dy > 0:
        resize_points.append((
            "bottom-exposed-strip",
            demo_left + demo_width // 2,
            demo_top + title_height + demo_height - resize_dy // 2,
        ))
    resize_checks = []
    for label, x, y in resize_points:
        if not (0 <= x < screen_width and 0 <= y < screen_height):
            continue
        terminal_covers_point = (
            terminal_outer_bounds[0] <= x < terminal_outer_bounds[2]
            and terminal_outer_bounds[1] <= y < terminal_outer_bounds[3]
        )
        expected = (
            screen_pixel(resize_underlay, x, y)
            if terminal_covers_point
            else desktop_background
        )
        actual = screen_pixel(resize_screen, x, y)
        resize_checks.append({
            "label": label,
            "x": x,
            "y": y,
            "underlay_pixel": expected,
            "restored_pixel": actual,
            "passed": actual == expected,
        })
    resize_passed = bool(resize_checks) and all(
        item["passed"] for item in resize_checks
    )
    visual_checks.append({
        "workload": "resize-exposed-region-restoration",
        "samples": resize_checks,
        "passed": resize_passed,
    })
    if not resize_passed and not baseline_compat:
        raise RuntimeError(
            "resizing did not restore newly exposed regions: "
            f"{resize_checks}"
        )

    # Restore the original size so the following workloads use the same
    # window geometry as the movement and close checks.
    before_expand = begin_workload()
    before_resize = log_path.read_text(errors="replace").count("SHINU_DESK03_RESIZE_COMPOSED")
    # The resize endpoint is the new window's exclusive right/bottom
    # edge. Start the reverse drag eight pixels inside the resize handle;
    # clicking the edge itself falls through hit-testing to the window below.
    drag(
        resize_end_x - 8, resize_end_y - 8, resize_start_x, resize_start_y,
        expect_window_move=False,
    )
    wait_for_occurrences(
        log_path, "SHINU_DESK03_RESIZE_COMPOSED", before_resize + 1, timeout
    )
    reverse_resize_screen = log_path.with_name(
        f"{artifact_prefix}-resize-reverse-restored.ppm"
    )
    capture_screen(stream, reverse_resize_screen)
    # The demo redraws its new client surface from a known opaque background.
    # Check pixels near both far edges of the restored size, outside its text
    # and decoration, so stale pixels from the smaller/larger surface cannot
    # pass merely because the resize acknowledgement was received.
    reverse_resize_checks = []
    for label, x, y in [
        (
            "restored-client-upper-right",
            demo_left + demo_width - 8,
            demo_top + title_height + 8,
        ),
        (
            "restored-client-lower-left",
            demo_left + 8,
            demo_top + title_height + demo_height - 8,
        ),
    ]:
        actual = screen_pixel(reverse_resize_screen, x, y)
        reverse_resize_checks.append({
            "label": label,
            "x": x,
            "y": y,
            "expected": (16, 17, 19),
            "actual": actual,
            "passed": actual == (16, 17, 19),
        })
    reverse_resize_passed = all(
        item["passed"] for item in reverse_resize_checks
    )
    visual_checks.append({
        "workload": "resize-reverse-restoration",
        "samples": reverse_resize_checks,
        "passed": reverse_resize_passed,
    })
    if not reverse_resize_passed and not baseline_compat:
        raise RuntimeError(
            "reverse resize did not restore the demo client surface: "
            f"{reverse_resize_checks}"
        )
    record_workload("09-resize-restore-original-size", before_expand)

    # 8. Interleave updates from both clients while both remain alive.
    before = begin_workload()
    press_keys(stream, ["alt", "tab"])
    type_text(stream, "echo PERF_CONCURRENT_TERMINAL_A")
    press_key(stream, "ret")
    press_keys(stream, ["alt", "tab"])
    press_key(stream, "a")
    press_key(stream, "b")
    press_keys(stream, ["alt", "tab"])
    type_text(stream, "echo PERF_CONCURRENT_TERMINAL_B")
    press_key(stream, "ret")
    press_keys(stream, ["alt", "tab"])
    record_workload("08-concurrent-client-updates", before)

    # 6. Close the upper demo and compare its titlebar, borders, and client
    # area against the terminal-only framebuffer captured before closing it.
    before_pointer_move = perf_count()
    pointer_moved = move_pointer_to(8, 8)
    if pointer_moved:
        wait_for_next_perf_report(
            before_pointer_move + 1, "cursor reposition before close"
        )
    # Focus changes are input-state transitions, not guaranteed scene damage.
    # Wait for the terminal's focus acknowledgement rather than requiring an
    # unrelated compositor performance report when the focus decoration is
    # visually unchanged.
    switch_to_terminal()
    underlay_screen = log_path.with_name(f"{artifact_prefix}-terminal-underlay.ppm")
    capture_screen(stream, underlay_screen)
    close_points = [
        ("titlebar", demo_left + 8, demo_top + 8),
        ("left-border", demo_left + 1, demo_top + title_height + demo_height // 2),
        (
            "client-center",
            demo_left + demo_width // 2,
            demo_top + title_height + demo_height // 2,
        ),
        (
            "right-border",
            demo_left + demo_width - 1,
            demo_top + title_height + demo_height // 2,
        ),
        (
            "client-lower-right",
            demo_left + demo_width - 8,
            demo_top + title_height + demo_height - 8,
        ),
    ]
    # Complete the focus transition before opening the measured interval.
    # Otherwise the demo's focus redraw can be counted as part of close latency,
    # making this workload depend on how quickly QMP delivers the next key chord.
    demo_focus_count = log_path.read_text(errors="replace").count(
        "SHINU_DESK03_DEMO_FOCUS_OK"
    )
    press_keys(stream, ["alt", "tab"])
    wait_for_occurrences(
        log_path, "SHINU_DESK03_DEMO_FOCUS_OK", demo_focus_count + 1, timeout
    )
    before = begin_workload()
    before_exit = log_path.read_text(errors="replace").count("SHINU_DESK03_CLIENT_EXITED")
    press_keys(stream, ["alt", "f4"])
    wait_for_occurrences(log_path, "SHINU_DESK03_CLIENT_EXITED", before_exit + 1, timeout)
    record_workload("06-close-and-underlay-restoration", before)
    closed_screen = log_path.with_name(f"{artifact_prefix}-upper-closed.ppm")
    capture_screen(stream, closed_screen)
    close_checks = []
    for label, x, y in close_points:
        if not (0 <= x < screen_width and 0 <= y < screen_height):
            continue
        terminal_covers_point = (
            terminal_outer_bounds[0] <= x < terminal_outer_bounds[2]
            and terminal_outer_bounds[1] <= y < terminal_outer_bounds[3]
        )
        expected = (
            screen_pixel(underlay_screen, x, y)
            if terminal_covers_point
            else desktop_background
        )
        actual = screen_pixel(closed_screen, x, y)
        close_checks.append({
            "label": label,
            "x": x,
            "y": y,
            "underlay_pixel": expected,
            "restored_pixel": actual,
            "passed": actual == expected,
        })
    visual_check = {
        "workload": "close-and-underlay-restoration",
        "samples": close_checks,
        "passed": bool(close_checks) and all(item["passed"] for item in close_checks),
    }
    visual_checks.append(visual_check)
    if not visual_check["passed"] and not baseline_compat:
        raise RuntimeError(
            "closing upper client did not restore terminal underlay: "
            f"{close_checks}"
        )

    # 7. Rapid cursor traversal across window and desktop boundaries. The
    # final cursor returns to its starting point; every prior cursor footprint
    # must match the same scene without a stale cursor image.
    cursor_underlay = log_path.with_name(f"{artifact_prefix}-cursor-underlay.ppm")
    capture_screen(stream, cursor_underlay)
    cursor_targets = [
        (8, 8), (screen_width - 8, 8), (screen_width - 8, screen_height - 8),
        (8, screen_height - 8), (screen_width // 2, screen_height // 2),
        (100, 120), (screen_width - 24, screen_height // 2),
        (screen_width // 3, screen_height - 24), (8, 8),
    ]
    before = begin_workload()
    for target_x, target_y in cursor_targets:
        move_pointer_to(target_x, target_y)
    record_workload("07-rapid-pointer-and-cursor-overlap", before)
    cursor_screen = log_path.with_name(f"{artifact_prefix}-cursor-restored.ppm")
    capture_screen(stream, cursor_screen)
    cursor_checks = []
    for index, (target_x, target_y) in enumerate(cursor_targets[1:-1], start=1):
        sample_x = target_x + 1
        sample_y = target_y + 2
        if not (0 <= sample_x < screen_width and 0 <= sample_y < screen_height):
            continue
        expected = screen_pixel(cursor_underlay, sample_x, sample_y)
        actual = screen_pixel(cursor_screen, sample_x, sample_y)
        cursor_checks.append({
            "position_index": index,
            "x": sample_x,
            "y": sample_y,
            "underlay_pixel": expected,
            "restored_pixel": actual,
            "passed": actual == expected,
        })
    cursor_passed = bool(cursor_checks) and all(
        item["passed"] for item in cursor_checks
    )
    visual_checks.append({
        "workload": "cursor-old-bounds-restoration",
        "samples": cursor_checks,
        "passed": cursor_passed,
    })
    if not cursor_passed and not baseline_compat:
        raise RuntimeError(
            "cursor movement left stale pixels: "
            f"{cursor_checks}"
        )

    samples.sort(key=lambda item: int(item["workload"].split("-", 1)[0]))
    qemu_version = subprocess.check_output(
        ["qemu-system-x86_64", "--version"], text=True
    ).splitlines()[0]
    repository = Path(__file__).resolve().parents[1]
    if harness_commit is None:
        harness_commit = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=repository, text=True
        ).strip()
    result = {
        "commit": guest_commit or harness_commit,
        "harness_commit": harness_commit,
        "qemu_version": qemu_version,
        "performance_clock_source": (
            re.search(r"SHINU_PERF_CLOCK_SOURCE=([A-Z0-9_]+)", log_text).group(1)
            if re.search(r"SHINU_PERF_CLOCK_SOURCE=([A-Z0-9_]+)", log_text)
            else "legacy-unknown"
        ),
        "qemu_configuration": {
            "machine": "q35",
            "cpu_model": cpu_model,
            "cpus": 4,
            "guest_ram_mb": 512,
            "firmware": "OVMF",
            "display": "headless GOP framebuffer; QMP screendump",
            "block_device": "VirtIO PCI modern transport",
            "network_device": "e1000e on PCIe root port rp1",
            "virtio_mode": "modern (disable-legacy=on)",
            "boot": "CD-ROM, OVMF UEFI, no reboot/no shutdown",
            "qemu_arguments": [
                "-machine q35",
                f"-cpu {cpu_model}",
                "-smp 4",
                "-drive id=blockdisk,file=<DISK_IMAGE>,if=none,format=raw",
                "-device pcie-root-port,id=rp1,bus=pcie.0,port=0x10,chassis=1,slot=5",
                "-device pcie-pci-bridge,id=pcie_pci,bus=pcie.0,addr=0x3",
                "-device pci-bridge,id=pci.1,bus=pcie_pci,chassis_nr=2,addr=0x1",
                "-device virtio-blk-pci,drive=blockdisk,bus=pci.1,addr=0x0,disable-legacy=on",
                "-netdev user,id=net-rp1",
                "-device e1000e,netdev=net-rp1,bus=rp1,addr=0x0",
                "-m 512M",
                "-drive if=pflash,format=raw,readonly=on,file=<OVMF_CODE>",
                "-drive if=pflash,format=raw,file=<OVMF_VARS>",
                "-cdrom build/shinu-virtio-blk-test.iso",
                "-boot order=d",
                "-serial file:<SERIAL_LOG>",
                "-qmp unix:<QMP_SOCKET>,server=on,wait=off",
                "-monitor none",
                "-display none",
                "-no-reboot",
                "-no-shutdown",
            ],
            "window_count": 2,
            "initial_windows": [
                {"client": "terminal", "width": 800, "height": 480},
                {"client": "demo", "width": 360, "height": 200},
            ],
            "input_cadence": "window drag: 75 Hz target (13.33 ms); pointer traversal: 50 Hz target (20 ms); keyboard events via QMP; Insert report wake excluded",
        },
        "resolution": {"width": screen_width, "height": screen_height},
        "visual_checks": visual_checks,
        "workloads": samples,
    }
    result_path = log_path.with_name(f"{artifact_prefix}-results.json")
    result_path.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(f"DESK-03-PERF results: {result_path}")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--qmp", required=True, type=Path)
    parser.add_argument("--log", required=True, type=Path)
    parser.add_argument("--timeout", type=float, default=60.0)
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--tlb-timeout-test", action="store_true")
    parser.add_argument("--no-framebuffer", action="store_true")
    parser.add_argument("--smp-only", action="store_true", help="run common Ring-3 startup and focused SMP, cross-CPU input, process-cancellation, and VirtIO checks")
    parser.add_argument("--desktop-perf", action="store_true", help="run the nine-workload desktop compositor performance suite (requires four CPUs)")
    parser.add_argument("--guest-commit", help="commit SHA represented by the booted guest image")
    parser.add_argument("--harness-commit", help="commit SHA of the host-side QEMU test harness")
    parser.add_argument("--cpu-model", default="qemu64", help="QEMU CPU model used by the desktop benchmark")
    parser.add_argument(
        "--baseline-compat", "--allow-baseline-visual-mismatch",
        dest="baseline_compat", action="store_true",
        help="enable compatibility with the pinned pre-instrumentation baseline guest",
    )
    args = parser.parse_args()

    deadline = time.monotonic() + args.timeout
    connection = None
    while time.monotonic() < deadline:
        try:
            connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            # QEMU can be CPU-starved while several TCG guests run in CI.
            # Keep QMP responsive checks bounded, but do not turn a short host
            # scheduling pause into a false guest-input failure.
            connection.settimeout(10.0)
            connection.connect(str(args.qmp))
            break
        except OSError:
            if connection is not None:
                connection.close()
            connection = None
            time.sleep(0.1)
    if connection is None:
        raise TimeoutError(f"QMP socket did not become available: {args.qmp}")

    with connection:
        stream = connection.makefile("rwb", buffering=0)
        read_qmp_greeting(stream)
        qmp_command(stream, "qmp_capabilities")

        wait_for_occurrences(args.log, "SHINU_IPC_TTY_RELEASE", 1, args.timeout)
        type_text(stream, "x")
        press_key(stream, "ret")

        # The single-vCPU variant repeats the local IPC/shared-memory lifecycle
        # twice. Each IPC pass deliberately blocks on the TTY waiter, so release
        # the second waiter as well instead of leaving shell startup blocked.
        if args.cpus == 1:
            wait_for_occurrences(args.log, "SHINU_IPC_SELFTEST_OK", 1, args.timeout)
            wait_for_occurrences(args.log, "SHINU_IPC_TTY_RELEASE", 2, args.timeout)
            type_text(stream, "x")
            press_key(stream, "ret")

        required_markers = (
            "SHINU_USERLAND_CHILD_ARGS_OK",
            "SHINU_IPC_SELFTEST_OK",
            "SHINU_SHM_SELFTEST_OK",
            "SHINU_USER_MAPPING_SELFTEST_OK",
            "SHINU_USER_HEAP_SELFTEST_OK",
            "SHINU_CWD_PROCESS_RELATIVE_OK",
            "SHINU_CWD_INVALID_USER_POINTERS_OK",
            "SHINU_FILESYSTEM_INVALID_POINTERS_OK",
            "SHINU_OPEN_HANDLE_SELFTEST_OK",
            "SHINU_FILESYSTEM_MUTATION_SELFTEST_OK",
            "SHINU_USERLAND_SELFTEST_OK",
            "SHINU_USER_SHELL_READY",
        )
        # The TLB-timeout boot uses a separate Limine configuration and
        # intentionally does not enable the VirtIO fault-injection hook.
        # Those markers are mandatory in the regular Ring-3 matrix, but not
        # in this isolated TLB quarantine scenario.
        if not args.tlb_timeout_test:
            required_markers += (
                "SHINU_VIRTIO_NOTIFICATION_FAILURE_RESET_RELEASE_OK",
                "SHINU_VIRTIO_INVALID_COMPLETION_RESET_RELEASE_OK",
                "SHINU_VIRTIO_REQUEST_FAULT_INJECTION_OK",
            )
        if args.cpus == 1:
            required_markers += ("SHINU_RING3_LOCAL_LIFECYCLE_REPEAT_OK",)
        wait_for_log(args.log, required_markers, args.timeout)
        wait_for_log(args.log, ("shinu$ ",), args.timeout)
        # Multi-vCPU variants share the same boot-time Ring-3 and SMP
        # invariants. Keep those checks in every topology, then run only the
        # interactive probes that are specific to SMP operation. The broad
        # shell/filesystem/display/desktop suite runs once in the single-vCPU
        # variant; it is not repeated in each SMP topology.
        if args.smp_only:
            smp_markers = (
                # The shell AP marker and per-CPU worker coverage prove Ring-3 AP execution.
                "SHINU_SMP_USER_SHELL_AP=1",
                "SHINU_SMP_RING3_IPC_OK",
                "SHINU_SMP_IPC_SENDER_EXIT_OK",
                "SHINU_SMP_RING3_PIPE_OK",
                "SHINU_SMP_RING3_SHARED_MEMORY_OK",
                "SHINU_SMP_RING3_TLB_SHOOTDOWN_OK",
                "SHINU_SMP_RING3_TLB_LOCAL_INVALIDATION_OK",
                "SHINU_SMP_RING3_SYSCALL_IPI_FORWARD_PROGRESS_OK",
                "SHINU_SMP_RING3_CPU_COVERAGE_OK",
                "SHINU_SMP_RING3_WORKERS_OK",
                "SHINU_SMP_RING3_CONCURRENCY_OK",
                "SHINU_SMP_RING3_CONCURRENCY_REPEAT_OK",
            )
            wait_for_log(args.log, smp_markers, args.timeout)

            # The shell must actually be running on an AP and accept input
            # there; merely observing its startup marker is insufficient.
            prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
            type_text(stream, "echo shinu_smp_input_probe")
            press_key(stream, "ret")
            wait_for_log(
                args.log,
                ("SHINU_SMP_CROSS_CPU_INPUT_OK", "shinu_smp_input_probe"),
                args.timeout,
            )
            wait_for_occurrences(args.log, "shinu$ ", prompt_count + 1, args.timeout)

            # Preserve the SMP-sensitive storage and remote process-lifecycle
            # probes that the full interactive sequence used to repeat.
            status_count = args.log.read_text(errors="replace").count("exit status: 0")
            prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
            type_text(stream, "test virtio-io-stress")
            press_key(stream, "ret")
            wait_for_log(args.log, ("SHINU_VIRTIO_IRQ_TIMER_IO_STRESS_OK",), args.timeout)
            wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)
            wait_for_occurrences(args.log, "shinu$ ", prompt_count + 1, args.timeout)

            status_count = args.log.read_text(errors="replace").count("exit status: 0")
            prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
            type_text(stream, "test cancel-selftest")
            press_key(stream, "ret")
            wait_for_log(
                args.log,
                (
                    "SHINU_PROCESS_REMOTE_CANCELLATION_OK",
                    "SHINU_PROCESS_CANCELLATION_SELFTEST_OK",
                ),
                args.timeout,
            )
            wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)
            wait_for_occurrences(args.log, "shinu$ ", prompt_count + 1, args.timeout)

            # Exercise both scheduler-backed GUI wait-any loops under SMP.
            # The full desktop interaction suite remains in the single-vCPU
            # run; this focused launch proves the server and terminal can wake
            # on their independent IPC/input/pipe sources on multiple CPUs.
            type_text(stream, "desktop")
            press_key(stream, "ret")
            wait_for_log(
                args.log,
                (
                    "SHINU_DESK03_SERVER_READY",
                    "SHINU_DESK03_TERMINAL_READY",
                    "SHINU_DESK03_SERVER_WAIT_ANY_OK",
                    "SHINU_DESK03_WAIT_ANY_OK",
                    "SHINU_DESK03_SHELL_PIPE_OK",
                ),
                args.timeout,
            )
            # The desktop terminal owns the shell's stdout pipe, so serial
            # output cannot observe its final exit-status/prompt sequence.
            # Wait for the terminal to acknowledge that it consumed the prompt
            # before measuring an idle interval.
            type_text(stream, "test 'hello world' 42")
            press_key(stream, "ret")
            external_command_markers = (
                "SHINU_DESK03_EXTERNAL_COMMAND_INPUT_ROUTING_OK",
            )
            if not args.baseline_compat:
                external_command_markers += (
                    "SHINU_DESK03_EXTERNAL_COMMAND_PROMPT_READY",
                )
            wait_for_log(args.log, external_command_markers, args.timeout)
            if args.desktop_perf:
                if args.cpus != 4:
                    raise RuntimeError("--desktop-perf requires --cpus 4")
                run_desktop_perf_suite(
                    stream, args.log, args.timeout, args.guest_commit,
                    args.harness_commit, args.cpu_model, args.baseline_compat,
                )
            return 0

        # Let the shell park in TTY input wait before injecting the first key.
        time.sleep(0.1)

        if args.no_framebuffer:
            status_count = args.log.read_text(errors="replace").count("exit status: 0")
            type_text(stream, "test display-no-device-selftest")
            press_key(stream, "ret")
            wait_for_log(args.log, ("SHINU_DISPLAY_NO_DEVICE_OK",), args.timeout)
            wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)
            return 0

        if args.tlb_timeout_test:
            type_text(stream, "test tlb-timeout-selftest")
            press_key(stream, "ret")
            wait_for_log(args.log, ("SHINU_SMP_TLB_ACK_TIMEOUT_QUARANTINE_OK", "exit status: 0"), args.timeout)
            return 0

        # Exercise the ring-3 event service through real PS/2 IRQ delivery.
        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test input-service-selftest")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_INPUT_EVENTS_READY",), args.timeout)

        mice = qmp_command(stream, "query-mice").get("return", [])
        ps2_mice = [mouse for mouse in mice if "PS/2" in mouse.get("name", "")]
        if ps2_mice:
            selected_mouse = next((mouse for mouse in ps2_mice if mouse.get("current")), ps2_mice[0])
            qmp_command(
                stream,
                "human-monitor-command",
                {"command-line": f"mouse_set {selected_mouse['index']}"},
            )

        send_key_event(stream, "shift", True)
        time.sleep(0.05)
        send_key_event(stream, "a", True)
        time.sleep(0.05)
        # QMP key-down events do not guarantee host typematic synthesis. Send
        # a second make while A remains held to exercise repeat normalization.
        send_key_event(stream, "a", True)
        time.sleep(0.05)
        send_key_event(stream, "a", False)
        time.sleep(0.05)
        send_key_event(stream, "shift", False)

        qmp_command(
            stream,
            "input-send-event",
            {
                "events": [
                    {"type": "rel", "data": {"axis": "x", "value": 35}},
                    {"type": "rel", "data": {"axis": "y", "value": 18}},
                ]
            },
        )
        time.sleep(0.1)
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": True, "button": "left"}}]},
        )
        time.sleep(0.1)
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": False, "button": "left"}}]},
        )
        wait_for_log(args.log, ("SHINU_INPUT_EVENTS_OK", "SHINU_INPUT_OVERFLOW_READY"), args.timeout)

        # Keep the application asleep while more events are published than the
        # bounded queue can hold. F1 does not feed the independent canonical TTY.
        for _ in range(96):
            send_key_event(stream, "f1", True)
            time.sleep(0.002)
            send_key_event(stream, "f1", False)
            time.sleep(0.002)
        # F12 is a final sentinel after the flood. The guest waits until its
        # key snapshot observes this press, so the queue cannot be drained
        # before all overflow-producing events have reached the input service.
        send_key_event(stream, "f12", True)
        wait_for_log(args.log, ("SHINU_INPUT_OVERFLOW_OK",), args.timeout)
        send_key_event(stream, "f12", False)
        wait_for_log(args.log, ("SHINU_INPUT_OVERFLOW_RELEASE_DRAINED",), args.timeout)

        # Two direct-child processes exercise parent-mediated focus transfer. The
        # Intermediate F3 events are queued for child one and must be discarded
        # by child two after the generation changes.
        wait_for_log(args.log, ("SHINU_INPUT_FOCUS_CHILD1_READY",), args.timeout)
        send_key_event(stream, "f2", True)
        time.sleep(0.05)
        send_key_event(stream, "f2", False)
        wait_for_log(args.log, ("SHINU_INPUT_FOCUS_STALE_READY",), args.timeout)
        send_key_event(stream, "f3", True)
        time.sleep(0.05)
        send_key_event(stream, "f3", False)
        wait_for_log(args.log, ("SHINU_INPUT_FOCUS_CHILD2_READY",), args.timeout)
        send_key_event(stream, "f4", True)
        wait_for_log(args.log, ("SHINU_INPUT_FOCUS_SWITCH_OK",), args.timeout)
        send_key_event(stream, "f4", False)

        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)
        wait_for_log(args.log, ("shinu$ ",), args.timeout)

        type_text(stream, "echo 'hello world'")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "hello world", 2, args.timeout)
        wait_for_log(args.log, ("SHINU_DIRECTORY_SYSCALL_SELFTEST_OK",), args.timeout)

        type_text(stream, "cd /bin")
        press_key(stream, "ret")
        type_text(stream, "pwd")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "\n/bin\n", 1, args.timeout)

        type_text(stream, "ls")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SH.ELF (",), args.timeout)

        type_text(stream, "ls .")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "SH.ELF (", 2, args.timeout)

        type_text(stream, "ls ..")
        press_key(stream, "ret")
        wait_for_log(args.log, ("BIN/",), args.timeout)

        type_text(stream, "cat ../readme.txt")
        press_key(stream, "ret")
        wait_for_log(args.log, ("Shinu OS FAT32 VFS is online.",), args.timeout)

        type_text(stream, "cat /readme.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "Shinu OS FAT32 VFS is online.", 2, args.timeout)

        type_text(stream, "cd /missing-directory")
        press_key(stream, "ret")
        wait_for_log(args.log, ("cd: unable to change directory (errno -2)",), args.timeout)
        type_text(stream, "pwd")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "\n/bin\n", 2, args.timeout)

        type_text(stream, "cd ..")
        press_key(stream, "ret")
        type_text(stream, "pwd")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "\n/\n", 1, args.timeout)

        type_text(stream, "cd ..")
        press_key(stream, "ret")
        type_text(stream, "pwd")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "\n/\n", 2, args.timeout)

        type_text(stream, "cd /bin")
        press_key(stream, "ret")
        type_text(stream, "./test.elf 'hello world' 42")
        press_key(stream, "ret")
        wait_for_log(args.log, ("exit status: 23",), args.timeout)
        wait_for_occurrences(args.log, "SHINU_USERLAND_CHILD_ARGS_OK", 2, args.timeout)

        type_text(stream, "cd /")
        press_key(stream, "ret")
        type_text(stream, "cat /readme.txt")
        press_key(stream, "ret")
        wait_for_log(args.log, ("Shinu OS FAT32 VFS is online.",), args.timeout)

        type_text(stream, "ls")
        press_key(stream, "ret")
        wait_for_log(args.log, ("BIN/",), args.timeout)

        type_text(stream, "ls /bin")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            ("SH.ELF (", "EDIT.ELF (", "LIST-38.TXT (1 bytes)", "LIST-39.TXT (1 bytes)", "BOUNDARY.TXT (1 bytes)", "Long-directory-entry-crossing-vfat-slots.txt", "résumé-資料.txt"),
            args.timeout,
        )

        type_text(stream, "ls /bin/nested")
        press_key(stream, "ret")
        wait_for_log(args.log, ("INNER.TXT (6 bytes)",), args.timeout)

        type_text(stream, "ls /readme.txt")
        press_key(stream, "ret")
        wait_for_log(args.log, ("ls: unable to open directory (errno -20)",), args.timeout)

        type_text(stream, "ls /missing-directory")
        press_key(stream, "ret")
        wait_for_log(args.log, ("ls: unable to open directory (errno -2)",), args.timeout)

        type_text(stream, "echo lsrecoveryok")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "lsrecoveryok", 1, args.timeout)

        type_text(stream, "test 'hello world' 42")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            ("SHINU_USERLAND_CHILD_ARGS_OK", "exit status: 23"),
            args.timeout,
        )
        wait_for_log(args.log, ("SHINU_ZERO_LENGTH_DESCRIPTOR_IO_OK",), args.timeout)
        wait_for_occurrences(args.log, "SHINU_IPC_SELFTEST_OK", 1, args.timeout)
        wait_for_occurrences(args.log, "SHINU_SHM_SELFTEST_OK", 1, args.timeout)
        output = args.log.read_text(errors="replace")
        if output.count("SHINU_USERLAND_CHILD_ARGS_OK") < 2:
            raise RuntimeError("external command did not run its argument-checking child")

        prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        type_text(stream, "missing")
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: spawn failed (errno -2)",), args.timeout)
        wait_for_occurrences(args.log, "shinu$ ", prompt_count + 1, args.timeout)

        prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        type_text(stream, "bad")
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: spawn failed (errno -8)",), args.timeout)
        wait_for_occurrences(args.log, "shinu$ ", prompt_count + 1, args.timeout)

        type_text(stream, "capacity")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            (
                "SHINU_USERLAND_CAPACITY_LIMIT_OK",
                "SHINU_USERLAND_CAPACITY_OPTIONS_LIMIT_OK",
                "SHINU_USERLAND_CAPACITY_SLOT_REUSE_OK",
                "exit status: 0",
            ),
            args.timeout,
        )

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test pipe-resource-selftest")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_PIPE_RESOURCE_SELFTEST_OK",), args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        tty_reader_ready_count = args.log.read_text(errors="replace").count("SHINU_TTY_READER_READY")
        type_text(stream, "test display-selftest")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DISPLAY_SCROLL_STAGE_OK",), args.timeout)
        scroll_path = args.log.parent / "display-scroll.ppm"
        width, height = capture_screen(stream, scroll_path)
        assert_screen_pixel(scroll_path, 75, 105, (0, 0, 255))
        assert_screen_pixel(scroll_path, 10, height - 10, (11, 16, 30))
        wait_for_log(args.log, ("SHINU_DISPLAY_STAGE_DAMAGE",), args.timeout)
        damage_path = args.log.parent / "display-damage.ppm"
        width, height = capture_screen(stream, damage_path)
        assert_screen_pixel(damage_path, 75, 105, (0, 0, 255))
        assert_screen_pixel(damage_path, 132, 142, (255, 0, 0))
        assert_screen_pixel(damage_path, 140, 150, (0, 255, 0))
        assert_screen_pixel(damage_path, 111, 110, (255, 255, 255))
        assert_screen_pixel(damage_path, 90, 120, (255, 255, 255))
        wait_for_log(args.log, ("SHINU_DISPLAY_STAGE_OVERLAP",), args.timeout)
        overlap_path = args.log.parent / "display-overlap.ppm"
        capture_screen(stream, overlap_path)
        assert_screen_pixel(overlap_path, 77, 107, (255, 255, 0))
        assert_screen_pixel(overlap_path, 75, 105, (0, 0, 255))
        assert_screen_pixel(overlap_path, 140, 150, (0, 255, 0))
        wait_for_log(args.log, ("SHINU_DISPLAY_INVALID_UPDATE_REJECTED",), args.timeout)
        invalid_update_path = args.log.parent / "display-invalid-update.ppm"
        capture_screen(stream, invalid_update_path)
        assert_screen_pixel(invalid_update_path, 161, 101, (0, 0, 255))
        wait_for_log(args.log, ("SHINU_DISPLAY_STAGE_COMPOSED",), args.timeout)
        composed_path = args.log.parent / "display-composed.ppm"
        width, height = capture_screen(stream, composed_path)
        assert_screen_pixel(composed_path, 50, 90, (255, 0, 0))
        assert_screen_pixel(composed_path, 80, 110, (0, 0, 255))
        assert_screen_pixel(composed_path, 140, 150, (0, 255, 0))
        wait_for_log(args.log, ("SHINU_DISPLAY_STAGE_RESTORED",), args.timeout)
        restored_path = args.log.parent / "display-restored.ppm"
        capture_screen(stream, restored_path)
        assert_screen_pixel(restored_path, 80, 110, (255, 0, 0))
        wait_for_log(args.log, ("SHINU_DISPLAY_STAGE_CONSOLE",), args.timeout)
        console_path = args.log.parent / "display-console.ppm"
        capture_screen(stream, console_path)
        assert_screen_pixel(console_path, 80, 110, (11, 16, 30))

        wait_for_log(args.log, ("SHINU_DISPLAY_TERMINATION_STAGE_VISIBLE",), args.timeout)
        termination_visible_path = args.log.parent / "display-termination-visible.ppm"
        capture_screen(stream, termination_visible_path)
        assert_screen_pixel(termination_visible_path, width - 16, height - 16, (0, 0, 255))
        wait_for_log(args.log, ("SHINU_DISPLAY_TERMINATION_STAGE_RESTORED",), args.timeout)
        termination_restored_path = args.log.parent / "display-termination-restored.ppm"
        wait_for_screen_pixel(
            stream, termination_restored_path, width - 16, height - 16,
            (11, 16, 30), min(args.timeout, 5.0),
        )
        # The test process waits before spawning the next (yellow) surface,
        # so this pixel assertion cannot race a later stage's presentation.
        wait_for_occurrences(
            args.log, "SHINU_TTY_READER_READY", tty_reader_ready_count + 1, args.timeout
        )
        tty_enter_count = args.log.read_text(errors="replace").count(
            "SHINU_TTY_ENTER_EVENT_RECEIVED"
        )
        press_enter_until_tty_receives(
            stream, args.log, tty_enter_count + 1, args.timeout
        )
        tty_reader_ready_count = args.log.read_text(errors="replace").count(
            "SHINU_TTY_READER_READY"
        )

        wait_for_log(args.log, ("SHINU_DISPLAY_EXIT_STAGE_VISIBLE",), args.timeout)
        exit_visible_path = args.log.parent / "display-exit-visible.ppm"
        wait_for_screen_pixel(
            stream, exit_visible_path, width - 16, height - 16,
            (255, 255, 0), min(args.timeout, 5.0),
        )
        # The normal-exit child remains alive until the host confirms scanout.
        press_enter_until_marker(
            stream, args.log, "SHINU_DISPLAY_EXIT_RELEASE_SENT", args.timeout
        )
        wait_for_log(args.log, ("SHINU_DISPLAY_EXIT_STAGE_RESTORED",), args.timeout)
        exit_restored_path = args.log.parent / "display-exit-restored.ppm"
        wait_for_screen_pixel(
            stream, exit_restored_path, width - 16, height - 16,
            (11, 16, 30), min(args.timeout, 5.0),
        )
        # The parent must not spawn the magenta fault surface until this
        # restored-console scanout has been observed by QMP.
        press_enter_until_marker(
            stream, args.log, "SHINU_DISPLAY_EXIT_RESTORE_RELEASE_SENT", args.timeout
        )

        wait_for_log(args.log, ("SHINU_DISPLAY_FAULT_STAGE_VISIBLE",), args.timeout)
        fault_visible_path = args.log.parent / "display-fault-visible.ppm"
        wait_for_screen_pixel(
            stream, fault_visible_path, width - 16, height - 16,
            (255, 0, 255), min(args.timeout, 5.0),
        )
        # The child is held by an IPC barrier until this exact scanout check
        # succeeds. Retry Enter until the child acknowledges the release; the
        # currently active TTY reader may still be the shell or previous child.
        press_enter_until_marker(
            stream, args.log, "SHINU_DISPLAY_FAULT_RELEASE_SENT", args.timeout
        )
        wait_for_log(args.log, ("SHINU_DISPLAY_FAULT_STAGE_RESTORED",), args.timeout)
        fault_restored_path = args.log.parent / "display-fault-restored.ppm"
        wait_for_screen_pixel(
            stream, fault_restored_path, width - 16, height - 16,
            (11, 16, 30), min(args.timeout, 15.0),
        )
        wait_for_log(args.log, ("SHINU_DISPLAY_QUOTAS_OK",), args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test virtio-io-stress")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_VIRTIO_IRQ_TIMER_IO_STRESS_OK",), args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test pipe-epipe-producer | test pipe-early-consumer")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_PIPE_EPIPE_OK", "SHINU_PIPE_EARLY_CLOSE_OK"), args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test pipe-producer | test pipe-copy | test pipe-consumer")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "SHINU_PIPELINE_CONSUMER_OK", 1, args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test pipe-producer | test pipe-copy | test pipe-copy | test pipe-consumer")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "SHINU_PIPELINE_CONSUMER_OK", 2, args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)


        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test pipe-exit-23 | test pipe-exit-0")
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: pipeline stage 1 exited with status 23",), args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)

        status_count = args.log.read_text(errors="replace").count("exit status: 23")
        type_text(stream, "test pipe-exit-0 | test pipe-exit-23")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "exit status: 23", status_count + 1, args.timeout)

        type_text(stream, "test pipe-producer | missing")
        press_key(stream, "ret")
        wait_for_serial_occurrences(args.log, "sh: pipeline spawn failed (errno -2)", 1, args.timeout)
        recovered_prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        type_text(stream, "echo pipeline-recovered")
        press_key(stream, "ret")
        wait_for_log(args.log, ("pipeline-recovered",), args.timeout)
        wait_for_occurrences(args.log, "shinu$ ", recovered_prompt_count + 1, args.timeout)

        pipeline_spawn_failures = normalize_serial_diagnostics(
            args.log.read_text(errors="replace")
        ).count("sh: pipeline spawn failed (errno -2)")
        prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        type_text(stream, "test pipe-stdin-line | missing")
        press_key(stream, "ret")
        wait_for_serial_occurrences(
            args.log,
            "sh: pipeline spawn failed (errno -2)",
            pipeline_spawn_failures + 1,
            args.timeout,
        )
        wait_for_occurrences(args.log, "shinu$ ", prompt_count + 1, args.timeout)

        # Capture the TTY baseline before launching the pipeline: its first
        # stage may acquire the canonical reader before the parent emits the
        # pipeline-ready marker, so taking the baseline afterward loses the
        # event and waits forever.
        tty_reader_ready_count = args.log.read_text(errors="replace").count(
            "SHINU_TTY_READER_READY"
        )
        pipeline_ready_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_PIPELINE_STDIN_READY"
        )
        type_text(stream, "test pipe-stdin-line | test pipe-copy")
        press_key(stream, "ret")
        wait_for_new_occurrence(
            args.log,
            "SHINU_DESK03_PIPELINE_STDIN_READY",
            pipeline_ready_count,
            args.timeout,
        )
        wait_for_new_occurrence(
            args.log, "SHINU_TTY_READER_READY", tty_reader_ready_count, args.timeout
        )
        tty_enter_count = args.log.read_text(errors="replace").count(
            "SHINU_TTY_ENTER_EVENT_RECEIVED"
        )
        type_text(stream, "desk03_pipeline_stdin_ok")
        press_enter_until_tty_receives(
            stream, args.log, tty_enter_count + 1, args.timeout
        )
        wait_for_log(args.log, ("SHINU_DESK03_PIPELINE_STDIN_OK",), args.timeout)

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        type_text(stream, "test process-abi-selftest")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_PROCESS_ABI_SELFTEST_OK",), args.timeout)
        wait_for_occurrences(args.log, "exit status: 0", status_count + 1, args.timeout)
        wait_for_occurrences(args.log, "shinu$ ", prompt_count + 1, args.timeout)
        type_text(stream, "wait 0")
        press_key(stream, "ret")
        wait_for_log(args.log, ("Usage: wait [PID] (PID must be a positive decimal integer)",), args.timeout)
        type_text(stream, "kill 0")
        press_key(stream, "ret")
        wait_for_log(args.log, ("Usage: kill PID (PID must be a positive decimal integer)",), args.timeout)
        type_text(stream, "wait 18446744073709551616")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "Usage: wait [PID] (PID must be a positive decimal integer)", 2, args.timeout)
        type_text(stream, "wait abc")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "Usage: wait [PID] (PID must be a positive decimal integer)", 3, args.timeout)
        wait_usage_count = args.log.read_text(errors="replace").count("Usage: wait [PID]")
        type_text(stream, "wait 1 extra")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "Usage: wait [PID]", wait_usage_count + 1, args.timeout)
        type_text(stream, "kill abc")
        press_key(stream, "ret")
        wait_for_log(args.log, ("Usage: kill PID (PID must be a positive decimal integer)",), args.timeout)
        type_text(stream, "kill 18446744073709551616")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "Usage: kill PID (PID must be a positive decimal integer)", 2, args.timeout)
        kill_usage_count = args.log.read_text(errors="replace").count("Usage: kill PID")
        type_text(stream, "kill 1 extra")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "Usage: kill PID", kill_usage_count + 1, args.timeout)

        type_text(stream, "echo 'quoted&value'")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "quoted&value", 1, args.timeout)
        type_text(stream, "&")
        press_key(stream, "ret")
        wait_for_log(args.log, ("empty background command",), args.timeout)
        type_text(stream, "test quick &&")
        press_key(stream, "ret")
        wait_for_log(args.log, ("use a single trailing '&' for background execution",), args.timeout)
        type_text(stream, "echo forbidden &")
        press_key(stream, "ret")
        wait_for_log(args.log, ("built-ins cannot run in the background",), args.timeout)
        type_text(stream, "test pipe-producer | test pipe-consumer &")
        press_key(stream, "ret")
        wait_for_log(args.log, ("background pipelines are not supported",), args.timeout)

        type_text(stream, "echo 'quoted|value'")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "quoted|value", 2, args.timeout)
        type_text(stream, "echo trailing |")
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: empty pipeline command",), args.timeout)
        spawn_failure_count = args.log.read_text(errors="replace").count("sh: spawn failed")
        excessive_arguments = "missing " + " ".join(f"arg{index}" for index in range(20))
        type_text(stream, excessive_arguments)
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: too many arguments",), args.timeout)
        if args.log.read_text(errors="replace").count("sh: spawn failed") != spawn_failure_count:
            raise RuntimeError("excessive arguments unexpectedly attempted a process launch")

        type_text(stream, "sysinfo")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            (f"Shinu OS v{kernel_package_version()} | x86-64", "PID: ", "online CPUs: "),
            args.timeout,
        )

        type_text(stream, "cd /missing-directory")
        press_key(stream, "ret")
        type_text(stream, "status")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "last status: -1", 1, args.timeout)
        type_text(stream, "pwd extra")
        press_key(stream, "ret")
        wait_for_log(args.log, ("Usage: pwd",), args.timeout)
        type_text(stream, "status")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "last status: -1", 2, args.timeout)

        history_count = args.log.read_text(errors="replace").count("history-first")
        type_text(stream, "echo history-first")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "history-first", history_count + 2, args.timeout)
        press_key(stream, "up")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "history-first", history_count + 4, args.timeout)

        type_text(stream, "echo draft")
        press_key(stream, "up")
        press_key(stream, "down")
        type_text(stream, "-restored")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "draft-restored", 2, args.timeout)

        wrapped_output = "wrapped-history-" * 10
        wrapped_count = args.log.read_text(errors="replace").count(wrapped_output)
        type_text(stream, "echo " + wrapped_output)
        press_key(stream, "ret")
        wait_for_occurrences(args.log, wrapped_output, wrapped_count + 2, args.timeout)
        short_count = args.log.read_text(errors="replace").count("short-history")
        type_text(stream, "echo short-history")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "short-history", short_count + 2, args.timeout)
        long_draft = "echo draft-" + "x" * 180
        draft_count = args.log.read_text(errors="replace").count(long_draft)
        short_prompt_count = args.log.read_text(errors="replace").count("echo short-history")
        # Echo-confirm each bounded chunk so QMP cannot enqueue the entire long
        # input faster than the canonical TTY reader can consume and redraw it.
        for offset in range(0, len(long_draft), 24):
            end = min(offset + 24, len(long_draft))
            echoed_prefix = long_draft[:end]
            prefix_count = args.log.read_text(errors="replace").count(echoed_prefix)
            type_text(stream, long_draft[offset:end])
            wait_for_occurrences(args.log, echoed_prefix, prefix_count + 1, args.timeout)

        press_key(stream, "up")
        wait_for_occurrences(args.log, "echo short-history", short_prompt_count + 1, args.timeout)
        press_key(stream, "down")
        wait_for_occurrences(args.log, long_draft, draft_count + 2, args.timeout)
        press_key(stream, "up")
        wait_for_occurrences(args.log, "echo short-history", short_prompt_count + 2, args.timeout)
        press_key(stream, "up")
        wait_for_occurrences(args.log, wrapped_output, wrapped_count + 3, args.timeout)
        press_key(stream, "ret")
        wait_for_occurrences(args.log, wrapped_output, wrapped_count + 4, args.timeout)

        type_text(stream, "clear")
        press_key(stream, "ret")
        type_text(stream, "echo clear-recovered")
        press_key(stream, "ret")
        wait_for_log(args.log, ("clear-recovered",), args.timeout)

        type_text(stream, "test temp-discard-selftest")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_TEMP_DISCARD_OK", "exit status: 0"), args.timeout)

        type_text(stream, "test temp-descriptor-capacity")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_TEMP_DESCRIPTOR_CAPACITY_OK", "exit status: 0"), args.timeout)
        type_text(stream, "test publication-preconditions")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_PUBLICATION_PRECONDITIONS_OK", "exit status: 0"), args.timeout)

        type_text(stream, "test temp-capacity-child")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_TEMP_CAPACITY_FULL_OK", "exit status: 0"), args.timeout)
        type_text(stream, "test temp-capacity-probe")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_TEMP_CAPACITY_CLEANUP_OK", "exit status: 0"), args.timeout)

        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test temp-owner &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        temp_owner_pid = last_background_pid(args.log)
        wait_for_log(args.log, ("SHINU_TEMP_OWNER_READY",), args.timeout)
        type_text(stream, "test temp-probe")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_TEMP_OTHER_PROCESS_DENIED", "exit status: 0"), args.timeout)
        type_text(stream, f"kill {temp_owner_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"termination requested for PID {temp_owner_pid}",), args.timeout)
        type_text(stream, f"wait {temp_owner_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"PID {temp_owner_pid} exit status:",), args.timeout)
        type_text(stream, "test temp-cleanup-probe")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_TEMP_CLEANUP_OK", "exit status: 0"), args.timeout)

        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test permanent-file-owner &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        permanent_owner_pid = last_background_pid(args.log)
        wait_for_log(args.log, ("SHINU_PERMANENT_OWNER_READY",), args.timeout)
        type_text(stream, f"kill {permanent_owner_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"termination requested for PID {permanent_owner_pid}",), args.timeout)
        type_text(stream, f"wait {permanent_owner_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"PID {permanent_owner_pid} exit status:",), args.timeout)
        type_text(stream, "test permanent-file-probe")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_PERMANENT_FILE_SURVIVED_OK", "exit status: 0"), args.timeout)

        type_text(stream, "test editor-newline-fixture")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_EDITOR_NEWLINE_FIXTURE_OK", "exit status: 0"), args.timeout)
        editor_prompt_count = args.log.read_text(errors="replace").count("edit> ")
        type_text(stream, "edit /.shinu-editor-newline.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 1, args.timeout)
        type_text(stream, "print 999")
        press_key(stream, "ret")
        wait_for_log(args.log, ("edit: invalid line range (errno 22)",), args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 2, args.timeout)
        type_text(stream, "insert 0 invalid")
        press_key(stream, "ret")
        wait_for_log(args.log, ("edit: insert failed (errno 22)",), args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 3, args.timeout)
        type_text(stream, "delete 0")
        press_key(stream, "ret")
        wait_for_log(args.log, ("edit: delete failed (errno 22)",), args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 4, args.timeout)
        type_text(stream, "unknown-command")
        press_key(stream, "ret")
        wait_for_log(args.log, ("edit: unknown command; type help",), args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 5, args.timeout)
        type_text(stream, "append third")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 6, args.timeout)
        save_count = args.log.read_text(errors="replace").count("edit: saved")
        type_text(stream, "save")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit: saved", save_count + 1, args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 7, args.timeout)
        type_text(stream, "quit")
        press_key(stream, "ret")
        type_text(stream, "test editor-newline-verify")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_EDITOR_NEWLINE_PRESERVED_OK", "exit status: 0"), args.timeout)

        shell_prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        type_text(stream, "test editor-oversized-fixture")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_EDITOR_OVERSIZED_FIXTURE_OK", "exit status: 0"), args.timeout)
        wait_for_occurrences(args.log, "shinu$ ", shell_prompt_count + 1, args.timeout)
        type_text(stream, "edit /.shinu-editor-oversized")
        press_key(stream, "ret")
        wait_for_log(args.log, ("edit: cannot load file (errno 27)", "exit status: 1"), args.timeout)
        type_text(stream, "test editor-oversized-verify")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_EDITOR_OVERSIZED_PRESERVED_OK", "exit status: 0"), args.timeout)

        editor_artifact_count = (
            args.log.read_text(errors="replace").count(".shinu-tmp-")
            + args.log.read_text(errors="replace").count(".shinu-backup-")
        )
        editor_prompt_count = args.log.read_text(errors="replace").count("edit> ")
        type_text(stream, "edit /editor-test.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 1, args.timeout)
        type_text(stream, "append editor-version-one")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 2, args.timeout)
        save_count = args.log.read_text(errors="replace").count("edit: saved")
        type_text(stream, "save")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit: saved", save_count + 1, args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 3, args.timeout)
        type_text(stream, "quit")
        press_key(stream, "ret")
        editor_one_count = args.log.read_text(errors="replace").count("editor-version-one")
        type_text(stream, "cat /editor-test.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "editor-version-one", editor_one_count + 1, args.timeout)

        editor_prompt_count = args.log.read_text(errors="replace").count("edit> ")
        type_text(stream, "edit /editor-test.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 1, args.timeout)
        type_text(stream, "insert 1 editor-prefix")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 2, args.timeout)
        type_text(stream, "print 1 2")
        press_key(stream, "ret")
        wait_for_log(args.log, ("1: editor-prefix", "2: editor-version-one"), args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 3, args.timeout)
        type_text(stream, "delete 2")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 4, args.timeout)
        type_text(stream, "delete 1")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 5, args.timeout)
        type_text(stream, "append editor-version-two")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 6, args.timeout)
        save_count = args.log.read_text(errors="replace").count("edit: saved")
        type_text(stream, "save")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit: saved", save_count + 1, args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 7, args.timeout)
        type_text(stream, "quit")
        press_key(stream, "ret")
        old_content_count = args.log.read_text(errors="replace").count("editor-version-one")
        new_content_count = args.log.read_text(errors="replace").count("editor-version-two")
        type_text(stream, "cat /editor-test.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "editor-version-two", new_content_count + 1, args.timeout)
        if args.log.read_text(errors="replace").count("editor-version-one") != old_content_count:
            raise RuntimeError("editor replacement left the old file contents in the target")

        editor_prompt_count = args.log.read_text(errors="replace").count("edit> ")
        type_text(stream, "edit /editor-quit-test.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 1, args.timeout)
        type_text(stream, "append unsaved-marker")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 2, args.timeout)
        type_text(stream, "quit")
        press_key(stream, "ret")
        wait_for_log(args.log, ("edit: unsaved changes; use save or quit!",), args.timeout)
        wait_for_occurrences(args.log, "edit> ", editor_prompt_count + 3, args.timeout)
        type_text(stream, "quit!")
        press_key(stream, "ret")
        type_text(stream, "cat /editor-quit-test.txt")
        press_key(stream, "ret")
        wait_for_log(args.log, ("cat: unable to open file (errno -2)",), args.timeout)

        listing_count = args.log.read_text(errors="replace").count("editor-publication-listing-done")
        type_text(stream, "ls /")
        press_key(stream, "ret")
        type_text(stream, "echo editor-publication-listing-done")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "editor-publication-listing-done", listing_count + 1, args.timeout)
        current_artifact_count = (
            args.log.read_text(errors="replace").count(".shinu-tmp-")
            + args.log.read_text(errors="replace").count(".shinu-backup-")
        )
        if current_artifact_count != editor_artifact_count:
            raise RuntimeError("editor left a staged or backup file after successful publication")

        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test background-quick &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        wait_for_log(args.log, ("SHINU_BACKGROUND_QUICK_OK", "SHINU_BACKGROUND_STDERR_OK"), args.timeout)
        quick_pid = last_background_pid(args.log)
        type_text(stream, "jobs")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"PID {quick_pid}  Exited", "exit=37"), args.timeout)
        type_text(stream, f"kill {quick_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"termination requested for PID {quick_pid}",), args.timeout)
        type_text(stream, f"wait {quick_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"PID {quick_pid} exit status: 37",), args.timeout)
        type_text(stream, f"wait {quick_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, ("wait failed (errno -10)",), args.timeout)

        extra_pids = []
        for _ in range(2):
            background_count = args.log.read_text(errors="replace").count("background PID:")
            type_text(stream, "test background-quick &")
            press_key(stream, "ret")
            wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
            extra_pids.append(last_background_pid(args.log))
        for extra_pid in extra_pids:
            type_text(stream, f"wait {extra_pid}")
            press_key(stream, "ret")
            wait_for_log(
                args.log,
                (f"PID {extra_pid} exit status: 37",),
                args.timeout,
            )

        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test background-stdin &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        stdin_pid = last_background_pid(args.log)
        wait_for_log(args.log, ("SHINU_BACKGROUND_STDIN_EOF_OK",), args.timeout)
        type_text(stream, f"wait {stdin_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"PID {stdin_pid} exit status: 0",), args.timeout)

        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test background-spin &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        spin_pid = last_background_pid(args.log)
        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test background-spin &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        second_spin_pid = last_background_pid(args.log)
        type_text(stream, "jobs")
        press_key(stream, "ret")
        wait_for_log(args.log, (f"PID {spin_pid}", f"PID {second_spin_pid}"), args.timeout)
        for process_id in (spin_pid, second_spin_pid):
            for _ in range(2):
                count = args.log.read_text(errors="replace").count(
                    f"termination requested for PID {process_id}"
                )
                type_text(stream, f"kill {process_id}")
                press_key(stream, "ret")
                wait_for_occurrences(
                    args.log,
                    f"termination requested for PID {process_id}",
                    count + 1,
                    args.timeout,
                )
        for process_id in (spin_pid, second_spin_pid):
            type_text(stream, f"wait {process_id}")
            press_key(stream, "ret")
            wait_for_log(args.log, (f"PID {process_id} exit status: -125",), args.timeout)

        type_text(stream, "test cancel-selftest")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            (
                "SHINU_PROCESS_CANCELLATION_SELFTEST_OK",
                "SHINU_PROCESS_EXIT_KILL_RACE_OK",
                "SHINU_TTY_CANCELLED_READER_REACQUIRE_OK",
                "exit status: 0",
            ),
            args.timeout,
        )
        if args.cpus > 1:
            wait_for_log(args.log, ("SHINU_PROCESS_REMOTE_CANCELLATION_OK",), args.timeout)

        type_text(stream, "echo 'unmatched")
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: unmatched quote",), args.timeout)

        type_text(stream, "cd /bin")
        press_key(stream, "ret")
        type_text(stream, "rmdir .")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            ("rmdir: operation failed for . (errno -16)", "Blocking references:", "process CWD"),
            args.timeout,
        )

        type_text(stream, "mkdir .shinu-shell")
        press_key(stream, "ret")
        type_text(stream, "touch .shinu-shell/file.txt")
        press_key(stream, "ret")
        type_text(stream, "write .shinu-shell/file.txt 'hello world'")
        press_key(stream, "ret")
        type_text(stream, "append .shinu-shell/file.txt ' again'")
        press_key(stream, "ret")
        type_text(stream, "cat .shinu-shell/file.txt")
        press_key(stream, "ret")
        wait_for_log(args.log, ("hello world again",), args.timeout)

        type_text(stream, "truncate .shinu-shell/file.txt 5")
        press_key(stream, "ret")
        before_truncated_cat = args.log.read_text(errors="replace").count("hello")
        type_text(stream, "cat .shinu-shell/file.txt")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "hello", before_truncated_cat + 1, args.timeout)

        type_text(stream, "cp .shinu-shell/file.txt .shinu-shell/copy.txt")
        press_key(stream, "ret")
        wait_for_log(args.log, ("copied 5 bytes",), args.timeout)
        type_text(stream, "mv .shinu-shell/copy.txt .shinu-shell/moved.txt")
        press_key(stream, "ret")
        type_text(stream, "ls .shinu-shell")
        press_key(stream, "ret")
        wait_for_log(args.log, ("file.txt (5 bytes)", "moved.txt (5 bytes)"), args.timeout)

        type_text(stream, "rm .shinu-shell/file.txt")
        press_key(stream, "ret")
        type_text(stream, "rm .shinu-shell/moved.txt")
        press_key(stream, "ret")
        type_text(stream, "rmdir .shinu-shell")
        press_key(stream, "ret")
        type_text(stream, "ls .shinu-shell")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "ls: unable to open directory (errno -2)", 2, args.timeout)
        type_text(stream, "cd /")
        press_key(stream, "ret")

        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test background-spin &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        pending_pid = last_background_pid(args.log)
        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test background-spin &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, args.timeout)
        orphan_pid = last_background_pid(args.log)
        # Reap both temporary background jobs before opening the desktop. The
        # graphical session needs several process slots of its own; keep the
        # detached-process lifecycle assertion for after the desktop exits.
        for process_id in (pending_pid, orphan_pid):
            type_text(stream, f"kill {process_id}")
            press_key(stream, "ret")
            wait_for_log(
                args.log,
                (f"termination requested for PID {process_id}",),
                args.timeout,
            )
            type_text(stream, f"wait {process_id}")
            press_key(stream, "ret")
            wait_for_log(
                args.log,
                (f"PID {process_id} exit status:",),
                args.timeout,
            )

        shell_prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        console_tty_selftest_count = args.log.read_text(errors="replace").count(
            "SHINU_IPC_TTY_WAITER_READY"
        )
        interactive_timeout = min(args.timeout, 30.0)
        # Interactive acknowledgements should be prompt; keep failed GUI checks
        # from consuming the full boot timeout on every diagnostic iteration.
        type_text(stream, "desktop")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            (
                "SHINU_DESK03_POINTER_BASELINE_X=",
                "SHINU_DESK03_POINTER_BASELINE_Y=",
                "SHINU_DESK03_SERVER_READY",
                "SHINU_DESK03_WINDOW_READY",
                "SHINU_DESK03_TERMINAL_READY",
                "SHINU_DESK03_SECOND_APP_READY",
                "SHINU_DESK03_DISPLAY_CAPABILITY_DENIED_OK",
                "SHINU_DESK03_WAIT_ANY_OK",
                "SHINU_DESK03_SHELL_PIPE_OK",
                "SHINU_DESK03_FRAME_ACK_OK",
                "SHINU_DESK03_TERMINAL_FOCUS_OK",
            ),
            interactive_timeout,
        )
        current_tty_selftest_count = args.log.read_text(errors="replace").count(
            "SHINU_IPC_TTY_WAITER_READY"
        )
        if current_tty_selftest_count != console_tty_selftest_count:
            raise RuntimeError(
                "graphical terminal shell ran the console-only IPC/TTY self-test"
            )
        initial_screen = args.log.with_name("desk03-initial.ppm")
        screen_width, screen_height = capture_screen(stream, initial_screen)
        if screen_width < 920 or screen_height < 620:
            raise RuntimeError(f"DESK-03 graphical session requires at least 920x620, got {screen_width}x{screen_height}")
        # The demo requests y=560; sample ten pixels into its title bar after
        # clamping the complete decorated window to the active GOP height. The
        # terminal's dark client canvas is #101113 (the window-frame surface
        # color #1C1E22 is not used for client pixels).
        demo_top = min(560, screen_height - 200 - 22)
        stacking_sample_y = demo_top + 10
        assert_screen_pixel(initial_screen, 200, 80, (230, 181, 102))
        assert_screen_pixel(initial_screen, 700, stacking_sample_y, (16, 17, 19))
        assert_screen_pixel(initial_screen, 24, 24, (255, 255, 255))

        press_keys(stream, ["alt", "tab"])
        wait_for_log(args.log, ("SHINU_DESK03_TAB_KEY_RECEIVED",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_DEMO_FOCUS_SELECTED",), interactive_timeout)
        wait_for_occurrences(args.log, "SHINU_DESK03_DEMO_FOCUS_OK", 1, interactive_timeout)
        demo_focused_screen = args.log.with_name("desk03-demo-focused.ppm")
        capture_screen(stream, demo_focused_screen)
        assert_screen_pixel(demo_focused_screen, 200, 80, (28, 30, 34))
        assert_screen_pixel(demo_focused_screen, 700, stacking_sample_y, (230, 181, 102))

        terminal_focus_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_TERMINAL_FOCUS_OK"
        )
        press_keys(stream, ["alt", "tab"])
        wait_for_occurrences(
            args.log, "SHINU_DESK03_TERMINAL_FOCUS_OK", terminal_focus_count + 1, interactive_timeout
        )
        terminal_focused_screen = args.log.with_name("desk03-terminal-focused.ppm")
        capture_screen(stream, terminal_focused_screen)
        assert_screen_pixel(terminal_focused_screen, 200, 80, (230, 181, 102))
        assert_screen_pixel(terminal_focused_screen, 700, stacking_sample_y, (16, 17, 19))
        type_text(stream, "test 'hello world' 42")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_EXTERNAL_COMMAND_INPUT_ROUTING_OK",), interactive_timeout)
        type_text(stream, "test pipe-stdin-line | test pipe-copy")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_PIPELINE_STDIN_READY_ROUTING_OK",), interactive_timeout)
        type_text(stream, "desk03_pipeline_stdin_ok")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_PIPELINE_STDIN_ROUTING_OK",), interactive_timeout)

        # Select the PS/2 device explicitly. In headless QEMU, the current
        # pointer can otherwise be an absolute tablet; relative QMP events
        # then never reach Shinu's PS/2 mouse IRQ path.
        select_ps2_mouse(stream)

        # QMP "rel" events are deltas, not absolute screen coordinates. The guest's
        # PS/2 decoder normalizes vertical motion to screen-space Y, so this
        # delta uses the same sign as the requested framebuffer coordinate.
        # Start from the kernel-reported pointer snapshot rather than assuming
        # a particular device-selection or display-initialization history. Split motion
        # into signed 8-bit-safe packets so the emulated PS/2 device cannot
        # report axis overflow and discard a packet.
        pointer_log = args.log.read_text(errors="replace")
        baseline_x_match = re.search(
            r"SHINU_DESK03_POINTER_BASELINE_X=(-?\d+)", pointer_log
        )
        baseline_y_match = re.search(
            r"SHINU_DESK03_POINTER_BASELINE_Y=(-?\d+)", pointer_log
        )
        if baseline_x_match is None or baseline_y_match is None:
            raise RuntimeError("desktop did not report its initial pointer snapshot")
        pointer_x = int(baseline_x_match.group(1))
        pointer_y = int(baseline_y_match.group(1))

        def move_pointer_to(target_x: int, target_y: int) -> None:
            nonlocal pointer_x, pointer_y
            if not (0 <= target_x < screen_width and 0 <= target_y < screen_height):
                raise RuntimeError(
                    f"pointer target ({target_x}, {target_y}) is outside "
                    f"{screen_width}x{screen_height}"
                )
            delta_x = target_x - pointer_x
            raw_delta_y = target_y - pointer_y
            while delta_x != 0 or raw_delta_y != 0:
                step_x = max(-127, min(127, delta_x))
                step_y = max(-127, min(127, raw_delta_y))
                qmp_command(
                    stream,
                    "input-send-event",
                    {"events": [
                        {"type": "rel", "data": {"axis": "x", "value": step_x}},
                        {"type": "rel", "data": {"axis": "y", "value": step_y}},
                    ]},
                )
                delta_x -= step_x
                raw_delta_y -= step_y
                time.sleep(0.03)
            pointer_x = target_x
            pointer_y = target_y

        def drag_pointer_to(start_x: int, start_y: int, end_x: int, end_y: int) -> None:
            move_pointer_to(start_x, start_y)
            qmp_command(
                stream,
                "input-send-event",
                {"events": [{"type": "btn", "data": {"down": True, "button": "left"}}]},
            )
            time.sleep(0.05)
            move_pointer_to(end_x, end_y)
            time.sleep(0.05)
            qmp_command(
                stream,
                "input-send-event",
                {"events": [{"type": "btn", "data": {"down": False, "button": "left"}}]},
            )
            time.sleep(0.1)

        # Move from the initialized center to the terminal client area. Derive
        # both deltas from the actual framebuffer dimensions instead of
        # hard-coding an assumed 1024x768 geometry.
        move_pointer_to(100, 120)
        time.sleep(0.1)
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": True, "button": "right"}}]},
        )
        time.sleep(0.05)
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": False, "button": "right"}}]},
        )
        wait_for_log(args.log, ("SHINU_DESK03_RIGHT_BUTTON_FORWARDED",), interactive_timeout)
        wait_for_log(
            args.log,
            ("SHINU_DESK03_TERMINAL_RIGHT_BUTTON_RECEIVED", "SHINU_DESK03_CONTEXT_MENU_OK"),
            interactive_timeout,
        )
        context_menu_screen = args.log.with_name("desk03-context-menu.ppm")
        wait_for_screen_pixel(
            stream, context_menu_screen, 100, 140, (28, 30, 34),
            min(interactive_timeout, 5.0),
        )
        press_key(stream, "esc")
        press_keys(stream, ["shift", "alt"])
        wait_for_occurrences(args.log, "SHINU_DESK03_LAYOUT_TOGGLE_OK", 1, interactive_timeout)
        press_key(stream, "q")
        wait_for_log(args.log, ("SHINU_DESK03_RUSSIAN_LOWERCASE_OK",), interactive_timeout)
        press_key(stream, "backspace")
        press_key(stream, "caps_lock")
        press_key(stream, "q")
        wait_for_occurrences(args.log, "SHINU_DESK03_RUSSIAN_UPPERCASE_OK", 1, interactive_timeout)
        press_key(stream, "backspace")
        press_keys(stream, ["shift", "q"])
        wait_for_occurrences(args.log, "SHINU_DESK03_RUSSIAN_LOWERCASE_OK", 2, interactive_timeout)
        press_key(stream, "backspace")
        press_key(stream, "caps_lock")
        press_keys(stream, ["shift", "q"])
        wait_for_occurrences(args.log, "SHINU_DESK03_RUSSIAN_UPPERCASE_OK", 2, interactive_timeout)
        press_key(stream, "backspace")
        press_keys(stream, ["ctrl", "c"])
        wait_for_log(args.log, ("SHINU_DESK03_CTRL_C_SIGINT_SENT",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_PROMPT_INTERRUPT_OK",), interactive_timeout)
        press_keys(stream, ["ctrl", "shift", "c"])
        wait_for_log(args.log, ("SHINU_DESK03_CTRL_SHIFT_C_IGNORED",), interactive_timeout)
        time.sleep(0.1)
        press_keys(stream, ["shift", "alt"])
        wait_for_occurrences(args.log, "SHINU_DESK03_LAYOUT_TOGGLE_OK", 2, interactive_timeout)
        press_keys(stream, ["ctrl", "shift", "p"])
        wait_for_log(args.log, ("SHINU_DESK03_THEME_TOGGLE_OK",), interactive_timeout)
        time.sleep(0.1)
        light_theme_screen = args.log.with_name("desk03-light-theme.ppm")
        capture_screen(stream, light_theme_screen)
        assert_screen_pixel(light_theme_screen, 850, 520, (243, 240, 232))
        press_keys(stream, ["alt", "shift", "right"])
        wait_for_log(args.log, ("SHINU_DESK03_RESIZE_SHORTCUT_RECEIVED",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_RESIZE_REQUEST_SENT",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_RESIZE_OK",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_RESIZE_INPUT_READY",), interactive_timeout)
        # Alt+Shift+Right is also the keyboard-layout toggle chord. The resize
        # shortcut therefore leaves the terminal in Russian layout; switch
        # back to US explicitly before sending the ASCII shell input probe.
        wait_for_occurrences(args.log, "SHINU_DESK03_LAYOUT_TOGGLE_OK", 3, interactive_timeout)
        press_keys(stream, ["shift", "alt"])
        wait_for_occurrences(args.log, "SHINU_DESK03_LAYOUT_TOGGLE_OK", 4, interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_RESIZE_RECT=",), interactive_timeout)
        # Geometry is reported before composition; wait for the server's
        # post-render marker before inspecting the newly exposed framebuffer area.
        wait_for_log(args.log, ("SHINU_DESK03_RESIZE_COMPOSED",), interactive_timeout)
        resize_log = args.log.read_text(errors="replace")
        initial_rect = re.search(
            r"SHINU_DESK03_WINDOW_RECT X=(-?\d+) Y=(-?\d+) W=(\d+) H=(\d+)",
            resize_log,
        )
        resized_rect = re.search(
            r"SHINU_DESK03_RESIZE_RECT=(-?\d+),(-?\d+),(\d+),(\d+)",
            resize_log,
        )
        if initial_rect is None or resized_rect is None:
            raise RuntimeError("desktop did not report both initial and resized terminal bounds")
        initial_width = int(initial_rect.group(3))
        resize_x, resize_y, resize_width, resize_height = map(int, resized_rect.groups())
        if resize_width <= initial_width:
            raise RuntimeError(
                f"terminal resize was not committed: width {initial_width} -> {resize_width}"
            )
        resized_screen = args.log.with_name("desk03-resized.ppm")
        capture_screen(stream, resized_screen)
        assert_screen_pixel(
            resized_screen,
            resize_x + resize_width - 5,
            resize_y + 8,
            (230, 181, 102),
        )
        # Verify the full terminal input path after resizing: command bytes
        # must reach the shell pipe, the command output must return through the
        # terminal output pipe, and the prompt must be restored.
        input_pipe_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_KEYBOARD_PIPE_OK"
        )
        input_prompt_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_INPUT_PROMPT_READY"
        )
        type_text(stream, "echo desk03_input_ok")
        press_key(stream, "ret")
        wait_for_occurrences(
            args.log,
            "SHINU_DESK03_KEYBOARD_PIPE_OK",
            input_pipe_count + 1,
            interactive_timeout,
        )
        wait_for_occurrences(
            args.log,
            "SHINU_DESK03_INPUT_PROMPT_READY",
            input_prompt_count + 1,
            interactive_timeout,
        )
        type_text(stream, "missing-desk03-command")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_STDERR_PIPE_OK",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_STDERR_PIPE_PROMPT_READY",), interactive_timeout)
        # The graphical terminal's shell stdout/stderr are pipe-backed and are
        # not mirrored to the serial log. Queue the next line only after the
        # terminal confirms that the failed command has returned to its prompt.
        type_text(stream, "echo desk03_clipboard_ok")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_CLIPBOARD_SOURCE_READY",), interactive_timeout)
        wait_for_any_log(
            args.log,
            (
                "SHINU_DESK03_CLIPBOARD_TEXT_POSITION=",
                "SHINU_DESK03_CLIPBOARD_TEXT_POSITION_NOT_FOUND",
            ),
            interactive_timeout,
        )
        log_text = args.log.read_text(errors="replace")
        window_rects = [
            tuple(map(int, match))
            for match in re.findall(
                r"SHINU_DESK03_WINDOW_RECT X=(-?\d+) Y=(-?\d+) W=(\d+) H=(\d+)",
                log_text,
            )
        ]
        # The right-click at (100, 120) targets the terminal title bar. Window
        # enumeration order is not stable across SMP scheduling, so identify
        # that window by hit-testing the same known desktop coordinate.
        terminal_rect = next(
            (
                rect for rect in window_rects
                if rect[0] <= 100 < rect[0] + rect[2]
                and rect[1] <= 120 < rect[1] + rect[3] + 22
            ),
            None,
        )
        position_match = re.search(
            r"SHINU_DESK03_CLIPBOARD_TEXT_POSITION=(\d+),(\d+)",
            log_text,
        )
        if terminal_rect is None:
            raise RuntimeError("terminal window bounds were not reported at the right-click target")
        if position_match is None:
            raise RuntimeError("terminal could not locate clipboard test text in its visible rows")
        terminal_x, terminal_y, _, _ = terminal_rect
        selection_column, selection_row = map(int, position_match.groups())
        selection_start_x = terminal_x + 12 + selection_column * 6 + 1
        selection_end_x = terminal_x + 12 + (selection_column + len("desk03_clipboard_ok")) * 6 + 1
        selection_y = terminal_y + 22 + 12 + selection_row * 10 + 5
        drag_pointer_to(selection_start_x, selection_y, selection_end_x, selection_y)
        wait_for_log(args.log, ("SHINU_DESK03_SELECTION_RELEASED",), interactive_timeout)
        selection_screen = args.log.with_name("desk03-selection-highlight.ppm")
        wait_for_screen_pixel(
            stream,
            selection_screen,
            selection_start_x + 4,
            selection_y,
            (233, 215, 181),
            min(interactive_timeout, 5.0),
        )
        press_keys(stream, ["ctrl", "c"])
        wait_for_log(args.log, ("SHINU_DESK03_CTRL_C_COPY_OK", "SHINU_DESK03_CLIPBOARD_SET_OK"), interactive_timeout)
        press_key(stream, "esc")
        type_text(stream, "echo ")
        press_keys(stream, ["ctrl", "v"])
        wait_for_log(args.log, ("SHINU_DESK03_CLIPBOARD_PASTE_OK",), interactive_timeout)
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_CLIPBOARD_ROUNDTRIP_OK",), interactive_timeout)
        time.sleep(0.1)
        type_text(stream, "test sigint-wait-child")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_SIGINT_WAIT_READY",), interactive_timeout)
        press_keys(stream, ["ctrl", "c"])
        wait_for_occurrences(args.log, "SHINU_DESK03_CTRL_C_SIGINT_SENT", 2, interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_SIGINT_DELIVERY_OK",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_SIGINT_EXIT_OK",), interactive_timeout)
        type_text(stream, "echo ")
        press_keys(stream, ["shift", "alt"])
        wait_for_occurrences(args.log, "SHINU_DESK03_LAYOUT_TOGGLE_OK", 3, interactive_timeout)
        press_keys(stream, ["q", "w", "e", "r"])
        press_keys(stream, ["shift", "alt"])
        wait_for_occurrences(args.log, "SHINU_DESK03_LAYOUT_TOGGLE_OK", 4, interactive_timeout)
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_CYRILLIC_OUTPUT_OK",), interactive_timeout)
        press_keys(stream, ["ctrl", "shift", "m"])
        wait_for_log(args.log, ("SHINU_DESK03_MULTILINE_PREVIEW_OK",), interactive_timeout)
        time.sleep(0.1)
        paste_preview_screen = args.log.with_name("desk03-multiline-paste-preview.ppm")
        # The terminal emits the model-ready marker before its asynchronous
        # PRESENT is composed by the desktop server. Wait for the actual
        # framebuffer pixel rather than sampling whichever frame arrived first.
        wait_for_screen_pixel(
            stream,
            paste_preview_screen,
            100,
            510,
            (255, 252, 245),
            min(interactive_timeout, 5.0),
        )
        press_key(stream, "esc")
        wait_for_log(args.log, ("SHINU_DESK03_MULTILINE_CANCEL_OK",), interactive_timeout)

        # Re-open the same two-line clipboard payload and explicitly approve it.
        # A fresh clipboard transfer is required because the first preview's
        # cancellation consumes the pending review object.
        press_key(stream, "esc")
        type_text(stream, "echo desk03_clipboard_ok")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_CLIPBOARD_SOURCE_READY",), interactive_timeout)
        press_keys(stream, ["ctrl", "shift", "m"])
        wait_for_log(args.log, ("SHINU_DESK03_MULTILINE_PREVIEW_OK",), interactive_timeout)
        press_keys(stream, ["ctrl", "ret"])
        wait_for_log(
            args.log,
            (
                "SHINU_DESK03_MULTILINE_LINE_ONE_OK",
                "SHINU_DESK03_MULTILINE_LINE_TWO_OK",
                "SHINU_DESK03_MULTILINE_SUBMIT_PROMPT_READY",
            ),
            interactive_timeout,
        )

        # The terminal is the foreground window, so it initially covers the
        # demo title bar. Raise the demo through its exposed client area before
        # grabbing the now-visible title bar. The exposed strip remains available
        # at the bottom of the display after decorated-window clamping.
        reveal_demo_x = 760
        reveal_demo_y = screen_height - 20
        drag_start_x = 700
        drag_start_y = demo_top + 6
        # Place the moved window against the right edge. The terminal ends
        # at x=880, so its inactive title bar remains visible in the exposed
        # strip to the right instead of being hidden by the opaque terminal.
        drag_end_x = screen_width - 100
        drag_end_y = 216

        # Preserve the terminal pixel underneath the old cursor position. After
        # the drag, that region must be restored exactly, not left with a cursor
        # or stale window pixels.
        move_pointer_to(screen_width - 16, screen_height - 16)
        pointer_baseline_screen = args.log.with_name("desk03-pointer-baseline.ppm")
        capture_screen(stream, pointer_baseline_screen)
        pointer_underlay = screen_pixel(
            pointer_baseline_screen, drag_start_x, drag_start_y
        )

        demo_focus_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_DEMO_FOCUS_OK"
        )
        move_pointer_to(reveal_demo_x, reveal_demo_y)
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": True, "button": "left"}}]},
        )
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": False, "button": "left"}}]},
        )
        wait_for_occurrences(
            args.log, "SHINU_DESK03_DEMO_FOCUS_OK", demo_focus_count + 1,
            interactive_timeout,
        )
        activated_demo_screen = args.log.with_name("desk03-demo-raised-for-drag.ppm")
        wait_for_screen_pixel(
            stream,
            activated_demo_screen,
            700,
            stacking_sample_y,
            (230, 181, 102),
            min(interactive_timeout, 5.0),
        )

        # The raise exposes the complete title bar. Move to a safe point away
        # from its close control, wait until the software cursor is visible,
        # then drag the window to a new desktop position.
        move_pointer_to(drag_start_x, drag_start_y)
        drag_start_screen = args.log.with_name("desk03-drag-start.ppm")
        wait_for_screen_pixel(
            stream,
            drag_start_screen,
            drag_start_x,
            drag_start_y,
            (255, 255, 255),
            min(interactive_timeout, 5.0),
        )
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": True, "button": "left"}}]},
        )
        time.sleep(0.1)
        move_pointer_to(drag_end_x, drag_end_y)
        qmp_command(
            stream,
            "input-send-event",
            {"events": [{"type": "btn", "data": {"down": False, "button": "left"}}]},
        )

        moved_demo_screen = args.log.with_name("desk03-moved-demo.ppm")
        moved_demo_left = 440 + drag_end_x - drag_start_x
        moved_demo_top = demo_top + drag_end_y - drag_start_y
        moved_demo_sample_x = moved_demo_left + 340
        moved_demo_sample_y = moved_demo_top + 10
        wait_for_screen_pixel(
            stream,
            moved_demo_screen,
            moved_demo_sample_x,
            moved_demo_sample_y,
            (230, 181, 102),
            min(interactive_timeout, 5.0),
        )

        # The old window client area is now back to the desktop background.
        # The old cursor position is restored to the exact terminal pixel that
        # was present before the drag, while the cursor is drawn at its new site.
        assert_screen_pixel(
            moved_demo_screen, 700, screen_height - 40, (16, 17, 19)
        )
        restored_pointer_pixel = screen_pixel(
            moved_demo_screen, drag_start_x, drag_start_y
        )
        if restored_pointer_pixel != pointer_underlay:
            raise RuntimeError(
                "old cursor position was not restored: "
                f"was {pointer_underlay}, now {restored_pointer_pixel}"
            )
        assert_screen_pixel(
            moved_demo_screen, drag_end_x, drag_end_y, (255, 255, 255)
        )
        press_keys(stream, ["alt", "tab"])
        wait_for_occurrences(args.log, "SHINU_DESK03_TERMINAL_FOCUS_OK", 3, interactive_timeout)
        stacked_screen = args.log.with_name("desk03-stacked.ppm")
        wait_for_screen_pixel(
            stream, stacked_screen, moved_demo_sample_x, moved_demo_sample_y,
            (28, 30, 34), min(interactive_timeout, 5.0),
        )
        assert_screen_pixel(stacked_screen, 200, 80, (230, 181, 102))

        # Close the raised demo first. The terminal remains underneath; the
        # exact pixel sampled while the terminal was topmost must be restored
        # after the demo's old bounds and decorations are invalidated.
        terminal_underlay = screen_pixel(stacked_screen, 700, 300)
        demo_focus_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_DEMO_FOCUS_OK"
        )
        alt_f4_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_ALT_F4_CLOSE_OK"
        )
        client_exit_count = args.log.read_text(errors="replace").count(
            "SHINU_DESK03_CLIENT_EXITED"
        )
        press_keys(stream, ["alt", "tab"])
        wait_for_occurrences(
            args.log, "SHINU_DESK03_DEMO_FOCUS_OK", demo_focus_count + 1,
            interactive_timeout,
        )
        press_keys(stream, ["alt", "f4"])
        wait_for_occurrences(
            args.log, "SHINU_DESK03_ALT_F4_CLOSE_OK", alt_f4_count + 1,
            interactive_timeout,
        )
        wait_for_occurrences(
            args.log, "SHINU_DESK03_CLIENT_EXITED", client_exit_count + 1,
            interactive_timeout,
        )
        demo_closed_screen = args.log.with_name("desk03-demo-closed.ppm")
        capture_screen(stream, demo_closed_screen)
        restored_terminal_pixel = screen_pixel(demo_closed_screen, 700, 300)
        if restored_terminal_pixel != terminal_underlay:
            raise RuntimeError(
                "closing the upper demo did not restore the terminal pixel: "
                f"was {terminal_underlay}, now {restored_terminal_pixel}"
            )

        type_text(stream, "exit")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_DESK03_TERMINAL_EXITED",), interactive_timeout)
        wait_for_log(args.log, ("SHINU_DESK03_SESSION_EXIT_OK",), interactive_timeout)
        wait_for_occurrences(args.log, "shinu$ ", shell_prompt_count + 1, interactive_timeout)
        time.sleep(0.1)
        restored_screen = args.log.with_name("desk03-console-restored.ppm")
        restored_width, restored_height = capture_screen(stream, restored_screen)
        assert_screen_pixel(restored_screen, restored_width - 16, restored_height - 16, (11, 16, 30))

        # A second launch proves that the previous session released its
        # exclusive display ownership only after all session descendants exited.
        server_ready_count = args.log.read_text(errors="replace").count("SHINU_DESK03_SERVER_READY")
        terminal_ready_count = args.log.read_text(errors="replace").count("SHINU_DESK03_TERMINAL_READY")
        second_app_ready_count = args.log.read_text(errors="replace").count("SHINU_DESK03_SECOND_APP_READY")
        client_exit_count = args.log.read_text(errors="replace").count("SHINU_DESK03_CLIENT_EXITED")
        session_exit_count = args.log.read_text(errors="replace").count("SHINU_DESK03_SESSION_EXIT_OK")
        alt_f4_count = args.log.read_text(errors="replace").count("SHINU_DESK03_ALT_F4_CLOSE_OK")
        shell_prompt_count = args.log.read_text(errors="replace").count("shinu$ ")
        type_text(stream, "desktop")
        press_key(stream, "ret")
        wait_for_occurrences(
            args.log, "SHINU_DESK03_SERVER_READY", server_ready_count + 1, interactive_timeout
        )
        wait_for_occurrences(
            args.log, "SHINU_DESK03_TERMINAL_READY", terminal_ready_count + 1, interactive_timeout
        )
        wait_for_occurrences(
            args.log, "SHINU_DESK03_SECOND_APP_READY", second_app_ready_count + 1, interactive_timeout
        )
        # Alt+F4 closes the focused window, not the whole desktop session.
        # Wait for each client process to be reaped so focus has moved before
        # issuing the next close request.
        for _ in range(2):
            press_keys(stream, ["alt", "f4"])
            alt_f4_count += 1
            wait_for_occurrences(
                args.log, "SHINU_DESK03_ALT_F4_CLOSE_OK", alt_f4_count, interactive_timeout
            )
            client_exit_count += 1
            wait_for_occurrences(
                args.log, "SHINU_DESK03_CLIENT_EXITED", client_exit_count, interactive_timeout
            )
        wait_for_occurrences(
            args.log, "SHINU_DESK03_SESSION_EXIT_OK", session_exit_count + 1, interactive_timeout
        )
        wait_for_occurrences(args.log, "shinu$ ", shell_prompt_count + 1, interactive_timeout)

        # Verify detached children survive ordinary shell exit independently
        # of the desktop session, then reap the remaining child from recovery.
        background_count = args.log.read_text(errors="replace").count("background PID:")
        type_text(stream, "test background-spin &")
        press_key(stream, "ret")
        wait_for_occurrences(args.log, "background PID:", background_count + 1, interactive_timeout)
        orphan_pid = last_background_pid(args.log, interactive_timeout)
        type_text(stream, "exit")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            (
                "SHINU_USER_SHELL_EXIT_STATUS=0",
                "SHINU_IPC_WAIT_WAKEUP_OK",
                "SHINU_TTY_UNRELATED_WAKE_OK",
                "SHINU_SHELL_READY",
            ),
            interactive_timeout,
        )

        def read_recovery_tasks() -> str:
            count = args.log.read_text(errors="replace").count("SHINU_SHELL_TASKS_END")
            type_text(stream, "tasks")
            press_key(stream, "ret")
            wait_for_occurrences(args.log, "SHINU_SHELL_TASKS_END", count + 1, interactive_timeout)
            return latest_task_table(args.log)

        task_table = ""
        for _ in range(30):
            task_table = read_recovery_tasks()
            orphan_visible = f"PID {orphan_pid}" in task_table
            kernel_visible = "KERNEL" in task_table
            if orphan_visible and kernel_visible:
                break
            time.sleep(0.1)
        else:
            raise RuntimeError(
                "recovery shell task table did not converge: "
                f"orphan PID {orphan_pid} visible={orphan_visible}, "
                f"kernel tasks visible={kernel_visible}; table={task_table!r}"
            )

        type_text(stream, f"kill {orphan_pid}")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_SHELL_KILL_OK",), interactive_timeout)
        for _ in range(30):
            task_table = read_recovery_tasks()
            if f"PID {orphan_pid}" not in task_table:
                break
            time.sleep(0.1)
        else:
            raise RuntimeError("recovery shell termination did not reap the detached user process")

    final_log = args.log.read_text(errors="replace")
    if "SHINU_VFS_DIRECTORY_REGISTRY_" in final_log:
        raise RuntimeError("VFS directory registry invariant diagnostic appeared during userland exit")

    print("QEMU user shell: foreground/background process supervision, ring-3 keyboard/pointer events, focus transfer, stale-event filtering, overflow resynchronization and filesystem regressions verified")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, TimeoutError, ValueError) as error:
        print(f"user shell QEMU test failed: {error}", file=sys.stderr)
        raise SystemExit(1)
