#!/usr/bin/env python3
"""Verify kernel and userland Cargo package versions and lockfiles stay aligned."""

from __future__ import annotations

import tomllib
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]


def package_version(manifest_path: Path) -> str:
    with manifest_path.open("rb") as source:
        return tomllib.load(source)["package"]["version"]


def locked_package_version(lock_path: Path, package_name: str) -> str:
    with lock_path.open("rb") as source:
        lockfile = tomllib.load(source)
    matches = [
        package["version"]
        for package in lockfile["package"]
        if package["name"] == package_name
    ]
    if len(matches) != 1:
        raise AssertionError(
            f"{lock_path.relative_to(ROOT)} must contain exactly one "
            f"{package_name!r} package, found {len(matches)}"
        )
    return matches[0]


class VersionAlignmentTests(unittest.TestCase):
    def test_kernel_and_userland_package_versions_match(self) -> None:
        kernel_version = package_version(ROOT / "Cargo.toml")
        userland_version = package_version(ROOT / "userland" / "Cargo.toml")
        self.assertEqual(kernel_version, userland_version)

    def test_lockfiles_match_their_package_manifests(self) -> None:
        kernel_version = package_version(ROOT / "Cargo.toml")
        userland_version = package_version(ROOT / "userland" / "Cargo.toml")
        self.assertEqual(
            locked_package_version(ROOT / "Cargo.lock", "shinu-kernel"),
            kernel_version,
        )
        self.assertEqual(
            locked_package_version(ROOT / "userland" / "Cargo.lock", "shinu-userland"),
            userland_version,
        )


if __name__ == "__main__":
    unittest.main()
