#!/usr/bin/env python3
"""Run a command until its serial log contains every required marker."""

from __future__ import annotations

import argparse
import subprocess
import sys
import time
from pathlib import Path


def read_log(path: Path) -> str:
    try:
        return path.read_text(errors="replace")
    except FileNotFoundError:
        return ""


def stop_process(process: subprocess.Popen[bytes]) -> None:
    if process.poll() is not None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def run_until_markers(
    command: list[str], log_path: Path, markers: tuple[str, ...], timeout: float
) -> int:
    if not command:
        print("No command was supplied.", file=sys.stderr)
        return 2
    if not markers or timeout <= 0:
        print("At least one marker and a positive timeout are required.", file=sys.stderr)
        return 2

    log_path.parent.mkdir(parents=True, exist_ok=True)
    log_path.unlink(missing_ok=True)
    process = subprocess.Popen(command)
    deadline = time.monotonic() + timeout
    try:
        while True:
            return_code = process.poll()
            output = read_log(log_path)
            missing = tuple(marker for marker in markers if marker not in output)

            if return_code is not None:
                print(
                    f"Process exited with status {return_code} before all markers appeared; "
                    f"missing: {missing!r}. Log tail:\n{output[-4000:]}",
                    file=sys.stderr,
                )
                return 1

            if not missing:
                stop_process(process)
                print(f"Observed all {len(markers)} required markers in {log_path}.")
                return 0

            remaining = deadline - time.monotonic()
            if remaining <= 0:
                print(
                    f"Timed out after {timeout:g}s waiting for {missing!r} in {log_path}; "
                    f"log tail:\n{output[-4000:]}",
                    file=sys.stderr,
                )
                return 1
            time.sleep(min(0.05, remaining))
    finally:
        stop_process(process)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--log", required=True, type=Path)
    parser.add_argument("--timeout", required=True, type=float)
    parser.add_argument("--marker", action="append", required=True)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    return run_until_markers(command, args.log, tuple(args.marker), args.timeout)


if __name__ == "__main__":
    raise SystemExit(main())
