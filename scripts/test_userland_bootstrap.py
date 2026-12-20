from __future__ import annotations

import os
import subprocess
import tempfile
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
        self.assertIn('CARGO_TARGET_DIR="$(abspath $(USERLAND_NORMAL_TARGET_DIR))"', makefile)
        self.assertIn('USERLAND_TEST_TARGET_DIR_ABS := $(abspath $(USERLAND_TEST_TARGET_DIR))', makefile)
        self.assertIn('CARGO_TARGET_DIR="$(USERLAND_TEST_TARGET_DIR_ABS)"', makefile)

    def test_absolute_self_test_target_override_is_used_consistently(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            custom_target = Path(temporary) / "custom-userland-test"
            make_result = subprocess.run(
                [
                    "make",
                    "-n",
                    "userland-test",
                    f"USERLAND_TEST_TARGET_DIR={custom_target}",
                ],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            )

            expected_bin = custom_target / "x86_64-unknown-none" / "release"
            self.assertIn(f'CARGO_TARGET_DIR="{custom_target}"', make_result.stdout)
            for name in ("sh", "test", "capacity", "fault", "edit", "desktop", "terminal"):
                self.assertIn(f"{expected_bin / name}", make_result.stdout)

    def test_kernel_bundle_uses_the_configured_normal_build_directory(self) -> None:
        source = (ROOT / "src/userland_bootstrap.rs").read_text()
        makefile = (ROOT / "Makefile").read_text()
        for name in ("sh", "test", "capacity", "fault", "edit", "desktop", "terminal"):
            self.assertIn(
                f'include_bytes!(concat!(env!("SHINU_USERLAND_NORMAL_BIN_DIR"), "/{name}"))',
                source,
            )
        self.assertIn(
            'SHINU_USERLAND_NORMAL_BIN_DIR="$(abspath $(USERLAND_NORMAL_BIN_DIR))" cargo',
            makefile,
        )

        with tempfile.TemporaryDirectory() as temporary:
            custom_target = Path(temporary) / "custom-userland"
            binary_dir = custom_target / "x86_64-unknown-none" / "release"
            binary_dir.mkdir(parents=True)
            names = ("sh", "test", "capacity", "fault", "edit", "desktop", "terminal")
            markers = {name: f"custom-{name}-payload" for name in names}
            for name, marker in markers.items():
                (binary_dir / name).write_text(marker)

            probe = Path(temporary) / "bundle_probe.rs"
            executable = Path(temporary) / "bundle_probe"
            declarations = "\n".join(
                f'const {name.upper()}: &[u8] = include_bytes!(concat!(env!("SHINU_USERLAND_NORMAL_BIN_DIR"), "/{name}"));'
                for name in names
            )
            values = ", ".join(name.upper() for name in names)
            probe.write_text(
                f"{declarations}\nfn main() {{ for payload in [{values}] {{ print!(\"{{}}\", std::str::from_utf8(payload).unwrap()); }} }}"
            )
            environment = os.environ.copy()
            environment["SHINU_USERLAND_NORMAL_BIN_DIR"] = str(binary_dir)
            subprocess.run(
                ["rustc", str(probe), "-o", str(executable)],
                check=True,
                capture_output=True,
                text=True,
                env=environment,
            )
            result = subprocess.run(
                [str(executable)],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.stdout, "".join(markers[name] for name in names))

            make_result = subprocess.run(
                [
                    "make",
                    "-n",
                    "kernel",
                    "USERLAND_NORMAL_TARGET_DIR=custom-userland-target",
                ],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            )
            expected_target = ROOT / "custom-userland-target"
            expected_bin = expected_target / "x86_64-unknown-none" / "release"
            self.assertIn(f'CARGO_TARGET_DIR="{expected_target}"', make_result.stdout)
            self.assertIn(
                f'SHINU_USERLAND_NORMAL_BIN_DIR="{expected_bin}"',
                make_result.stdout,
            )

        for destination in (
            "/bin/sh.elf",
            "/bin/test.elf",
            "/bin/capacity.elf",
            "/bin/fault.elf",
            "/bin/edit.elf",
            "/bin/desktop.elf",
            "/bin/terminal.elf",
        ):
            self.assertIn(destination, source)

    def test_boot_refreshes_only_managed_system_files_through_vfs_publication(self) -> None:
        source = (ROOT / "src/userland_bootstrap.rs").read_text()
        vfs = (ROOT / "src/vfs.rs").read_text()

        self.assertIn('"format=2\\n"', source)
        self.assertIn('"version="', source)
        self.assertIn('"USERLAND_BUNDLE_FORMAT=\\\"2\\\"\\n"', source)
        self.assertIn("open_or_create_kernel_temporary", source)
        self.assertIn("publish_temporary_file_for_kernel", source)
        self.assertIn("sync_bounded(500)", source)
        self.assertIn("PUBLICATION_RECOVERY_REQUIRED", vfs)

        for stage, destination in (
            ("/etc/.shinu-os-release.stage", "/etc/os-release"),
            ("/bin/.shinu-sh.elf.stage", "/bin/sh.elf"),
            ("/bin/.shinu-test.elf.stage", "/bin/test.elf"),
            ("/bin/.shinu-capacity.elf.stage", "/bin/capacity.elf"),
            ("/bin/.shinu-fault.elf.stage", "/bin/fault.elf"),
            ("/bin/.shinu-edit.elf.stage", "/bin/edit.elf"),
            ("/bin/.shinu-desktop.elf.stage", "/bin/desktop.elf"),
            ("/bin/.shinu-terminal.elf.stage", "/bin/terminal.elf"),
            ("/bin/.shinu-desktop.elf.stage", "/bin/desktop.elf"),
            ("/bin/.shinu-terminal.elf.stage", "/bin/terminal.elf"),
        ):
            self.assertIn(f'stage_path: b"{stage}"', source)
            self.assertIn(f'path: b"{destination}"', source)

        self.assertIn("state_needs_update", source)
        self.assertIn("files_need_update.iter().any", source)
        self.assertIn("// The state manifest is deliberately published last.", source)

    def test_tlb_fault_entry_point_is_confined_to_test_userland(self) -> None:
        makefile = (ROOT / "Makefile").read_text()
        test_source = (ROOT / "userland/src/bin/test.rs").read_text()

        self.assertRegex(makefile, r"(?m)^smp-timeout-test-image:\s+userland-test\s+limine$")
        self.assertIn(
            'SHINU_USERLAND_NORMAL_BIN_DIR="$(USERLAND_TEST_BIN_DIR)"',
            makefile,
        )
        self.assertIn(
            'cargo +$(RUST_TOOLCHAIN) -Z build-std=core,alloc,compiler_builtins build --locked --release --target $(RUST_TARGET) --features qemu-self-test',
            makefile,
        )
        self.assertIn(
            '#[cfg(feature = "qemu-self-test")]\nfn run_tlb_ack_timeout_self_test()',
            test_source,
        )
        self.assertIn(
            '#[cfg(feature = "qemu-self-test")]\nfn tlb_ack_timeout_child(',
            test_source,
        )

    def test_editor_is_uploaded_and_installed_in_the_fat32_qemu_fixture(self) -> None:
        workflow = (ROOT / ".github/workflows/build.yml").read_text()
        qemu_test = (ROOT / "scripts/qemu_userland_test.py").read_text()

        editor_binary = "target/userland/test/x86_64-unknown-none/release/edit"
        self.assertIn(editor_binary, workflow)
        self.assertIn('"::/BIN/EDIT.ELF"', workflow)
        self.assertIn('"EDIT.ELF ("', qemu_test)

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
