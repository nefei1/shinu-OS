#!/usr/bin/env python3
"""Exercise the ring-3 shell through QEMU's QMP keyboard interface."""

from __future__ import annotations

import argparse
import json
import socket
import sys
import time
from pathlib import Path


def wait_for_log(path: Path, markers: tuple[str, ...], timeout: float) -> str:
    deadline = time.monotonic() + timeout
    last = ""
    while time.monotonic() < deadline:
        try:
            last = path.read_text(errors="replace")
        except FileNotFoundError:
            pass
        if all(marker in last for marker in markers):
            return last
        time.sleep(0.1)
    raise TimeoutError(f"serial log did not contain {markers!r}; last output:\n{last}")



def wait_for_occurrences(path: Path, marker: str, count: int, timeout: float) -> str:
    deadline = time.monotonic() + timeout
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
        f"last output:\\n{last}"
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


def press_key(stream, key: str) -> None:
    qmp_command(
        stream,
        "send-key",
        {"keys": [{"type": "qcode", "data": key}], "hold-time": 80},
    )


def type_text(stream, text: str) -> None:
    mapping = {" ": "spc", "/": "slash", ".": "dot", "-": "minus", "'": "apostrophe"}
    for character in text:
        if character == "|":
            qmp_command(
                stream,
                "send-key",
                {"keys": [{"type": "qcode", "data": "shift"}, {"type": "qcode", "data": "backslash"}], "hold-time": 80},
            )
            continue
        key = mapping.get(character, character)
        press_key(stream, key)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--qmp", required=True, type=Path)
    parser.add_argument("--log", required=True, type=Path)
    parser.add_argument("--timeout", type=float, default=60.0)
    parser.add_argument("--tlb-timeout-test", action="store_true")
    args = parser.parse_args()

    deadline = time.monotonic() + args.timeout
    connection = None
    while time.monotonic() < deadline:
        try:
            connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            connection.settimeout(2.0)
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
        greeting = json.loads(stream.readline())
        if "QMP" not in greeting:
            raise RuntimeError(f"unexpected QMP greeting: {greeting}")
        qmp_command(stream, "qmp_capabilities")

        wait_for_occurrences(args.log, "SHINU_IPC_TTY_RELEASE", 1, args.timeout)
        type_text(stream, "x")
        press_key(stream, "ret")

        wait_for_log(
            args.log,
            (
                "SHINU_USERLAND_CHILD_ARGS_OK",
                "SHINU_IPC_SELFTEST_OK",
                "SHINU_IPC_SELFTEST_OK",
                "SHINU_SHM_SELFTEST_OK",
                "SHINU_USER_MAPPING_SELFTEST_OK",
                "SHINU_USER_HEAP_SELFTEST_OK",
                "SHINU_CWD_PROCESS_RELATIVE_OK",
                "SHINU_CWD_PROCESS_RELATIVE_OK",
                "SHINU_CWD_INVALID_USER_POINTERS_OK",
                "SHINU_FILESYSTEM_INVALID_POINTERS_OK",
                "SHINU_OPEN_HANDLE_SELFTEST_OK",
                "SHINU_FILESYSTEM_MUTATION_SELFTEST_OK",
                "SHINU_USERLAND_SELFTEST_OK",
                "SHINU_USER_SHELL_READY",
            ),
            args.timeout,
        )
        wait_for_log(args.log, ("shinu$ ",), args.timeout)
        # Let the shell park in TTY input wait before injecting the first key.
        time.sleep(0.1)

        if args.tlb_timeout_test:
            type_text(stream, "test tlb-timeout-selftest")
            press_key(stream, "ret")
            wait_for_log(args.log, ("SHINU_SMP_TLB_ACK_TIMEOUT_QUARANTINE_OK", "exit status: 0"), args.timeout)
            return 0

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
            ("SH.ELF (", "LIST-38.TXT (1 bytes)", "LIST-39.TXT (1 bytes)", "BOUNDARY.TXT (1 bytes)", "Long-directory-entry-crossing-vfat-slots.txt", "résumé-資料.txt"),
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

        type_text(stream, "missing")
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: spawn failed (errno -2)",), args.timeout)

        type_text(stream, "bad")
        press_key(stream, "ret")
        wait_for_log(args.log, ("sh: spawn failed (errno -8)",), args.timeout)

        type_text(stream, "capacity")
        press_key(stream, "ret")
        wait_for_log(
            args.log,
            ("SHINU_USERLAND_CAPACITY_LIMIT_OK", "exit status: 0"),
            args.timeout,
        )

        status_count = args.log.read_text(errors="replace").count("exit status: 0")
        type_text(stream, "test pipe-resource-selftest")
        press_key(stream, "ret")
        wait_for_log(args.log, ("SHINU_PIPE_RESOURCE_SELFTEST_OK",), args.timeout)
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
            args.timeout,
        )

    final_log = args.log.read_text(errors="replace")
    if "SHINU_VFS_DIRECTORY_REGISTRY_" in final_log:
        raise RuntimeError("VFS directory registry invariant diagnostic appeared during userland exit")

    print("QEMU user shell: startup, filesystem syscall EFAULT handling, open-handle/CWD protection, lsof diagnostics, mkdir/touch/write/append/truncate/cat/cp/mv/ls/rm/rmdir, process CWD, spawn/wait, VFAT/UTF-8 listing, error recovery, exit and fallback verified")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (OSError, RuntimeError, TimeoutError, ValueError) as error:
        print(f"user shell QEMU test failed: {error}", file=sys.stderr)
        raise SystemExit(1)
