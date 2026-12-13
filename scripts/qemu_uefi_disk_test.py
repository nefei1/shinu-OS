#!/usr/bin/env python3
"""Boot Shinu from its ESP under OVMF without an ISO; verify JFS persistence."""

from __future__ import annotations

import argparse
import hashlib
import subprocess
import tempfile
from pathlib import Path

import qemu_disk
import qemu_esp
import qemu_interactive_provision_test as interactive
import qemu_uefi


def hash_esp(image: Path, offset: int, size: int) -> str:
    digest = hashlib.sha256()
    remaining = size
    with image.open("rb") as stream:
        stream.seek(offset)
        while remaining:
            chunk = stream.read(min(1024 * 1024, remaining))
            if not chunk:
                raise RuntimeError("disk image was truncated while hashing the ESP")
            digest.update(chunk)
            remaining -= len(chunk)
    return digest.hexdigest()


def run_boot(
    qemu: str,
    image: Path,
    code: Path,
    vars_image: Path,
    directory: Path,
    name: str,
    steps: tuple[tuple[tuple[str, ...], str, tuple[str, ...]], ...],
    final_markers: tuple[str, ...],
    timeout: float,
    cpus: int,
) -> str:
    log = directory / f"{name}.serial.log"
    qmp = directory / f"{name}.qmp"
    debug = directory / f"{name}.debug.log"
    command = qemu_uefi.build_command(
        qemu, image, code, vars_image, "512M", f"file:{log}", qmp, cpus=cpus
    )
    if "-cdrom" in command or any("iso" in item.lower() for item in command):
        raise AssertionError("direct-disk QEMU command unexpectedly references an ISO")
    with debug.open("wb") as debug_file:
        process = subprocess.Popen(
            command, stdout=subprocess.DEVNULL, stderr=debug_file
        )
    connection = None
    try:
        connection, stream = interactive.connect_qmp(qmp, process, debug, min(timeout, 30))
        for wait_markers, input_text, expected_markers in steps:
            interactive.wait_for_log(log, wait_markers, timeout)
            before = log.read_text(errors="replace") if log.exists() else ""
            previous = {marker: before.count(marker) for marker in expected_markers}
            interactive.type_text(stream, input_text)
            interactive.press_key(stream, "ret")
            interactive.wait_for_log_occurrences(log, expected_markers, previous, timeout)
        return interactive.wait_for_log(log, final_markers, timeout)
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


def assert_smp_markers(log: str, cpus: int, boot_name: str) -> None:
    expected = (
        f"SHINU_SMP_DISCOVERED_CPUS={cpus}",
        f"SHINU_SMP_ONLINE_CPUS={cpus}",
        f"SHINU_SMP_IPI_ACKS={cpus - 1}",
        "SHINU_SMP_DISCOVERY_READY",
        "SHINU_SMP_READY",
    )
    for marker in expected:
        if marker not in log:
            raise AssertionError(f"{boot_name} did not emit expected SMP marker: {marker}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, required=True)
    parser.add_argument("--loader", type=Path, required=True)
    parser.add_argument("--kernel", type=Path, required=True)
    parser.add_argument("--config", type=Path, default=Path("limine.conf"))
    parser.add_argument("--code", type=Path)
    parser.add_argument("--vars-template", type=Path)
    parser.add_argument("--vars-image", type=Path, required=True)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=240)
    args = parser.parse_args()
    if not 1 <= args.cpus <= 16:
        parser.error("--cpus must be between 1 and 16")

    try:
        qemu_disk.ensure_disk_image(args.image, 8, 512)
        qemu_disk.validate_existing_image(args.image)
        qemu_esp.install(args.image, args.loader, args.kernel, args.config)
        code, template = qemu_uefi.resolve_firmware(args.code, args.vars_template)
        qemu_uefi.prepare_vars(template, args.vars_image)
        offset, esp_size, _ = qemu_esp._read_gpt(args.image)
        esp_before = hash_esp(args.image, offset, esp_size)
    except (OSError, qemu_disk.ImageError, qemu_esp.InstallError, qemu_uefi.FirmwareError) as error:
        parser.exit(2, f"UEFI disk test setup: {error}\n")

    with tempfile.TemporaryDirectory(prefix="shinu-uefi-disk-test-") as temporary:
        directory = Path(temporary)
        first = run_boot(
            args.qemu, args.image, code, args.vars_image, directory, "first-boot",
            (
                (("Enter size in whole GiB",), "1",
                 ("Type 'yes' to commit partition metadata and format",)),
                (("Type 'yes' to commit partition metadata and format",), "yes",
                 ("SHINU_USER_SHELL_READY",)),
                (("SHINU_USER_SHELL_READY",), "write /var/lib/shinu/direct-boot durable",
                 ("shinu$ ",)),
                (("shinu$ ",), "cat /var/lib/shinu/direct-boot", ("durable",)),
                (("durable",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0",)),
            ),
            ("SHINU_USER_SHELL_EXIT_STATUS=0",),
            args.timeout,
            args.cpus,
        )
        assert_smp_markers(first, args.cpus, "first direct-disk boot")
        for marker in (
            "SHINU_KERNEL_READY",
            "SHINU_VFS_JFS_PROVISIONED",
            "SHINU_USERLAND_BOOTSTRAP_INSTALLED",
            "SHINU_USER_SHELL_STARTED",
            "SHINU_USER_SHELL_READY",
        ):
            if marker not in first:
                raise AssertionError(f"first direct-disk boot did not emit {marker}")

        qemu_disk.validate_existing_image(args.image)
        offset, esp_size, _ = qemu_esp._read_gpt(args.image)
        if hash_esp(args.image, offset, esp_size) != esp_before:
            raise AssertionError("JFS first-run provisioning modified the EFI System Partition")

        second = run_boot(
            args.qemu, args.image, code, args.vars_image, directory, "reboot",
            (
                (("SHINU_USER_SHELL_READY",), "cat /var/lib/shinu/direct-boot",
                 ("durable",)),
                (("durable",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0",)),
            ),
            ("SHINU_USER_SHELL_EXIT_STATUS=0",),
            args.timeout,
            args.cpus,
        )
        assert_smp_markers(second, args.cpus, "direct-disk reboot")
        if "Enter size in whole GiB" in second or "SHINU_VFS_JFS_PROVISIONED" in second:
            raise AssertionError("direct-disk reboot unexpectedly repeated JFS provisioning")
        if "SHINU_VFS_JFS_READY" not in second or "SHINU_USER_SHELL_STARTED" not in second:
            raise AssertionError("direct-disk reboot did not mount JFS and start userland")
        if "durable" not in second:
            raise AssertionError("JFS user data did not survive direct-disk reboot")
        offset, esp_size, _ = qemu_esp._read_gpt(args.image)
        if hash_esp(args.image, offset, esp_size) != esp_before:
            raise AssertionError("reboot changed the EFI System Partition")

    print(
        f"Verified {args.cpus}-CPU UEFI disk-only boot, SMP online/IPI markers, "
        "first-run JFS provisioning, ring-3 userland, reboot persistence, and ESP preservation."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
