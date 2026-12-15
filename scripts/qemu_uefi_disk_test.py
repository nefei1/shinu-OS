#!/usr/bin/env python3
"""Exercise hybrid-ISO and direct-disk UEFI boot under OVMF."""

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
    iso: Path | None = None,
) -> str:
    log = directory / f"{name}.serial.log"
    qmp = directory / f"{name}.qmp"
    debug = directory / f"{name}.debug.log"
    command = qemu_uefi.build_command(
        qemu, image, code, vars_image, "512M", f"file:{log}", qmp, cpus=cpus, iso=iso
    )
    if iso is None and "-cdrom" in command:
        raise AssertionError("direct-disk QEMU command unexpectedly references an ISO")
    if iso is not None and "-cdrom" not in command:
        raise AssertionError("hybrid ISO QEMU command did not attach the ISO")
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
    parser.add_argument("--iso", type=Path, required=True, help="hybrid ISO to boot under OVMF")
    parser.add_argument("--code", type=Path)
    parser.add_argument("--vars-template", type=Path)
    parser.add_argument("--vars-image", type=Path, required=True)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=240)
    args = parser.parse_args()
    if not 1 <= args.cpus <= 16:
        parser.error("--cpus must be between 1 and 16")
    if args.iso.is_symlink() or not args.iso.is_file():
        parser.error(f"hybrid ISO must be an existing regular file: {args.iso}")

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
                (("SHINU_USER_SHELL_READY",), "reboot",
                 ("sh: reboot unavailable: UEFI ResetSystem is not yet usable through a BSP worker",)),
                (("sh: reboot unavailable: UEFI ResetSystem is not yet usable through a BSP worker",), "poweroff",
                 ("sh: poweroff unavailable: UEFI ResetSystem is not yet usable through a BSP worker",)),
                (("sh: poweroff unavailable: UEFI ResetSystem is not yet usable through a BSP worker",), "write /var/lib/shinu/direct-boot durable",
                 ("shinu$ ",)),
                (("shinu$ ",), "cat /var/lib/shinu/direct-boot", ("durable",)),
                (("durable",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0",)),
                (("SHINU_RECOVERY_CONSOLE_READY",), "reboot",
                 ("Power transition unavailable: UEFI ResetSystem is not yet usable through a BSP worker",)),
                (("Power transition unavailable: UEFI ResetSystem is not yet usable through a BSP worker",), "poweroff",
                 ("Power transition unavailable: UEFI ResetSystem is not yet usable through a BSP worker",)),
            ),
            ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
            args.timeout,
            args.cpus,
        )
        assert_smp_markers(first, args.cpus, "first direct-disk boot")
        for marker in (
            "SHINU_KERNEL_READY",
            "SHINU_UEFI_RUNTIME_DISCOVERY_READY",
            "SHINU_UEFI_RUNTIME_MAPPING_READY",
            "SHINU_UEFI_RESET_SYSTEM_READY",
            "SHINU_VFS_JFS_PROVISIONED",
            "SHINU_USERLAND_BOOTSTRAP_INSTALLED",
            "SHINU_USER_SHELL_STARTED",
            "SHINU_USER_SHELL_READY",
        ):
            if marker not in first:
                raise AssertionError(
                    f"first direct-disk boot did not emit {marker}; serial log tail:\n{first[-12000:]}"
                )

        qemu_disk.validate_existing_image(args.image)
        offset, esp_size, _ = qemu_esp._read_gpt(args.image)
        if hash_esp(args.image, offset, esp_size) != esp_before:
            raise AssertionError("JFS first-run provisioning modified the EFI System Partition")

        second = run_boot(
            args.qemu, args.image, code, args.vars_image, directory, "second-boot-after-host-relaunch",
            (
                (("SHINU_USER_SHELL_READY",), "cat /var/lib/shinu/direct-boot",
                 ("durable",)),
                (("durable",), "exit", ("SHINU_USER_SHELL_EXIT_STATUS=0",)),
            ),
            ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
            args.timeout,
            args.cpus,
        )
        assert_smp_markers(second, args.cpus, "direct-disk reboot")
        if "Enter size in whole GiB" in second or "SHINU_VFS_JFS_PROVISIONED" in second:
            raise AssertionError("direct-disk reboot unexpectedly repeated JFS provisioning")
        for marker in (
            "SHINU_UEFI_RUNTIME_DISCOVERY_READY",
            "SHINU_UEFI_RUNTIME_MAPPING_READY",
            "SHINU_UEFI_RESET_SYSTEM_READY",
        ):
            if marker not in second:
                raise AssertionError(
                    f"second OVMF boot did not emit {marker}; serial log tail:\n{second[-12000:]}"
                )
        if "SHINU_VFS_JFS_READY" not in second or "SHINU_USER_SHELL_STARTED" not in second:
            raise AssertionError("direct-disk reboot did not mount JFS and start userland")
        if "durable" not in second:
            raise AssertionError("JFS user data did not survive a second QEMU launch")
        if "SHINU_RECOVERY_CONSOLE_READY" not in second:
            raise AssertionError("direct-disk boot did not return to the kernel recovery console")
        offset, esp_size, _ = qemu_esp._read_gpt(args.image)
        if hash_esp(args.image, offset, esp_size) != esp_before:
            raise AssertionError("second boot changed the EFI System Partition")

        # A separate clean disk proves that the hybrid ISO path is also bootable
        # through OVMF while retaining a writable VirtIO data disk.
        iso_image = directory / "hybrid-iso-disk.img"
        iso_vars = directory / "hybrid-iso-vars.fd"
        qemu_disk.ensure_disk_image(iso_image, 8, 512)
        qemu_disk.validate_existing_image(iso_image)
        qemu_uefi.prepare_vars(template, iso_vars)
        iso_offset, iso_esp_size, _ = qemu_esp._read_gpt(iso_image)
        iso_esp_before = hash_esp(iso_image, iso_offset, iso_esp_size)
        iso_log = run_boot(
            args.qemu, iso_image, code, iso_vars, directory, "hybrid-iso-ovmf",
            (
                (("Enter size in whole GiB",), "1",
                 ("Type 'yes' to commit partition metadata and format",)),
                (("Type 'yes' to commit partition metadata and format",), "yes",
                 ("SHINU_USER_SHELL_READY",)),
                (("SHINU_USER_SHELL_READY",), "exit",
                 ("SHINU_USER_SHELL_EXIT_STATUS=0",)),
            ),
            ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY"),
            args.timeout,
            args.cpus,
            iso=args.iso,
        )
        assert_smp_markers(iso_log, args.cpus, "hybrid ISO OVMF boot")
        for marker in (
            "SHINU_UEFI_RUNTIME_DISCOVERY_READY",
            "SHINU_UEFI_RUNTIME_MAPPING_READY",
            "SHINU_UEFI_RESET_SYSTEM_READY",
            "SHINU_VFS_JFS_PROVISIONED",
            "SHINU_USERLAND_BOOTSTRAP_INSTALLED",
            "SHINU_USER_SHELL_STARTED",
            "SHINU_RECOVERY_REASON=USER_SHELL_EXITED",
            "SHINU_RECOVERY_CONSOLE_READY",
        ):
            if marker not in iso_log:
                raise AssertionError(
                    f"hybrid ISO OVMF boot did not emit {marker}; serial log tail:\n{iso_log[-12000:]}"
                )
        qemu_disk.validate_existing_image(iso_image)
        if hash_esp(iso_image, iso_offset, iso_esp_size) != iso_esp_before:
            raise AssertionError("hybrid ISO provisioning modified the EFI System Partition")

    print(
        f"Verified {args.cpus}-CPU UEFI disk-only boot, SMP online/IPI markers, "
        "first-run JFS provisioning, ring-3 userland, persistence across a host-side QEMU relaunch, "
        "hybrid ISO boot under OVMF, and ESP preservation. Guest-initiated reset is not yet implemented."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
