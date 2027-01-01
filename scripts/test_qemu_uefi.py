#!/usr/bin/env python3
"""Host-side tests for OVMF pairing and persistent variable-store handling."""

from __future__ import annotations

import argparse
import tempfile
import unittest
from unittest import mock
from pathlib import Path

import qemu_uefi


class QemuUefiTests(unittest.TestCase):
    def test_discovers_matching_code_and_vars_suffix(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            code = root / "OVMF_CODE_4M.fd"
            variables = root / "OVMF_VARS_4M.fd"
            code.write_bytes(b"code")
            variables.write_bytes(b"vars")
            resolved_code, resolved_vars = qemu_uefi.resolve_firmware(code, None)
            self.assertEqual(resolved_code, code)
            self.assertEqual(resolved_vars, variables)

    def test_rejects_mismatched_firmware_suffixes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            code = root / "OVMF_CODE_4M.fd"
            variables = root / "OVMF_VARS.fd"
            code.write_bytes(b"code")
            variables.write_bytes(b"vars")
            with self.assertRaises(qemu_uefi.FirmwareError):
                qemu_uefi.resolve_firmware(code, variables)

    def test_variable_store_is_initialized_once_and_preserved(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            template = root / "OVMF_VARS.fd"
            writable = root / "state" / "OVMF_VARS.fd"
            template.write_bytes(b"template-state")
            qemu_uefi.prepare_vars(template, writable)
            self.assertEqual(writable.read_bytes(), b"template-state")
            writable.write_bytes(b"original-state")
            qemu_uefi.prepare_vars(template, writable)
            self.assertEqual(writable.read_bytes(), b"original-state")

    def test_fresh_variable_store_isolated_from_persistent_state(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            template = root / "OVMF_VARS.fd"
            persistent = root / "shinu-ovmf-vars.fd"
            template.write_bytes(b"fresh-template")
            persistent.write_bytes(b"existing-user-state")
            fresh = qemu_uefi.create_fresh_vars(template, root)
            try:
                self.assertEqual(fresh.read_bytes(), b"fresh-template")
                self.assertNotEqual(fresh, persistent)
                self.assertEqual(persistent.read_bytes(), b"existing-user-state")
            finally:
                fresh.unlink(missing_ok=True)

    def test_rejects_invalid_existing_variable_store(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            template = root / "OVMF_VARS.fd"
            writable = root / "OVMF_VARS-working.fd"
            template.write_bytes(b"template-state")
            writable.write_bytes(b"bad")
            with self.assertRaises(qemu_uefi.FirmwareError):
                qemu_uefi.prepare_vars(template, writable)

    def test_disk_boot_command_has_no_iso_and_uses_uefi_pflash(self):
        command = qemu_uefi.build_command(
            "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
            Path("OVMF_VARS.fd"), "512M",
        )
        self.assertNotIn("-cdrom", command)
        self.assertEqual(command[command.index("-boot") + 1], "order=c,strict=on")
        self.assertIn("order=c,strict=on", command)
        self.assertTrue(any("readonly=on,file=OVMF_CODE.fd" in item for item in command))
        self.assertTrue(any("file=OVMF_VARS.fd" in item for item in command))
        self.assertEqual(command[command.index("-smp") + 1], str(qemu_uefi.available_host_cpus()))
        self.assertIn("-no-reboot", command)
        self.assertNotIn("-no-shutdown", command)

    def test_interactive_guest_reboot_is_not_disabled(self):
        command = qemu_uefi.build_command(
            "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
            Path("OVMF_VARS.fd"), "512M", allow_guest_reboot=True,
        )
        self.assertNotIn("-no-reboot", command)
        self.assertNotIn("-no-shutdown", command)

    def test_interactive_iso_guest_reboot_is_not_disabled(self):
        with tempfile.TemporaryDirectory() as directory:
            iso = Path(directory) / "shinu.iso"
            iso.write_bytes(b"iso")
            command = qemu_uefi.build_command(
                "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
                Path("OVMF_VARS.fd"), "512M", iso=iso,
                allow_guest_reboot=True,
            )
        self.assertNotIn("-no-reboot", command)
        self.assertNotIn("-no-shutdown", command)

    def test_hybrid_iso_command_selects_cdrom_under_ovmf(self):
        with tempfile.TemporaryDirectory() as directory:
            iso = Path(directory) / "shinu.iso"
            iso.write_bytes(b"iso")
            command = qemu_uefi.build_command(
                "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
                Path("OVMF_VARS.fd"), "512M", qmp=Path("qemu.qmp"), iso=iso,
            )
        self.assertIn("-cdrom", command)
        self.assertEqual(command[command.index("-cdrom") + 1], str(iso))
        self.assertEqual(command[command.index("-boot") + 1], "order=d,strict=on")
        self.assertTrue(any("readonly=on,file=OVMF_CODE.fd" in item for item in command))
        self.assertTrue(any("file=OVMF_VARS.fd" in item for item in command))
        self.assertNotIn("-no-reboot", command)
        self.assertIn("-no-shutdown", command)

    def test_make_run_defaults_to_uefi_and_preserves_explicit_bios_path(self):
        makefile = (Path(__file__).resolve().parents[1] / "Makefile").read_text()
        uefi_target = makefile.split("\nrun:", 1)[1].split("\nrun-bios:", 1)[0]
        bios_target = makefile.split("\nrun-bios:", 1)[1].split("\nclean:", 1)[0]

        self.assertIn("scripts/qemu_uefi.py", uefi_target)
        self.assertIn("--iso", uefi_target)
        self.assertIn("--display", uefi_target)
        self.assertIn("--allow-guest-reboot", uefi_target)
        self.assertIn("--fresh-vars", uefi_target)
        self.assertNotIn("$(QEMU) -machine", uefi_target)
        self.assertIn("$(QEMU) -machine", bios_target)
        self.assertIn("-cdrom $(ISO_IMAGE)", bios_target)
        disk_target = makefile.split("\nrun-disk:", 1)[1].split("\n# The normal interactive ISO", 1)[0]
        self.assertIn("--allow-guest-reboot", disk_target)

    def test_hybrid_iso_must_be_a_regular_file(self):
        with tempfile.TemporaryDirectory() as directory:
            iso = Path(directory) / "missing.iso"
            with self.assertRaises(qemu_uefi.FirmwareError):
                qemu_uefi.build_command(
                    "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
                    Path("OVMF_VARS.fd"), "512M", iso=iso,
                )

    def test_default_display_uses_the_host_default_backend(self):
        command = qemu_uefi.build_command(
            "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
            Path("OVMF_VARS.fd"), "512M", display="default",
        )
        self.assertNotIn("-display", command)

    def test_headless_display_remains_the_build_command_default(self):
        command = qemu_uefi.build_command(
            "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
            Path("OVMF_VARS.fd"), "512M",
        )
        self.assertEqual(command[command.index("-display") + 1], "none")

    def test_auto_cpu_count_respects_process_affinity_and_kernel_limit(self):
        with mock.patch.object(qemu_uefi.os, "sched_getaffinity", return_value=set(range(8))):
            self.assertEqual(qemu_uefi.available_host_cpus(), 8)
        with mock.patch.object(qemu_uefi.os, "sched_getaffinity", return_value=set(range(32))):
            self.assertEqual(qemu_uefi.available_host_cpus(), 16)

    def test_auto_cpu_count_falls_back_when_affinity_is_unavailable(self):
        with mock.patch.object(qemu_uefi.os, "sched_getaffinity", side_effect=OSError):
            with mock.patch.object(qemu_uefi.os, "cpu_count", return_value=6):
                self.assertEqual(qemu_uefi.available_host_cpus(), 6)

    def test_make_run_defaults_to_auto_cpu_detection(self):
        makefile = (Path(__file__).resolve().parents[1] / "Makefile").read_text()
        self.assertIn("QEMU_CPUS ?= auto", makefile)

    def test_cli_cpu_count_is_parsed_as_an_integer(self):
        self.assertEqual(qemu_uefi.parse_cpu_count("4"), 4)
        self.assertEqual(qemu_uefi.parse_cpu_count("auto"), "auto")
        with self.assertRaises(argparse.ArgumentTypeError):
            qemu_uefi.parse_cpu_count("four")

    def test_build_command_accepts_a_bounded_smp_topology(self):
        command = qemu_uefi.build_command(
            "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
            Path("OVMF_VARS.fd"), "512M", cpus=4,
        )
        self.assertEqual(command[command.index("-smp") + 1], "4")

    def test_build_command_rejects_unsupported_cpu_counts(self):
        for cpus in (0, 17):
            with self.subTest(cpus=cpus):
                with self.assertRaises(qemu_uefi.FirmwareError):
                    qemu_uefi.build_command(
                        "qemu-system-x86_64", Path("disk.img"), Path("OVMF_CODE.fd"),
                        Path("OVMF_VARS.fd"), "512M", cpus=cpus,
                    )


if __name__ == "__main__":
    unittest.main()
