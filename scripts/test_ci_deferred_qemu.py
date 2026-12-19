from __future__ import annotations

import subprocess
import sys
import unittest
from pathlib import Path


SCRIPTS = Path(__file__).resolve().parent


class DeferredQemuSelectionTests(unittest.TestCase):
    def assert_cli_option(self, script: str, option: str) -> None:
        result = subprocess.run(
            [sys.executable, str(SCRIPTS / script), "--help"],
            check=True,
            capture_output=True,
            text=True,
        )
        self.assertIn(option, result.stdout)

    def test_userland_reliability_diagnostics_are_mandatory(self) -> None:
        result = subprocess.run(
            [sys.executable, str(SCRIPTS / "qemu_userland_test.py"), "--help"],
            check=True,
            capture_output=True,
            text=True,
        )
        self.assertNotIn("--run-deferred-diagnostics", result.stdout)

        source = (SCRIPTS / "qemu_userland_test.py").read_text()
        for marker in (
            "SHINU_VIRTIO_NOTIFICATION_FAILURE_RESET_RELEASE_OK",
            "SHINU_VIRTIO_INVALID_COMPLETION_RESET_RELEASE_OK",
            "SHINU_VIRTIO_REQUEST_FAULT_INJECTION_OK",
        ):
            with self.subTest(marker=marker):
                self.assertIn(marker, source)
        self.assertIn("if not args.tlb_timeout_test:", source)

        for command in (
            'type_text(stream, "capacity")',
            'type_text(stream, "test pipe-resource-selftest")',
            'type_text(stream, "test virtio-io-stress")',
        ):
            with self.subTest(command=command):
                self.assertIn(command, source)

    def test_virtio_fault_injection_isolated_to_dedicated_fixture(self) -> None:
        repository = SCRIPTS.parent
        dedicated_config = (repository / "limine-virtio-blk-test.conf").read_text()
        timeout_config = (repository / "limine-virtio-fault-test.conf").read_text()
        normal_config = (repository / "limine.conf").read_text()
        main_source = (repository / "src" / "main.rs").read_text()

        self.assertIn("cmdline: shinu.block-test=1 shinu.vfs-test=1 shinu.virtio-fault-injection-test=1", dedicated_config)
        self.assertNotIn("kernel_cmdline:", dedicated_config)
        self.assertNotIn("shinu.virtio-fault-injection-test=1", timeout_config)
        self.assertIn("shinu.virtio-request-timeout-test=1", timeout_config)
        self.assertNotIn("shinu.virtio-fault-injection-test=1", normal_config)
        self.assertIn("virtio_request_fault_injection_test_requested()", main_source)

    def test_managed_bundle_recovery_is_explicitly_opt_in(self) -> None:
        self.assert_cli_option(
            "qemu_interactive_provision_test.py",
            "--run-managed-bundle-recovery",
        )

    def test_uefi_deferred_diagnostics_are_explicitly_opt_in(self) -> None:
        self.assert_cli_option(
            "qemu_uefi_disk_test.py", "--run-deferred-diagnostics"
        )


if __name__ == "__main__":
    unittest.main()
