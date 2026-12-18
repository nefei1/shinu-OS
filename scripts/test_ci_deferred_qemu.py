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

    def test_userland_deferred_diagnostics_are_explicitly_opt_in(self) -> None:
        self.assert_cli_option(
            "qemu_userland_test.py", "--run-deferred-diagnostics"
        )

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
