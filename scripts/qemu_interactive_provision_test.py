#!/usr/bin/env python3
"""Exercise normal interactive JFS provisioning, cancellation, and reboot in QEMU."""

from __future__ import annotations

import argparse
import hashlib
import json
import socket
import struct
import subprocess
import tempfile
import time
from pathlib import Path

import qemu_disk

SECTOR_SIZE = 512
JFS_TYPE = bytes.fromhex("8053279dad40324a9a2f53484a465331")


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
    raise TimeoutError(f"serial log missing {markers!r}; last output:\n{last}")


def wait_for_log_occurrences(
    path: Path, markers: tuple[str, ...], previous_counts: dict[str, int], timeout: float
) -> str:
    deadline = time.monotonic() + timeout
    last = ""
    while time.monotonic() < deadline:
        try:
            last = path.read_text(errors="replace")
        except FileNotFoundError:
            pass
        if all(last.count(marker) > previous_counts[marker] for marker in markers):
            return last
        time.sleep(0.1)
    raise TimeoutError(
        f"serial log did not emit new occurrences of {markers!r}; last output:\n{last}"
    )


def connect_qmp(path: Path, process: subprocess.Popen, debug: Path, timeout: float):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process.poll() is not None:
            details = debug.read_text(errors="replace") if debug.exists() else ""
            raise RuntimeError(
                f"QEMU exited before exposing QMP (status {process.returncode}):\\n{details}"
            )
        connection = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        connection.settimeout(3)
        try:
            connection.connect(str(path))
            stream = connection.makefile("rwb", buffering=0)
            greeting = json.loads(stream.readline())
            if "QMP" not in greeting:
                raise RuntimeError(f"unexpected QMP greeting: {greeting}")
            command(stream, "qmp_capabilities")
            return connection, stream
        except OSError:
            connection.close()
            time.sleep(0.1)
    details = debug.read_text(errors="replace") if debug.exists() else ""
    raise TimeoutError(f"QMP socket did not become available: {path}\\nQEMU stderr:\\n{details}")


def command(stream, name: str, arguments: dict | None = None) -> dict:
    payload = {"execute": name}
    if arguments is not None:
        payload["arguments"] = arguments
    stream.write((json.dumps(payload) + "\r\n").encode())
    while True:
        response = json.loads(stream.readline())
        if "return" in response:
            return response
        if "error" in response:
            raise RuntimeError(f"QMP {name} failed: {response['error']}")


def press_key(stream, key: str) -> None:
    command(stream, "send-key", {
        "keys": [{"type": "qcode", "data": key}],
        "hold-time": 80,
    })


def type_text(stream, value: str) -> None:
    keycodes = {" ": "spc", "/": "slash", ".": "dot", "-": "minus"}
    shifted_keys = {"_": "minus", "!": "1", "&": "7", "|": "backslash"}
    for character in value:
        shifted_key = shifted_keys.get(character)
        if shifted_key is not None:
            command(stream, "send-key", {
                "keys": [
                    {"type": "qcode", "data": "shift"},
                    {"type": "qcode", "data": shifted_key},
                ],
                "hold-time": 80,
            })
        else:
            press_key(stream, keycodes.get(character, character))
        time.sleep(0.025)


def qemu_command(qemu: str, iso: Path, image: Path, qmp: Path, log: Path, cpus: int) -> list[str]:
    return [
        qemu, "-machine", "q35", "-smp", str(cpus), "-m", "512M",
        "-drive", f"id=shinu-disk,file={image},if=none,format=raw",
        "-device", "pcie-root-port,id=rp1,bus=pcie.0,port=0x10,chassis=1,slot=5,addr=0x5",
        "-device", "pcie-pci-bridge,id=pcie_pci,bus=pcie.0,addr=0x3",
        "-device", "pci-bridge,id=pci.1,bus=pcie_pci,chassis_nr=2,addr=0x1",
        "-device", "virtio-blk-pci,drive=shinu-disk,bus=pci.1,addr=0x0,disable-legacy=on",
        "-cdrom", str(iso), "-boot", "order=d",
        "-serial", f"file:{log}",
        "-qmp", f"unix:{qmp},server=on,wait=off",
        "-monitor", "none", "-display", "none",
        "-no-reboot", "-no-shutdown",
    ]


