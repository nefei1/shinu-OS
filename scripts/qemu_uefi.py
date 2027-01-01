#!/usr/bin/env python3
"""Launch the configured Shinu QEMU disk with a matching OVMF firmware pair."""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


class FirmwareError(RuntimeError):
    """OVMF firmware or variable-store configuration is invalid."""


def _suffix(path: Path, prefix: str) -> str:
    name = path.name
    if not name.startswith(prefix):
        raise FirmwareError(f"expected {prefix} firmware filename, got {path}")
    return name[len(prefix):]


def _candidates() -> list[Path]:
    roots = (
        Path("/usr/share/OVMF"),
        Path("/usr/share/edk2/ovmf"),
        Path("/usr/share/edk2/x64"),
        Path("/usr/share/qemu"),
    )
    return sorted({
        item
        for root in roots if root.is_dir()
        for item in root.glob("OVMF_CODE*.fd")
        if "secboot" not in item.name.lower() and ".ms." not in item.name.lower()
    })


def resolve_firmware(code: Path | None, template: Path | None) -> tuple[Path, Path]:
    if code is not None:
        code = code.expanduser()
        if not code.is_file():
            raise FirmwareError(f"OVMF CODE firmware does not exist: {code}")
        if template is None:
            suffix = _suffix(code, "OVMF_CODE")
            candidate = code.with_name("OVMF_VARS" + suffix)
            if not candidate.is_file():
                raise FirmwareError(f"matching OVMF VARS template was not found: {candidate}")
            template = candidate
    elif template is not None:
        template = template.expanduser()
        if not template.is_file():
            raise FirmwareError(f"OVMF VARS template does not exist: {template}")
        suffix = _suffix(template, "OVMF_VARS")
        matches = [item for item in _candidates() if _suffix(item, "OVMF_CODE") == suffix]
        if len(matches) != 1:
            raise FirmwareError(f"could not find one matching OVMF CODE image for {template}")
        code = matches[0]
    else:
        pairs = []
        for candidate in _candidates():
            vars_candidate = candidate.with_name(
                "OVMF_VARS" + _suffix(candidate, "OVMF_CODE")
            )
            if vars_candidate.is_file():
                pairs.append((candidate, vars_candidate))
        if not pairs:
            raise FirmwareError(
                "no matching OVMF CODE/VARS pair found; set OVMF_CODE and OVMF_VARS_TEMPLATE"
            )
        code, template = pairs[0]

    assert code is not None and template is not None
    if not template.is_file():
        raise FirmwareError(f"OVMF VARS template does not exist: {template}")
    if _suffix(code, "OVMF_CODE") != _suffix(template, "OVMF_VARS"):
        raise FirmwareError("OVMF CODE and VARS files have different build suffixes")
    if code.resolve() == template.resolve():
        raise FirmwareError("OVMF CODE and VARS template must be different files")
    return code, template


def create_fresh_vars(template: Path, directory: Path) -> Path:
    """Create an isolated writable VARS copy for an ISO-first interactive boot."""
    directory = directory.expanduser()
    directory.mkdir(parents=True, exist_ok=True)
    descriptor, name = tempfile.mkstemp(
        prefix=".shinu-ovmf-vars-", suffix=".fd", dir=directory
    )
    os.close(descriptor)
    path = Path(name)
    try:
        shutil.copyfile(template, path)
        with path.open("rb") as image:
            os.fsync(image.fileno())
    except OSError:
        path.unlink(missing_ok=True)
        raise
    return path


def prepare_vars(template: Path, writable: Path) -> None:
    writable = writable.expanduser()
    if writable.is_symlink():
        raise FirmwareError(f"refusing to use a symlink as writable OVMF VARS: {writable}")
    if writable.exists():
        if not writable.is_file() or writable.stat().st_size != template.stat().st_size:
            raise FirmwareError(f"existing writable OVMF VARS has an unexpected type or size: {writable}")
        return
    writable.parent.mkdir(parents=True, exist_ok=True)
    try:
        with template.open("rb") as source, writable.open("xb") as destination:
            shutil.copyfileobj(source, destination)
            destination.flush()
            os.fsync(destination.fileno())
    except FileExistsError:
        # Another make invocation created it first; validate but never replace it.
        if not writable.is_file() or writable.stat().st_size != template.stat().st_size:
            raise FirmwareError(f"concurrently created OVMF VARS is invalid: {writable}")
    print(f"Initialized writable OVMF variable store: {writable}")


MAX_GUEST_CPUS = 16  # Must match src/smp_validation.rs::MAX_CPUS.


def available_host_cpus() -> int:
    """Return CPUs available to this process, respecting host affinity/cgroups."""
    try:
        count = len(os.sched_getaffinity(0))
    except (AttributeError, OSError):
        count = os.cpu_count() or 1
    return max(1, min(count, MAX_GUEST_CPUS))


def parse_cpu_count(value: str) -> int | str:
    """Parse the CLI CPU count while preserving the automatic-selection mode."""
    if value == "auto":
        return value
    try:
        return int(value)
    except ValueError as error:
        raise argparse.ArgumentTypeError("must be an integer between 1 and 16, or 'auto'") from error


def resolve_cpu_count(cpus: int | str) -> int:
    if cpus == "auto":
        return available_host_cpus()
    if isinstance(cpus, bool) or not isinstance(cpus, int) or not 1 <= cpus <= MAX_GUEST_CPUS:
        raise FirmwareError(f"CPU count must be between 1 and {MAX_GUEST_CPUS}, or 'auto'")
    return cpus


