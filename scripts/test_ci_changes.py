from __future__ import annotations

import unittest

from ci_changes import classify


class CiChangeClassificationTests(unittest.TestCase):
    def test_empty_change_set_fails_safe_to_full_verification(self) -> None:
        result = classify([])
        self.assertTrue(
            all(
                result[name]
                for name in (
                    "host_tests",
                    "userland_build",
                    "qemu_tests",
                    "uefi_tests",
                )
            )
        )
        self.assertFalse(result["ci_image"])

    def test_whitespace_only_change_set_fails_safe_to_full_verification(self) -> None:
        result = classify(["", "  ", "\\n"])
        self.assertTrue(
            all(
                result[name]
                for name in (
                    "host_tests",
                    "userland_build",
                    "qemu_tests",
                    "uefi_tests",
                )
            )
        )

    def test_documentation_only_changes_skip_expensive_checks(self) -> None:
        result = classify(["README.md", "docs/architecture/overview.md", "LICENSE", "LICENSE.thirdparty"])
        self.assertEqual(
            result,
            {
                "host_tests": False,
                "userland_build": False,
                "qemu_tests": False,
                "uefi_tests": False,
                "ci_image": False,
            },
        )

    def test_kernel_source_runs_all_affected_build_and_runtime_checks(self) -> None:
        result = classify(["src/scheduler.rs"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertTrue(result["qemu_tests"])
        self.assertTrue(result["uefi_tests"])
        self.assertFalse(result["ci_image"])

    def test_host_test_fixture_change_runs_only_host_tests(self) -> None:
        result = classify(["tools/smp-tests/src/lib.rs"])
        self.assertTrue(result["host_tests"])
        self.assertFalse(result["userland_build"])
        self.assertFalse(result["qemu_tests"])
        self.assertFalse(result["uefi_tests"])

    def test_uefi_helper_change_runs_only_uefi_checks(self) -> None:
        result = classify(["scripts/qemu_uefi_disk_test.py"])
        self.assertFalse(result["host_tests"])
        self.assertFalse(result["userland_build"])
        self.assertFalse(result["qemu_tests"])
        self.assertTrue(result["uefi_tests"])

    def test_qemu_helper_change_runs_host_and_qemu_checks(self) -> None:
        result = classify(["scripts/qemu_wait_for_markers.py"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertTrue(result["qemu_tests"])
        self.assertFalse(result["uefi_tests"])

    def test_workflow_changes_run_every_check(self) -> None:
        result = classify([".github/workflows/build.yml"])
        self.assertTrue(
            all(
                result[name]
                for name in (
                    "host_tests",
                    "userland_build",
                    "qemu_tests",
                    "uefi_tests",
                )
            )
        )
        self.assertFalse(result["ci_image"])

    def test_ci_image_input_rebuilds_image_and_runs_every_check(self) -> None:
        result = classify(["Dockerfile.ci"])
        self.assertTrue(
            all(
                result[name]
                for name in (
                    "host_tests",
                    "userland_build",
                    "qemu_tests",
                    "uefi_tests",
                    "ci_image",
                )
            )
        )

    def test_unknown_paths_fail_safe_to_full_verification(self) -> None:
        result = classify(["new-build-input.conf"])
        self.assertTrue(
            all(
                result[name]
                for name in (
                    "host_tests",
                    "userland_build",
                    "qemu_tests",
                    "uefi_tests",
                )
            )
        )

    def test_build_configuration_changes_run_every_check(self) -> None:
        result = classify(["Makefile"])
        self.assertTrue(
            all(result[name] for name in (
                "host_tests", "userland_build", "qemu_tests", "uefi_tests"
            ))
        )

    def test_deletions_and_renames_keep_both_sides_in_scope(self) -> None:
        deleted = classify(["src/removed.rs"])
        renamed = classify(["docs/old-name.md", "src/new-name.rs"])
        self.assertTrue(deleted["qemu_tests"])
        self.assertTrue(renamed["qemu_tests"])
        self.assertTrue(renamed["uefi_tests"])

    def test_mixed_documentation_and_source_changes_run_code_checks(self) -> None:
        result = classify(["README.md", "docs/architecture/overview.md", "abi/syscall.rs"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertTrue(result["qemu_tests"])
        self.assertTrue(result["uefi_tests"])

    def test_userland_validator_change_runs_only_userland_build(self) -> None:
        result = classify(["userland/scripts/validate_elf.py"])
        self.assertFalse(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertFalse(result["qemu_tests"])
        self.assertFalse(result["uefi_tests"])

    def test_qemu_disk_module_and_unit_test_run_host_checks_only(self) -> None:
        for path in ("scripts/qemu_disk.py", "scripts/test_qemu_disk.py"):
            with self.subTest(path=path):
                result = classify([path])
                self.assertTrue(result["host_tests"])
                self.assertFalse(result["userland_build"])
                self.assertFalse(result["qemu_tests"])
                self.assertFalse(result["uefi_tests"])

    def test_uefi_unit_test_files_run_the_uefi_group_only(self) -> None:
        for path in ("scripts/test_qemu_esp.py", "scripts/test_qemu_uefi.py"):
            with self.subTest(path=path):
                result = classify([path])
                self.assertFalse(result["host_tests"])
                self.assertFalse(result["userland_build"])
                self.assertFalse(result["qemu_tests"])
                self.assertTrue(result["uefi_tests"])

    def test_manual_full_run_can_rebuild_the_ci_image_deliberately(self) -> None:
        result = classify([], force_all=True, rebuild_ci_image=True)
        self.assertTrue(all(result.values()))

    def test_diagnostic_targets_select_only_the_required_job_group(self) -> None:
        expected = {
            "host": ("host_tests",),
            "userland-build": ("userland_build",),
            "boot": ("userland_build", "qemu_tests"),
            "exceptions": ("userland_build", "qemu_tests"),
            "input": ("userland_build", "qemu_tests"),
            "filesystem": ("userland_build", "qemu_tests"),
            "virtio": ("userland_build", "qemu_tests"),
            "gpt": ("userland_build", "qemu_tests"),
            "partition-provisioning": ("userland_build", "qemu_tests"),
            "ring3": ("userland_build", "qemu_tests"),
            "userland-fallback": ("userland_build", "qemu_tests"),
            "interactive-first-boot": ("userland_build", "qemu_tests"),
            "uefi": ("uefi_tests",),
        }
        for target, enabled in expected.items():
            with self.subTest(target=target):
                result = classify(["src/kernel.rs"], diagnostic_target=target)
                self.assertEqual(
                    {name for name in ("host_tests", "userland_build", "qemu_tests", "uefi_tests") if result[name]},
                    set(enabled),
                )
                self.assertFalse(result["ci_image"])

    def test_diagnostic_target_can_rebuild_ci_image_without_enabling_other_groups(self) -> None:
        result = classify([], diagnostic_target="ring3", rebuild_ci_image=True)
        self.assertTrue(result["ci_image"])
        self.assertTrue(result["userland_build"])
        self.assertTrue(result["qemu_tests"])
        self.assertFalse(result["host_tests"])
        self.assertFalse(result["uefi_tests"])

    def test_unknown_diagnostic_target_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            classify([], diagnostic_target="not-a-target")


if __name__ == "__main__":
    unittest.main()