def run_qemu(qemu: str, iso: Path, image: Path, directory: Path, name: str,
             steps: tuple[tuple[tuple[str, ...], str, tuple[str, ...]], ...],
             final_markers: tuple[str, ...], timeout: float, cpus: int = 1) -> str:
    log = directory / f"{name}.serial.log"
    qmp = directory / f"{name}.qmp"
    debug = directory / f"{name}.debug.log"
    with debug.open("wb") as debug_file:
        process = subprocess.Popen(
            qemu_command(qemu, iso, image, qmp, log, cpus),
            stdout=subprocess.DEVNULL,
            stderr=debug_file,
        )
    connection = None
    try:
        connection, stream = connect_qmp(qmp, process, debug, min(timeout, 20))
        seen_counts: dict[str, int] = {}
        for wait_markers, input_text, expected_markers in steps:
            previous_wait = {
                marker: seen_counts.get(marker, 0) for marker in wait_markers
            }
            wait_for_log_occurrences(log, wait_markers, previous_wait, timeout)
            before = log.read_text(errors="replace") if log.exists() else ""
            for marker in wait_markers:
                seen_counts[marker] = before.count(marker)
            previous_counts = {marker: before.count(marker) for marker in expected_markers}
            type_text(stream, input_text)
            press_key(stream, "ret")
            wait_for_log_occurrences(log, expected_markers, previous_counts, timeout)
            after = log.read_text(errors="replace") if log.exists() else ""
            for marker in expected_markers:
                seen_counts[marker] = after.count(marker)
        return wait_for_log(log, final_markers, timeout)
    finally:
        if connection is not None:
            connection.close()
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)


def hash_extent(path: Path, start_lba: int, sector_count: int) -> str:
    digest = hashlib.sha256()
    remaining = sector_count * SECTOR_SIZE
    with path.open("rb") as image:
        image.seek(start_lba * SECTOR_SIZE)
        while remaining:
            chunk = image.read(min(1024 * 1024, remaining))
            if not chunk:
                raise RuntimeError("disk image was truncated while hashing ESP")
            digest.update(chunk)
            remaining -= len(chunk)
    return digest.hexdigest()


def gpt_state(path: Path) -> tuple[bytes, int, int]:
    with path.open("rb") as image:
        sectors = path.stat().st_size // SECTOR_SIZE
        return qemu_disk._validate_gpt(image, sectors)


