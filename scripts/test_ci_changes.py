from __future__ import annotations

import unittest

from ci_changes import CHECKS, QEMU_TARGETS, classify


class CiChangeClassificationTests(unittest.TestCase):
    def assert_qemu_targets(self, result: dict[str, bool], *targets: str) -> None:
        self.assertEqual(
            {target for target in QEMU_TARGETS if result[f"qemu_{target.replace('-', '_')}"]},
            set(targets),
        )
        self.assertEqual(result["qemu_tests"], bool(targets))

    def test_empty_change_set_fails_safe_to_full_verification(self) -> None:
        result = classify([])
        self.assertTrue(all(result[name] for name in CHECKS))
        self.assertFalse(result["ci_image"])

    def test_whitespace_only_change_set_fails_safe_to_full_verification(self) -> None:
        result = classify(["", "  ", "\\t"])
        self.assertTrue(all(result[name] for name in CHECKS))

    def test_documentation_only_changes_skip_expensive_checks(self) -> None:
        result = classify(["README.md", "docs/architecture/overview.md", "LICENSE"])
        self.assertFalse(any(result.values()))

    def test_kernel_source_runs_full_runtime_coverage(self) -> None:
        result = classify(["src/scheduler.rs"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertTrue(result["uefi_tests"])
        self.assert_qemu_targets(result, *QEMU_TARGETS)

    def test_abi_changes_run_full_runtime_coverage(self) -> None:
        result = classify(["abi/window.rs"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertTrue(result["uefi_tests"])
        self.assert_qemu_targets(result, *QEMU_TARGETS)

    def test_host_test_fixture_change_runs_only_host_tests(self) -> None:
        result = classify(["tools/smp-tests/src/lib.rs"])
        self.assertTrue(result["host_tests"])
        self.assertFalse(result["userland_build"])
        self.assertFalse(result["uefi_tests"])
        self.assert_qemu_targets(result)

    def test_uefi_helper_change_runs_only_uefi_checks(self) -> None:
        result = classify(["scripts/qemu_uefi_disk_test.py"])
        self.assertFalse(result["host_tests"])
        self.assertFalse(result["userland_build"])
        self.assertTrue(result["uefi_tests"])
        self.assert_qemu_targets(result)

    def test_common_qemu_runner_change_runs_all_qemu_checks(self) -> None:
        result = classify(["scripts/qemu_wait_for_markers.py"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertFalse(result["uefi_tests"])
        self.assert_qemu_targets(result, *QEMU_TARGETS)

    def test_ring3_runner_change_runs_only_ring3_integration(self) -> None:
        result = classify(["scripts/qemu_userland_test.py"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertFalse(result["uefi_tests"])
        self.assert_qemu_targets(result, "ring3")

    def test_window_system_changes_run_only_ring3_integration(self) -> None:
        for path in (
            "userland/src/window.rs",
            "userland/src/bin/desktop.rs",
            "userland/src/bin/terminal.rs",
            "userland/src/terminal.rs",
            "userland/src/keyboard_layout.rs",
            "userland/src/bin/test.rs",
        ):
            with self.subTest(path=path):
                result = classify([path])
                self.assertTrue(result["host_tests"])
                self.assertTrue(result["userland_build"])
                self.assertFalse(result["uefi_tests"])
                self.assert_qemu_targets(result, "ring3")

    def test_other_userland_changes_run_shell_and_desktop_integration(self) -> None:
        result = classify(["userland/src/bin/sh.rs"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertFalse(result["uefi_tests"])
        self.assert_qemu_targets(
            result, "filesystem", "ring3", "userland-fallback",
            "interactive-first-boot",
        )

    def test_userland_validator_change_runs_only_userland_build(self) -> None:
        result = classify(["userland/scripts/validate_elf.py"])
        self.assertFalse(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertFalse(result["uefi_tests"])
        self.assert_qemu_targets(result)

    def test_qemu_disk_module_and_unit_test_run_host_checks_only(self) -> None:
        for path in ("scripts/qemu_disk.py", "scripts/test_qemu_disk.py"):
            with self.subTest(path=path):
                result = classify([path])
                self.assertTrue(result["host_tests"])
                self.assertFalse(result["userland_build"])
                self.assert_qemu_targets(result)

    def test_uefi_unit_test_files_run_the_uefi_group_only(self) -> None:
        for path in ("scripts/test_qemu_esp.py", "scripts/test_qemu_uefi.py"):
            with self.subTest(path=path):
                result = classify([path])
                self.assertFalse(result["host_tests"])
                self.assertFalse(result["userland_build"])
                self.assertTrue(result["uefi_tests"])
                self.assert_qemu_targets(result)

    def test_workflow_changes_run_every_check(self) -> None:
        result = classify([".github/workflows/build.yml"])
        self.assertTrue(all(result[name] for name in CHECKS))
        self.assertFalse(result["ci_image"])

    def test_ci_image_input_rebuilds_image_and_runs_every_check(self) -> None:
        result = classify(["Dockerfile.ci"])
        self.assertTrue(all(result.values()))

    def test_unknown_paths_fail_safe_to_full_verification(self) -> None:
        result = classify(["new-build-input.conf"])
        self.assertTrue(all(result[name] for name in CHECKS))

    def test_build_configuration_changes_run_every_check(self) -> None:
        result = classify(["Makefile"])
        self.assertTrue(all(result[name] for name in CHECKS))

    def test_deletions_and_renames_keep_both_sides_in_scope(self) -> None:
        deleted = classify(["src/removed.rs"])
        renamed = classify(["docs/old-name.md", "src/new-name.rs"])
        self.assert_qemu_targets(deleted, *QEMU_TARGETS)
        self.assert_qemu_targets(renamed, *QEMU_TARGETS)
        self.assertTrue(renamed["uefi_tests"])

    def test_mixed_documentation_and_source_changes_run_code_checks(self) -> None:
        result = classify(["README.md", "docs/architecture/overview.md", "abi/syscall.rs"])
        self.assertTrue(result["host_tests"])
        self.assertTrue(result["userland_build"])
        self.assertTrue(result["uefi_tests"])
        self.assert_qemu_targets(result, *QEMU_TARGETS)

    def test_manual_full_run_can_rebuild_the_ci_image_deliberately(self) -> None:
        result = classify([], force_all=True, rebuild_ci_image=True)
        self.assertTrue(all(result.values()))

    def test_diagnostic_targets_select_only_the_required_job_group(self) -> None:
        for target in ("host", "userland-build", *QEMU_TARGETS, "uefi"):
            with self.subTest(target=target):
                result = classify(["src/kernel.rs"], diagnostic_target=target)
                if target == "host":
                    self.assertTrue(result["host_tests"])
                    self.assertFalse(result["userland_build"])
                    self.assert_qemu_targets(result)
                elif target == "userland-build":
                    self.assertTrue(result["userland_build"])
                    self.assert_qemu_targets(result)
                elif target == "uefi":
                    self.assertTrue(result["uefi_tests"])
                    self.assert_qemu_targets(result)
                else:
                    self.assertTrue(result["userland_build"])
                    self.assert_qemu_targets(result, target)
                self.assertFalse(result["ci_image"])

    def test_diagnostic_target_can_rebuild_ci_image_without_other_groups(self) -> None:
        result = classify([], diagnostic_target="ring3", rebuild_ci_image=True)
        self.assertTrue(result["ci_image"])
        self.assertTrue(result["userland_build"])
        self.assert_qemu_targets(result, "ring3")
        self.assertFalse(result["host_tests"])
        self.assertFalse(result["uefi_tests"])

    def test_unknown_diagnostic_target_is_rejected(self) -> None:
        with self.assertRaises(ValueError):
            classify([], diagnostic_target="not-a-target")


if __name__ == "__main__":
    unittest.main()
