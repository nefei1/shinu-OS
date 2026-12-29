#!/usr/bin/env python3
"""Conservatively classify changed paths into focused CI check groups."""

from __future__ import annotations

import argparse
import sys


QEMU_TARGETS = (
    "boot",
    "exceptions",
    "input",
    "filesystem",
    "virtio",
    "gpt",
    "partition-provisioning",
    "ring3",
    "userland-fallback",
    "interactive-first-boot",
)
QEMU_CHECKS = tuple(f"qemu_{target.replace('-', '_')}" for target in QEMU_TARGETS)
CHECKS = ("host_tests", "userland_build", "qemu_tests", "uefi_tests", *QEMU_CHECKS)

DIAGNOSTIC_TARGETS = {
    "host": {"host_tests": True},
    "userland-build": {"userland_build": True},
    "boot": {"userland_build": True, "qemu_tests": True, "qemu_boot": True},
    "exceptions": {"userland_build": True, "qemu_tests": True, "qemu_exceptions": True},
    "input": {"userland_build": True, "qemu_tests": True, "qemu_input": True},
    "filesystem": {"userland_build": True, "qemu_tests": True, "qemu_filesystem": True},
    "virtio": {"userland_build": True, "qemu_tests": True, "qemu_virtio": True},
    "gpt": {"userland_build": True, "qemu_tests": True, "qemu_gpt": True},
    "partition-provisioning": {
        "userland_build": True, "qemu_tests": True, "qemu_partition_provisioning": True
    },
    "ring3": {"userland_build": True, "qemu_tests": True, "qemu_ring3": True},
    "userland-fallback": {
        "userland_build": True, "qemu_tests": True, "qemu_userland_fallback": True
    },
    "interactive-first-boot": {
        "userland_build": True, "qemu_tests": True, "qemu_interactive_first_boot": True
    },
    "uefi": {"uefi_tests": True},
}


def all_checks() -> dict[str, bool]:
    return {name: True for name in CHECKS}


def classify(
    paths: list[str],
    *,
    force_all: bool = False,
    rebuild_ci_image: bool = False,
    diagnostic_target: str = "full",
) -> dict[str, bool]:
    result = {name: False for name in CHECKS}
    result["ci_image"] = False

    def enable_qemu(*targets: str) -> None:
        for target in targets:
            result[f"qemu_{target.replace('-', '_')}"] = True
        if targets:
            result["qemu_tests"] = True

    def enable_all_qemu() -> None:
        enable_qemu(*QEMU_TARGETS)

    if diagnostic_target != "full":
        if diagnostic_target not in DIAGNOSTIC_TARGETS:
            raise ValueError(f"unknown diagnostic target: {diagnostic_target}")
        result.update(DIAGNOSTIC_TARGETS[diagnostic_target])
        result["ci_image"] = rebuild_ci_image
        return result

    # An empty diff is not evidence that a pull request has no code changes:
    # missing comparison history must never silently skip verification.
    if not any(path.strip() for path in paths):
        force_all = True

    if force_all:
        result.update(all_checks())
    else:
        for raw_path in paths:
            path = raw_path.strip().replace("\\", "/")
            if not path:
                continue

            if path == "Dockerfile.ci":
                result.update(all_checks())
                result["ci_image"] = True
            elif (
                path.startswith(".github/workflows/")
                or path in {
                    ".gitignore", "Makefile", "Cargo.toml", "Cargo.lock",
                    "rust-toolchain", "rust-toolchain.toml",
                }
                or path.startswith(("linker/", ".cargo/"))
                or path.startswith("limine-")
                or path == "limine.conf"
            ):
                result.update(all_checks())
            elif path.startswith(("docs/", "briefs/")) or path in {
                "README.md", "LICENSE"
            } or path.startswith("LICENSE."):
                continue
            elif path.startswith("abi/"):
                result["host_tests"] = True
                result["userland_build"] = True
                result["uefi_tests"] = True
                enable_all_qemu()
            elif path.startswith("src/"):
                # Kernel changes can cross every runtime boundary.
                result["host_tests"] = True
                result["userland_build"] = True
                result["uefi_tests"] = True
                enable_all_qemu()
            elif path.startswith("tools/"):
                result["host_tests"] = True
            elif path == "userland/scripts/validate_elf.py":
                result["userland_build"] = True
            elif path.startswith("userland/"):
                result["host_tests"] = True
                result["userland_build"] = True
                # Userland changes do not require kernel boot, exception,
                # input-driver, storage-controller, partition, or UEFI suites.
                # The Ring-3 matrix exercises the desktop/client ABI; shell and
                # startup changes additionally need their own integration paths.
                if path in {
                    "userland/src/window.rs",
                    "userland/src/bin/desktop.rs",
                    "userland/src/bin/terminal.rs",
                    "userland/src/terminal.rs",
                    "userland/src/keyboard_layout.rs",
                    "userland/src/bin/test.rs",
                }:
                    enable_qemu("ring3")
                else:
                    enable_qemu(
                        "filesystem", "ring3", "userland-fallback",
                        "interactive-first-boot",
                    )
            elif path == "scripts/ci_changes.py":
                result.update(all_checks())
            elif path == "scripts/qemu_wait_for_markers.py":
                result["host_tests"] = True
                result["userland_build"] = True
                enable_all_qemu()
            elif path == "scripts/qemu_userland_test.py":
                result["host_tests"] = True
                result["userland_build"] = True
                enable_qemu("ring3")
            elif path in {"scripts/qemu_disk.py", "scripts/test_qemu_disk.py"}:
                result["host_tests"] = True
            elif path in {
                "scripts/qemu_esp.py", "scripts/qemu_uefi.py",
                "scripts/qemu_uefi_disk_test.py", "scripts/test_qemu_esp.py",
                "scripts/test_qemu_uefi.py",
            }:
                result["uefi_tests"] = True
            elif path.startswith("scripts/qemu_"):
                result["userland_build"] = True
                enable_all_qemu()
            elif path.startswith("scripts/test_"):
                result["host_tests"] = True
            else:
                result.update(all_checks())

    if result["qemu_tests"]:
        # QEMU fixtures consume the freestanding test-userland artifact.
        result["userland_build"] = True
    if rebuild_ci_image:
        result["ci_image"] = True
    return result


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--all", action="store_true", help="run every check group")
    parser.add_argument(
        "--rebuild-ci-image", action="store_true",
        help="also rebuild the shared CI image",
    )
    parser.add_argument(
        "--diagnostic-target",
        choices=("full", *DIAGNOSTIC_TARGETS),
        default="full",
        help="run only one named diagnostic group instead of the full suite",
    )
    args = parser.parse_args()
    paths = sys.stdin.read().splitlines()
    result = classify(
        paths, force_all=args.all, rebuild_ci_image=args.rebuild_ci_image,
        diagnostic_target=args.diagnostic_target,
    )
    for name, enabled in result.items():
        print(f"{name}={'true' if enabled else 'false'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