def build_command(
    qemu: str, disk: Path, code: Path, vars_image: Path, memory: str,
    serial: str = "stdio", qmp: Path | None = None, cpus: int | str = "auto",
    iso: Path | None = None, display: str = "none",
    allow_guest_reboot: bool = False,
) -> list[str]:
    cpus = resolve_cpu_count(cpus)
    if iso is not None and (iso.is_symlink() or not iso.is_file()):
        raise FirmwareError(f"UEFI boot ISO must be an existing regular file: {iso}")
    command = [
        qemu,
        "-machine", "q35",
        "-smp", str(cpus),
        "-m", memory,
        "-drive", f"id=shinu-disk,file={disk},if=none,format=raw",
        "-device", "pcie-root-port,id=rp1,bus=pcie.0,port=0x10,chassis=1,slot=5,addr=0x5",
        "-device", "pcie-pci-bridge,id=pcie_pci,bus=pcie.0,addr=0x3",
        "-device", "pci-bridge,id=pci.1,bus=pcie_pci,chassis_nr=2,addr=0x1",
        "-device", "virtio-blk-pci,drive=shinu-disk,bus=pci.1,addr=0x0,disable-legacy=on",
        "-drive", f"if=pflash,format=raw,readonly=on,file={code}",
        "-drive", f"if=pflash,format=raw,file={vars_image}",
        "-serial", serial,
        "-monitor", "none",
    ]
    # 'default' means let QEMU select the host's available display backend.
    if display != "default":
        command.extend(["-display", display])
    if iso is None:
        command.extend(["-boot", "order=c,strict=on"])
    else:
        command.extend(["-cdrom", str(iso), "-boot", "order=d,strict=on"])
    if qmp is not None:
        # QMP power-transition tests must allow genuine guest resets and keep
        # QEMU alive after guest shutdown so the harness can inspect both events.
        command.extend(["-qmp", f"unix:{qmp},server=on,wait=off", "-no-shutdown"])
    elif not allow_guest_reboot:
        # Keep unattended/diagnostic launches from exiting into an automatic
        # guest reboot. Interactive workflows opt in to a real QEMU restart.
        command.append("-no-reboot")
    return command


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--disk", type=Path, required=True)
    parser.add_argument("--vars-image", type=Path, required=True)
    parser.add_argument(
        "--fresh-vars", action="store_true",
        help="use a fresh temporary UEFI variable store and discard it after QEMU exits",
    )
    parser.add_argument("--iso", type=Path, help="optional hybrid ISO to boot under OVMF")
    parser.add_argument("--code", type=Path)
    parser.add_argument("--vars-template", type=Path)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--memory", default="512M")
    parser.add_argument("--cpus", type=parse_cpu_count, default="auto", help="guest vCPUs (1-16), or auto for host-available CPUs")
    parser.add_argument(
        "--display", default="none",
        help="QEMU display backend, or 'default' to select the host default",
    )
    parser.add_argument(
        "--allow-guest-reboot", action="store_true",
        help="allow guest ResetSystem requests to restart the QEMU VM",
    )
    args = parser.parse_args()
    try:
        if args.disk.is_symlink() or not args.disk.is_file():
            raise FirmwareError(f"QEMU disk must be an existing regular file: {args.disk}")
        if args.iso is not None and (args.iso.is_symlink() or not args.iso.is_file()):
            raise FirmwareError(f"UEFI boot ISO must be an existing regular file: {args.iso}")
        code, template = resolve_firmware(args.code, args.vars_template)
        writable = args.vars_image.expanduser().resolve()
        if writable in (code.resolve(), template.resolve()):
            raise FirmwareError("writable OVMF VARS image must be separate from CODE and the VARS template")
        if not args.fresh_vars:
            prepare_vars(template, args.vars_image)
    except (OSError, FirmwareError) as error:
        parser.exit(2, f"UEFI QEMU: {error}\n")

    try:
        command = build_command(
            args.qemu, args.disk, code, args.vars_image, args.memory,
            cpus=args.cpus, iso=args.iso, display=args.display,
            allow_guest_reboot=args.allow_guest_reboot,
        )
    except FirmwareError as error:
        parser.exit(2, f"UEFI QEMU: {error}\\n")

    fresh_vars: Path | None = None
    if args.fresh_vars:
        try:
            fresh_vars = create_fresh_vars(template, args.vars_image.expanduser().parent)
            vars_argument = f"if=pflash,format=raw,file={args.vars_image}"
            vars_index = command.index(vars_argument)
            command[vars_index] = f"if=pflash,format=raw,file={fresh_vars}"
        except (OSError, ValueError) as error:
            if fresh_vars is not None:
                fresh_vars.unlink(missing_ok=True)
            parser.exit(2, f"UEFI QEMU: could not create temporary VARS image: {error}\\n")
    print(f"OVMF CODE: {code}", flush=True)
    print(f"OVMF VARS template: {template}", flush=True)
    print(f"Writable OVMF VARS: {fresh_vars or args.vars_image}", flush=True)
    try:
        return subprocess.run(command, check=False).returncode
    except FileNotFoundError:
        print(f"UEFI QEMU: executable not found: {args.qemu}", file=sys.stderr)
        return 127
    finally:
        if fresh_vars is not None:
            fresh_vars.unlink(missing_ok=True)


if __name__ == "__main__":
    raise SystemExit(main())