def assert_jfs_partition(path: Path) -> None:
    entries, _, last_usable = gpt_state(path)
    esp, root = entries[:128], entries[128:256]
    if esp[:16] != qemu_disk.ESP_TYPE or root[:16] != JFS_TYPE:
        raise AssertionError("ESP or JFS GPT type GUID is incorrect")
    start, end = struct.unpack_from("<QQ", root, 32)
    esp_start, esp_end = struct.unpack_from("<QQ", esp, 32)
    if start <= esp_end or start % 2048 or end < start or end > last_usable:
        raise AssertionError("JFS partition overlaps the ESP or has invalid bounds")
    if end - start + 1 != 2_097_152:
        raise AssertionError("selected JFS partition is not exactly 1 GiB")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--iso", required=True, type=Path)
    parser.add_argument("--image", required=True, type=Path)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--timeout", type=float, default=180)
    parser.add_argument(
        "--run-managed-bundle-recovery",
        action="store_true",
        help="run opt-in managed system-file mutation and recovery scenarios",
    )
    args = parser.parse_args()
    if not args.iso.is_file():
        parser.error(f"boot ISO does not exist: {args.iso}")
    args.image.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="shinu-first-boot-") as temporary:
        directory = Path(temporary)
        qemu_disk.ensure_disk_image(args.image, 8, 512)
        qemu_disk.validate_existing_image(args.image)
        initial_entries, _, _ = gpt_state(args.image)
        esp_before = hash_extent(args.image, qemu_disk.ESP_START_LBA, 512 * 1024 * 2)

        first = run_qemu(
            args.qemu, args.iso, args.image, directory, "first-boot",
            (
                (("Enter size in whole GiB",), "1",
                 ("Type 'yes' to commit partition metadata and format",)),
                (("Type 'yes' to commit partition metadata and format",), "yes",
                 (
                     "SHINU_VFS_JFS_READY",
                     "SHINU_VFS_JFS_PROVISIONED",
                     "SHINU_USERLAND_BOOTSTRAP_INSTALLED",
                     "SHINU_USER_SHELL_STARTED",
                     "SHINU_USER_SHELL_READY",
                 )),
                (("shinu$ ",), "help", ("Commands: help", "edit <path>", "Pipelines: up to four external commands")),
                (("Commands: help",), "write /var/lib/shinu/persist durable", ("shinu$ ",)),
                (("shinu$ ",), "cat /var/lib/shinu/persist", ("durable",)),
                (("durable",), "edit /var/lib/shinu/new.txt", ("edit> ",)),
                (("edit> ",), "append jfs-new-target", ("edit> ",)),
                (("edit> ",), "save", ("edit: saved", "edit> ")),
                (("edit> ",), "quit", ("shinu$ ",)),
                (("shinu$ ",), "cat /var/lib/shinu/new.txt", ("jfs-new-target",)),
                (("jfs-new-target",), "edit /var/lib/shinu/persist", ("edit> ",)),
                (("edit> ",), "append jfs-editor-second", ("edit> ",)),
                (("edit> ",), "save", ("edit: saved", "edit> ")),
                (("edit> ",), "quit", ("shinu$ ",)),
                (
                    ("shinu$ ",),
                    "cat /var/lib/shinu/persist",
                    ("durable", "jfs-editor-second"),
                ),
                (("shinu$ ",), "test temp-descriptor-capacity", ("SHINU_TEMP_DESCRIPTOR_CAPACITY_OK", "exit status: 0")),
                (("shinu$ ",), "test publication-preconditions", ("SHINU_PUBLICATION_PRECONDITIONS_OK", "exit status: 0")),
                (("shinu$ ",), "test editor-oversized-fixture", ("SHINU_EDITOR_OVERSIZED_FIXTURE_OK", "exit status: 0")),
                (("shinu$ ",), "edit /.shinu-editor-oversized", ("edit: cannot load file (errno 27)", "exit status: 1", "shinu$ ")),
                (("shinu$ ",), "test editor-oversized-verify", ("SHINU_EDITOR_OVERSIZED_PRESERVED_OK", "exit status: 0")),
                (("durable", "jfs-editor-second"), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
            ),
            ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
            args.timeout,
        )
        if "SHINU_UEFI_RUNTIME_PARSER_SELF_TEST_READY" not in first:
            raise AssertionError("UEFI runtime descriptor parser self-test did not pass")
        if "SHINU_UEFI_RUNTIME_DISCOVERY_UNAVAILABLE" not in first:
            raise AssertionError("BIOS boot did not report UEFI Runtime Services as unavailable")
        if "Enter size in whole GiB" not in first:
            raise AssertionError("first boot did not enter the interactive provisioning flow")
        if "SHINU_USERLAND_BOOTSTRAP_INSTALLED" not in first or "SHINU_USER_SHELL_READY" not in first:
            raise AssertionError("first boot did not install and start the ring-3 user shell")
        qemu_disk.validate_existing_image(args.image)
        assert_jfs_partition(args.image)
        if hash_extent(args.image, qemu_disk.ESP_START_LBA, 512 * 1024 * 2) != esp_before:
            raise AssertionError("JFS provisioning modified the EFI System Partition")

        reboot = run_qemu(
            args.qemu, args.iso, args.image, directory, "reboot",
            (
                (
                    (
                        "SHINU_USERLAND_BOOTSTRAP_ALREADY_INSTALLED",
                        "SHINU_USER_SHELL_STARTED",
                        "SHINU_USER_SHELL_READY",
                    ),
                    "cat /var/lib/shinu/persist",
                    ("durable", "jfs-editor-second"),
                ),
                (
                    ("durable", "jfs-editor-second"),
                    "cat /var/lib/shinu/new.txt",
                    ("jfs-new-target",),
                ),
                (("jfs-new-target",), "cd /bin", ("shinu$ ",)),
                (("shinu$ ",), "rm fault.elf", ("shinu$ ",)),
                (("shinu$ ",), "cd /bin", ("shinu$ ",)),
                (("shinu$ ",), "write .shinu-fault.elf.stage partial", ("shinu$ ",)),
                (("shinu$ ",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
            ),
            ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
            args.timeout,
        )
        if "Enter size in whole GiB" in reboot or "SHINU_VFS_JFS_PROVISIONED" in reboot:
            raise AssertionError("reboot repeated first-run JFS provisioning")
        if "SHINU_USERLAND_BOOTSTRAP_ALREADY_INSTALLED" not in reboot:
            raise AssertionError("reboot did not recognize the installed userland bundle")
        if "durable" not in reboot:
            raise AssertionError("user-created JFS data did not survive reboot")

        if args.run_managed_bundle_recovery:
            recovered = run_qemu(
                args.qemu, args.iso, args.image, directory, "staging-recovery",
                (
                    (
                        (
                            "SHINU_USERLAND_BOOTSTRAP_INSTALLED",
                            "SHINU_USER_SHELL_STARTED",
                            "SHINU_USER_SHELL_READY",
                        ),
                        "ls /bin",
                        ("fault.elf",),
                    ),
                    (("fault.elf",), "cd /bin", ("shinu$ ",)),
                    (("shinu$ ",), "write /etc/os-release modified", ("shinu$ ",)),
                    (("shinu$ ",), "write test.elf modified", ("shinu$ ",)),
                    (("shinu$ ",), "truncate sh.elf 64", ("shinu$ ",)),
                    (("shinu$ ",), "write /var/lib/shinu/installer/manifest legacy-manifest", ("shinu$ ",)),
                    (("shinu$ ",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
                ),
                ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
                args.timeout,
            )
            if "SHINU_USERLAND_BOOTSTRAP_INSTALLED" not in recovered:
                raise AssertionError("incomplete staging file was not recovered")
            if "fault.elf" not in recovered:
                raise AssertionError("recovered userland executable is missing")

            refreshed = run_qemu(
                args.qemu, args.iso, args.image, directory, "bundle-refresh",
                (
                    (
                        (
                            "SHINU_USERLAND_BOOTSTRAP_INSTALLED",
                            "SHINU_USER_SHELL_STARTED",
                            "SHINU_USER_SHELL_READY",
                        ),
                        "cat /etc/os-release",
                        ('VERSION_ID="0.2.0"', 'USERLAND_BUNDLE_FORMAT="2"'),
                    ),
                    (
                        ('VERSION_ID="0.2.0"',),
                        "cat /var/lib/shinu/installer/manifest",
                        ("format=2", "version=0.2.0"),
                    ),
                    (
                        ("version=0.2.0",),
                        "cat /var/lib/shinu/persist",
                        ("durable", "jfs-editor-second"),
                    ),
                    (
                        ("jfs-editor-second",),
                        "sysinfo",
                        ("Shinu OS v0.2.0 | x86-64",),
                    ),
                    (("Shinu OS v0.2.0 | x86-64",), "rm /etc/os-release", ("shinu$ ",)),
                    (("shinu$ ",), "mkdir /etc/os-release", ("shinu$ ",)),
                    (("shinu$ ",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
                ),
                ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
                args.timeout,
            )
            if "SHINU_USERLAND_BOOTSTRAP_INSTALLED" not in refreshed:
                raise AssertionError("boot did not refresh modified managed system files")
            if "VERSION_ID=\"0.2.0\"" not in refreshed:
                raise AssertionError("refreshed os-release did not match the booted image")
            if "modified" in refreshed:
                raise AssertionError("user-modified system file content survived the bundle refresh")
            if "durable" not in refreshed:
                raise AssertionError("bundle refresh damaged persistent user data")

            conflict = run_qemu(
                args.qemu, args.iso, args.image, directory, "path-type-conflict",
                (
                    (
                        (
                            "SHINU_USERLAND_BOOTSTRAP_CONFLICT",
                            "SHINU_USER_SHELL_STARTED",
                            "SHINU_USER_SHELL_READY",
                        ),
                        "cat /var/lib/shinu/persist",
                        ("durable", "jfs-editor-second"),
                    ),
                    (("jfs-editor-second",), "truncate /bin/sh.elf 1048577", ("shinu$ ",)),
                    (("shinu$ ",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
                ),
                ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
                args.timeout,
            )
            if "SHINU_USERLAND_BOOTSTRAP_CONFLICT" not in conflict:
                raise AssertionError("directory at a managed system path was not reported as a conflict")

            oversized_shell = run_qemu(
                args.qemu, args.iso, args.image, directory, "oversized-shell",
                (
                    (
                        (
                            "SHINU_USERLAND_BOOTSTRAP_CONFLICT",
                            "SHINU_RECOVERY_REASON=USER_SHELL_INVALID",
                            "SHINU_RECOVERY_CONSOLE_READY",
                        ),
                        "truncate /bin/sh.elf 64",
                        ("SHINU_SHELL_TRUNCATE_OK", "shinu> "),
                    ),
                ),
                ("shinu> ",),
                args.timeout,
            )
            if "SHINU_USER_SHELL_STARTED" in oversized_shell:
                raise AssertionError("oversized user shell unexpectedly started")
            if "SHINU_RECOVERY_REASON=USER_SHELL_INVALID" not in oversized_shell:
                raise AssertionError("oversized user shell did not select the invalid-shell recovery reason")

            malformed_shell = run_qemu(
                args.qemu, args.iso, args.image, directory, "malformed-shell",
                (
                    (
                        (
                            "SHINU_USERLAND_BOOTSTRAP_CONFLICT",
                            "SHINU_RECOVERY_REASON=USER_SHELL_START_FAILED",
                            "SHINU_RECOVERY_CONSOLE_READY",
                        ),
                        "rm /bin/sh.elf",
                        ("SHINU_SHELL_RM_OK", "shinu> "),
                    ),
                ),
                ("shinu> ",),
                args.timeout,
            )
            if "SHINU_USER_SHELL_STARTED" in malformed_shell:
                raise AssertionError("truncated ELF user shell unexpectedly started")
            if "SHINU_RECOVERY_REASON=USER_SHELL_START_FAILED" not in malformed_shell:
                raise AssertionError("truncated ELF user shell did not select the startup-failure recovery reason")

            missing_shell = run_qemu(
                args.qemu, args.iso, args.image, directory, "missing-shell",
                (),
                (
                    "SHINU_USERLAND_BOOTSTRAP_CONFLICT",
                    "SHINU_RECOVERY_REASON=USER_SHELL_MISSING",
                    "SHINU_RECOVERY_CONSOLE_READY",
                ),
                args.timeout,
            )
            if "SHINU_USER_SHELL_STARTED" in missing_shell:
                raise AssertionError("missing user shell unexpectedly started")
            if "SHINU_RECOVERY_REASON=USER_SHELL_MISSING" not in missing_shell:
                raise AssertionError("missing user shell did not select the missing-shell recovery reason")

        else:
            print(
                "Managed system-file mutation/recovery scenarios skipped; "
                "pass --run-managed-bundle-recovery to run them explicitly."
            )

        cancel_image = directory / "cancel-disk.img"
        qemu_disk.ensure_disk_image(cancel_image, 2, 128)
        cancel_entries, _, _ = gpt_state(cancel_image)
        with cancel_image.open("rb") as image_file:
            cancel_mbr = image_file.read(SECTOR_SIZE)
        cancel_esp = hash_extent(cancel_image, qemu_disk.ESP_START_LBA, 128 * 1024 * 2)
        cancelled = run_qemu(
            args.qemu, args.iso, cancel_image, directory, "cancel",
            ((("Enter size in whole GiB",), "cancel",
              ("Provisioning cancelled; disk left unchanged.",)),),
            ("Provisioning cancelled; disk left unchanged.",),
            args.timeout,
        )
        if "SHINU_VFS_JFS_PROVISIONED" in cancelled:
            raise AssertionError("cancelled provisioning unexpectedly created JFS")
        after_entries, _, _ = gpt_state(cancel_image)
        with cancel_image.open("rb") as image_file:
            after_cancel_mbr = image_file.read(SECTOR_SIZE)
        if after_entries != cancel_entries or after_cancel_mbr != cancel_mbr:
            raise AssertionError("cancelled provisioning modified partition metadata")
        if hash_extent(cancel_image, qemu_disk.ESP_START_LBA, 128 * 1024 * 2) != cancel_esp:
            raise AssertionError("cancelled provisioning modified the ESP")
        if initial_entries == gpt_state(args.image)[0]:
            raise AssertionError("successful provisioning did not update GPT")

    if args.run_managed_bundle_recovery:
        print("Verified first-boot provisioning, persistence, managed-file staging/recovery and refresh, conflict preservation, user-shell recovery, ESP preservation, and provisioning cancellation.")
    else:
        print("Verified first-boot provisioning, JFS editor workflows, persistence, ESP preservation, and provisioning cancellation; managed system-file mutation/recovery scenarios were not run.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
