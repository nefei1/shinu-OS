from __future__ import annotations

import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]


class UserlandBootstrapBuildTests(unittest.TestCase):
    def test_kernel_build_depends_on_validated_normal_userland(self) -> None:
        makefile = (ROOT / "Makefile").read_text()
        self.assertRegex(makefile, r"(?m)^kernel:\s+userland$")
        self.assertRegex(makefile, r"(?m)^image:\s+kernel\s+limine$")

    def test_normal_and_self_test_artifacts_are_isolated(self) -> None:
        makefile = (ROOT / "Makefile").read_text()
        self.assertIn("USERLAND_NORMAL_TARGET_DIR ?= target/userland/normal", makefile)
        self.assertIn("USERLAND_TEST_TARGET_DIR ?= target/userland/test", makefile)
        self.assertIn("CARGO_TARGET_DIR=../$(USERLAND_NORMAL_TARGET_DIR)", makefile)
        self.assertIn("CARGO_TARGET_DIR=../$(USERLAND_TEST_TARGET_DIR)", makefile)

    def test_kernel_bundle_embeds_all_validated_normal_programs(self) -> None:
        source = (ROOT / "src/userland_bootstrap.rs").read_text()
        for name in ("sh", "test", "capacity", "fault"):
            self.assertIn(
                f'include_bytes!("../target/userland/normal/x86_64-unknown-none/release/{name}")',
                source,
            )
        for destination in (
            "/bin/sh.elf",
            "/bin/test.elf",
            "/bin/capacity.elf",
            "/bin/fault.elf",
        ):
            self.assertIn(destination, source)

    def test_jfs_not_found_maps_to_the_userland_create_fallback_errno(self) -> None:
        syscall = (ROOT / "src/syscall.rs").read_text()
        self.assertIn(
            "VfsError::Jfs(crate::jfs::Error::NotFound)",
            syscall,
        )

    def test_qemu_run_prioritizes_the_iso(self) -> None:
        makefile = (ROOT / "Makefile").read_text()
        self.assertIn("-cdrom $(ISO_IMAGE) -boot order=d", makefile)


if __name__ == "__main__":
    unittest.main()
