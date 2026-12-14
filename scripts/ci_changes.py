#!/usr/bin/env python3
"""Conservatively classify changed paths into CI check groups."""

from __future__ import annotations

import argparse
import sys


CHECKS = ("host_tests", "userland_build", "qemu_tests", "uefi_tests")


def all_checks() -> dict[str, bool]:
    return {name: True for name in CHECKS}


def classify(
    paths: list[str], *, force_all: bool = False, rebuild_ci_image: bool = False
) -> dict[str, bool]:
    result = {name: False for name in CHECKS}
    result["ci_image"] = False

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
                    ".gitignore",
                    "Makefile",
                    "Cargo.toml",
                    "Cargo.lock",
                    "rust-toolchain",
                    "rust-toolchain.toml",
                }
                or path.startswith(("linker/", ".cargo/"))
                or path.startswith("limine-")
                or path == "limine.conf"
            ):
                result.update(all_checks())
            elif (
                path.startswith("docs/")
                or path in {"README.md", "LICENSE"}
                or path.startswith("LICENSE.")
            ):
                continue
            elif path.startswith(("src/", "abi/")):
                result["host_tests"] = True
                result["qemu_tests"] = True
                result["uefi_tests"] = True
            elif path.startswith("tools/"):
                result["host_tests"] = True
            elif path.startswith("userland/"):
                result["host_tests"] = True
                result["userland_build"] = True
                result["qemu_tests"] = True
                result["uefi_tests"] = True
            elif path == "scripts/ci_changes.py":
                result.update(all_checks())
            elif path == "scripts/qemu_wait_for_markers.py":
                result["host_tests"] = True
                result["qemu_tests"] = True
            elif path in {
                "scripts/qemu_disk.py",
                "scripts/qemu_esp.py",
                "scripts/qemu_uefi.py",
                "scripts/qemu_uefi_disk_test.py",
            }:
                result["uefi_tests"] = True
            elif path in {
                "scripts/test_qemu_disk.py",
                "scripts/test_qemu_esp.py",
                "scripts/test_qemu_uefi.py",
            }:
                result["host_tests"] = True
                result["uefi_tests"] = True
            elif path == "scripts/test_userland_bootstrap.py":
                result["host_tests"] = True
            elif path == "userland/scripts/validate_elf.py":
                result["userland_build"] = True
            elif path.startswith("scripts/qemu_"):
                result["qemu_tests"] = True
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
        "--rebuild-ci-image",
        action="store_true",
        help="also rebuild the shared CI image",
    )
    args = parser.parse_args()
    paths = sys.stdin.read().splitlines()
    result = classify(
        paths, force_all=args.all, rebuild_ci_image=args.rebuild_ci_image
    )
    for name, enabled in result.items():
        print(f"{name}={'true' if enabled else 'false'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
