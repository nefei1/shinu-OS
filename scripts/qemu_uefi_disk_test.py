#!/usr/bin/env python3
"""Verify guest-originated UEFI reset and shutdown under OVMF."""

from __future__ import annotations

import argparse
import hashlib
import json
import select
import subprocess
import tempfile
import time
from pathlib import Path

import qemu_disk
import qemu_esp
import qemu_interactive_provision_test as interactive
import qemu_uefi


PENDING_QMP_EVENTS: list[dict] = []
DIAGNOSTICS_DIR: Path | None = None
DIAGNOSTIC_SEQUENCE = 0


def qmp_command(stream, command: str, arguments: dict | None = None) -> dict:
    payload = {"execute": command}
    if arguments is not None:
        payload["arguments"] = arguments
    stream.write((json.dumps(payload) + "\r\n").encode())
    while True:
        response = json.loads(stream.readline())
        if "event" in response:
            PENDING_QMP_EVENTS.append(response)
            continue
        if "return" in response:
            return response["return"]
        if "error" in response:
            raise RuntimeError(f"QMP {command} failed: {response['error']}")


def press_key(stream, key: str) -> None:
    qmp_command(
        stream, "send-key",
        {"keys": [{"type": "qcode", "data": key}], "hold-time": 80},
    )


def type_text(stream, text: str) -> None:
    mapping = {" ": "spc", "/": "slash", ".": "dot", "-": "minus", "'": "apostrophe"}
    shifted_keys = {"|": "backslash", "&": "7", "!": "1", "_": "minus"}
    for character in text:
        shifted_key = shifted_keys.get(character)
        if shifted_key is not None:
            qmp_command(
                stream, "send-key",
                {"keys": [
                    {"type": "qcode", "data": "shift"},
                    {"type": "qcode", "data": shifted_key},
                ], "hold-time": 80},
            )
        else:
            press_key(stream, mapping.get(character, character))
        # QMP acknowledges send-key before the guest has necessarily consumed it.
        # Pace keystrokes like qemu_interactive_provision_test.type_text so
        # long shell commands cannot overrun the guest's input processing.
        time.sleep(0.025)


def wait_for_qmp_event(connection, stream, event_name: str, timeout: float,
                       guest: bool | None = None) -> dict:
    deadline = time.monotonic() + timeout
    while True:
        for index, event in enumerate(PENDING_QMP_EVENTS):
            if event.get("event") == event_name:
                del PENDING_QMP_EVENTS[index]
                data = event.get("data", {})
                if guest is not None and data.get("guest") is not guest:
                    raise AssertionError(
                        f"QMP {event_name} was not guest-originated: {event!r}"
                    )
                return event

        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f"QMP event {event_name} was not observed before deadline")
        readable, _, _ = select.select([connection], [], [], min(remaining, 0.5))
        if not readable:
            continue
        line = stream.readline()
        if not line:
            raise RuntimeError(f"QMP disconnected while waiting for {event_name}")
        response = json.loads(line)
        if "event" in response:
            if response.get("event") == event_name:
                data = response.get("data", {})
                if guest is not None and data.get("guest") is not guest:
                    raise AssertionError(
                        f"QMP {event_name} was not guest-originated: {response!r}"
                    )
                return response
            PENDING_QMP_EVENTS.append(response)
        elif "error" in response:
            raise RuntimeError(f"unexpected QMP error while waiting for {event_name}: {response['error']}")


def hash_esp(image: Path, offset: int, size: int) -> str:
    digest = hashlib.sha256()
    remaining = size
    with image.open("rb") as stream:
        stream.seek(offset)
        while remaining:
            chunk = stream.read(min(1024 * 1024, remaining))
            if not chunk:
                raise RuntimeError("disk image was truncated while hashing the ESP")
            digest.update(chunk)
            remaining -= len(chunk)
    return digest.hexdigest()


def run_boot(
    qemu: str,
    image: Path,
    code: Path,
    vars_image: Path,
    directory: Path,
    name: str,
    steps: tuple[tuple, ...],
    final_markers: tuple[str, ...],
    timeout: float,
    cpus: int,
    iso: Path | None = None,
    expected_events: dict[str, str] | None = None,
) -> str:
    log = directory / f"{name}.serial.log"
    qmp = directory / f"{name}.qmp"
    debug = directory / f"{name}.debug.log"
    command = qemu_uefi.build_command(
        qemu, image, code, vars_image, "512M", f"file:{log}", qmp, cpus=cpus, iso=iso
    )
    if "-no-reboot" in command:
        raise AssertionError("QMP power tests must allow guest-initiated resets")
    if iso is None and "-cdrom" in command:
        raise AssertionError("direct-disk QEMU command unexpectedly references an ISO")
    if iso is not None and "-cdrom" not in command:
        raise AssertionError("hybrid ISO QEMU command did not attach the ISO")
    with debug.open("wb") as debug_file:
        process = subprocess.Popen(
            command, stdout=subprocess.DEVNULL, stderr=debug_file
        )
    connection = None
    PENDING_QMP_EVENTS.clear()
    try:
        # connect_qmp performs QMP capability negotiation before returning.
        connection, stream = interactive.connect_qmp(qmp, process, debug, min(timeout, 30))
        for step in steps:
            if len(step) == 4:
                wait_markers, input_text, expected_markers, event_name = step
            else:
                wait_markers, input_text, expected_markers = step
                event_name = (expected_events or {}).get(input_text)
            interactive.wait_for_log(log, wait_markers, timeout)
            # The prompt is printed immediately before the shell re-enters its
            # blocking TTY read. Let that reader become active before QMP input.
            time.sleep(0.1)
            before = log.read_text(errors="replace") if log.exists() else ""
            previous = {marker: before.count(marker) for marker in expected_markers}
            if event_name is not None:
                # Events from boot/setup are not evidence for the command about
                # to be issued; only events observed after this point count.
                PENDING_QMP_EVENTS.clear()
            type_text(stream, input_text)
            press_key(stream, "ret")

            if event_name is not None:
                try:
                    wait_for_qmp_event(connection, stream, event_name, timeout, guest=True)
                except (TimeoutError, RuntimeError, AssertionError) as error:
                    def diagnostic_tail(path: Path) -> str:
                        if not path.exists():
                            return "<log file was not created>"
                        lines = path.read_text(errors="replace").splitlines()
                        return "\n".join(lines[-120:])

                    raise RuntimeError(
                        f"{name}: command {input_text!r} did not produce the expected "
                        f"guest QMP event {event_name}: {error}\n"
                        f"--- serial log tail ({log}) ---\n{diagnostic_tail(log)}\n"
                        f"--- QEMU debug log tail ({debug}) ---\n{diagnostic_tail(debug)}"
                    ) from error
                if event_name == "SHUTDOWN":
                    wait_for_qmp_event(connection, stream, "STOP", timeout)
                    status = qmp_command(stream, "query-status")
                    if status.get("running") is not False:
                        raise AssertionError(
                            f"guest shutdown event did not leave QEMU stopped: {status!r}"
                        )
                    return log.read_text(errors="replace") if log.exists() else ""

            if expected_markers:
                interactive.wait_for_log_occurrences(log, expected_markers, previous, timeout)

        if final_markers:
            return interactive.wait_for_log(log, final_markers, timeout)
        return log.read_text(errors="replace") if log.exists() else ""
    finally:
        try:
            if connection is not None:
                connection.close()
        finally:
            if process.poll() is None:
                try:
                    process.terminate()
                except ProcessLookupError:
                    pass
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                try:
                    process.kill()
                except ProcessLookupError:
                    pass
                process.wait(timeout=5)

        if DIAGNOSTICS_DIR is not None:
            global DIAGNOSTIC_SEQUENCE
            DIAGNOSTIC_SEQUENCE += 1
            for source in (log, debug):
                if source.is_file():
                    destination = DIAGNOSTICS_DIR / f"{DIAGNOSTIC_SEQUENCE:04d}-{source.name}"
                    destination.write_bytes(source.read_bytes())


def assert_smp_markers(log: str, cpus: int, boot_name: str) -> None:
    expected = (
        f"SHINU_SMP_DISCOVERED_CPUS={cpus}",
        f"SHINU_SMP_ONLINE_CPUS={cpus}",
        f"SHINU_SMP_IPI_ACKS={cpus - 1}",
        "SHINU_SMP_DISCOVERY_READY",
        "SHINU_SMP_READY",
    )
    for marker in expected:
        if marker not in log:
            raise AssertionError(f"{boot_name} did not emit expected SMP marker: {marker}")
    if cpus > 1 and "SHINU_SMP_USER_SHELL_AP=1" not in log:
        raise AssertionError(f"{boot_name} did not run the initial user shell on an AP")


def assert_boot_markers(log: str, boot_name: str) -> None:
    if (
        "SHINU_POWER_FATAL_RESULT_HANDOFF_TIMEOUT" in log
        and "worker-result-timeout" not in boot_name
    ):
        raise AssertionError("a normal power scenario exceeded the pre-firmware result deadline")
    for marker in (
        "SHINU_KERNEL_READY",
        "SHINU_UEFI_RUNTIME_DISCOVERY_READY",
        "SHINU_UEFI_RUNTIME_MAPPING_READY",
        "SHINU_UEFI_RESET_SYSTEM_READY",
        "SHINU_VFS_JFS_READY",
        "SHINU_USER_SHELL_STARTED",
        "SHINU_USER_SHELL_READY",
        "SHINU_POWER_WORKER_BSP_PINNED=1",
        "SHINU_MEMORY_ALLOC_FAILURE_ROLLBACK_OK",
        "SHINU_PAGE_TABLE_ALLOC_FAILURE_ROLLBACK_OK",
        "SHINU_ELF_ALLOC_FAILURE_ROLLBACK_OK",
        "SHINU_TASK_SLOT_QUARANTINE_OK",
        "SHINU_VIRTIO_DMA_OWNERSHIP_OK",
    ):
        if marker not in log:
            raise AssertionError(
                f"{boot_name} did not emit {marker}; serial log tail:\n{log[-12000:]}"
            )
    if not any(
        marker in log
        for marker in (
            "SHINU_USERLAND_BOOTSTRAP_INSTALLED",
            "SHINU_USERLAND_BOOTSTRAP_ALREADY_INSTALLED",
        )
    ):
        raise AssertionError(f"{boot_name} did not complete userland bootstrap")
    if not any(
        name in boot_name
        for name in (
            "worker-unavailable",
            "worker-handoff-timeout",
            "unsupported-firmware",
        )
    ) and "SHINU_POWER_WORKER_RUNNING_ON_BSP=1" not in log:
        raise AssertionError(f"{boot_name} did not execute the firmware worker on the BSP")


def assert_user_requester_cpu(log: str, cpus: int, name: str) -> None:
    marker = (
        "SHINU_POWER_REQUESTER_ON_AP=1"
        if cpus > 1
        else "SHINU_POWER_REQUESTER_ON_BSP=1"
    )
    if marker not in log:
        raise AssertionError(
            f"{name} did not issue its user power request from the expected CPU"
        )


def assert_kernel_requester_bsp(log: str, name: str) -> None:
    if "SHINU_POWER_REQUESTER_ON_BSP=1" not in log:
        raise AssertionError(f"{name} did not issue its kernel power request from the BSP")


def run_user_power_scenario(
    qemu: str, image: Path, code: Path, vars_image: Path, directory: Path,
    name: str, cpus: int, timeout: float, iso: Path | None = None,
    run_deferred_diagnostics: bool = False,
) -> str:
    # This QEMU test uses a bounded shell input line; each scenario has
    # an isolated disk, so short root paths avoid overflowing that line.
    rename_source = "/rs"
    rename_target = "/rt"
    steps = [
        (("Enter size in whole GiB",), "1",
         ("Type 'yes' to commit partition metadata and format",)),
        (("Type 'yes' to commit partition metadata and format",), "yes",
         ("SHINU_USER_SHELL_READY",)),
        (("SHINU_USER_SHELL_READY", "shinu$ "), "cd /bin/sh.elf",
         ("cd: unable to change directory (errno -20)", "shinu$ ")),
        (("shinu$ ",), "pwd", ("\n/\n",)),
    ]
    if run_deferred_diagnostics:
        steps.extend([
            (("shinu$ ",), "test pipe-resource-selftest",
             ("SHINU_PIPE_RESOURCE_SELFTEST_OK", "exit status: 0")),
            (("shinu$ ",), "capacity",
             ("SHINU_USERLAND_CAPACITY_LIMIT_OK",
              "SHINU_USERLAND_CAPACITY_OPTIONS_LIMIT_OK",
              "SHINU_USERLAND_CAPACITY_SLOT_REUSE_OK", "exit status: 0")),
        ])
    steps.extend([
        (("shinu$ ",), f"touch {rename_source}", ("shinu$ ",)),
        (("shinu$ ",), f"write {rename_source} rename-payload", ("shinu$ ",)),
        (("shinu$ ",), f"mv {rename_source} {rename_target}", ("shinu$ ",)),
        (("shinu$ ",), f"cat {rename_source}",
         ("cat: unable to open file (errno -2)",)),
        (("shinu$ ",), f"cat {rename_target}", ("rename-payload",)),
        (("shinu$ ",), f"write /var/lib/shinu/{name}-persistent durable",
         ("shinu$ ",)),
        (("shinu$ ",), "reboot",
         ("SHINU_KERNEL_READY", "SHINU_USER_SHELL_READY")),
        (("SHINU_USER_SHELL_READY", "shinu$ "), f"cat /var/lib/shinu/{name}-persistent",
         ("durable",)),
        (("shinu$ ",), f"cat {rename_target}",
         ("rename-payload",)),
        (("shinu$ ",), "poweroff", ()),
    ])
    log = run_boot(
        qemu, image, code, vars_image, directory, name, steps, (), timeout, cpus,
        iso=iso, expected_events={"reboot": "RESET", "poweroff": "SHUTDOWN"},
    )
    assert_smp_markers(log, cpus, name)
    assert_user_requester_cpu(log, cpus, name)
    assert_boot_markers(log, name)
    if log.count("SHINU_KERNEL_READY") < 2 or log.count("SHINU_USER_SHELL_READY") < 2:
        raise AssertionError(f"{name} did not reach a fresh user-shell boot after guest reset")
    if "durableshinu$ " not in log:
        raise AssertionError(
            f"{name} did not preserve the exact user-file bytes across guest reset"
        )
    if log.count("rename-payload") < 2:
        raise AssertionError(
            f"{name} did not preserve the renamed JFS file across guest reset"
        )
    if log.count("SHINU_VFS_JFS_PROVISIONED") != 1:
        raise AssertionError(f"{name} repeated first-run provisioning after guest reset")
    return log


def run_ap_safe_point_scenario(
    qemu: str, loader: Path, kernel: Path, base_config: Path,
    code: Path, vars_template: Path, directory: Path, fault: str,
    expected_marker: str, timeout: float,
    run_deferred_diagnostics: bool = False,
) -> str:
    config = write_fault_config(base_config, directory / f"{fault}.conf", fault)
    image = directory / f"{fault}.img"
    qemu_disk.ensure_disk_image(image, 8, 512)
    qemu_disk.validate_existing_image(image)
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / f"{fault}-vars.fd"
    qemu_uefi.prepare_vars(vars_template, vars_image)
    offset, esp_size, _ = qemu_esp._read_gpt(image)
    esp_before = hash_esp(image, offset, esp_size)

    name = f"power-{fault}"
    log = run_user_power_scenario(
        qemu, image, code, vars_image, directory, name, 4, timeout,
        run_deferred_diagnostics=run_deferred_diagnostics,
    )
    if log.count("SHINU_POWER_AP_SAFE_POINT_TEST_TASKS_READY=1") < 2:
        raise AssertionError(f"{fault} did not initialize its AP test task on both boots")
    if log.count(expected_marker) < 2:
        raise AssertionError(f"{fault} did not defer AP quiescence at the expected safe point")
    qemu_disk.validate_existing_image(image)
    offset, esp_size, _ = qemu_esp._read_gpt(image)
    if hash_esp(image, offset, esp_size) != esp_before:
        raise AssertionError(f"{fault} modified the EFI System Partition")
    return log


def run_fat32_root_power_scenario(
    qemu: str, loader: Path, kernel: Path, base_config: Path,
    code: Path, vars_template: Path, directory: Path, timeout: float,
) -> str:
    fault = "flush-unsupported"
    config = write_fault_config(base_config, directory / "fat32-root.conf", fault)
    image = directory / "fat32-root-power.img"
    qemu_disk.ensure_fat32_root_image(image, 8, 512)
    qemu_disk.validate_fat32_root_image(image)
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / "fat32-root-power-vars.fd"
    qemu_uefi.prepare_vars(vars_template, vars_image)
    offset, esp_size, _ = qemu_esp._read_gpt(image)
    esp_before = hash_esp(image, offset, esp_size)

    steps = (
        (("SHINU_RECOVERY_CONSOLE_READY", "shinu> "),
         "write /pwrtest.txt fat32persisted",
         ("SHINU_SHELL_WRITE_OK", "shinu> ")),
        (("shinu> ",), "reboot",
         (
             "Power transition failed: " + POWER_ERROR_MESSAGES[-95001],
             "SHINU_POWER_ADMISSION_OPEN=1",
             "shinu> ",
         )),
        (("shinu> ",), "reboot",
         ("SHINU_KERNEL_READY", "SHINU_RECOVERY_CONSOLE_READY", "shinu> "), "RESET"),
        (("SHINU_RECOVERY_CONSOLE_READY", "shinu> "), "cat /pwrtest.txt",
         ("fat32persisted", "shinu> ")),
    )
    name = "fat32-root-power-durability"
    log = run_boot(
        qemu, image, code, vars_image, directory, name,
        steps, (), timeout, 1,
    )
    assert_smp_markers(log, 1, name)
    assert_kernel_requester_bsp(log, name)
    if log.count("SHINU_KERNEL_READY") < 2:
        raise AssertionError("FAT32 root power test did not reboot successfully")
    if log.count("SHINU_VFS_FAT32_READY") < 2:
        raise AssertionError("kernel did not mount the FAT32 root on both boots")
    if "SHINU_POWER_ADMISSION_OPEN=1" not in log:
        raise AssertionError("failed FAT32-root flush did not reopen admission")
    if "fat32persisted\nSHINU_SHELL_CAT_OK\n" not in log:
        raise AssertionError("FAT32 root file bytes changed across the successful guest reset")
    qemu_disk.validate_fat32_root_image(image)
    offset, esp_size, _ = qemu_esp._read_gpt(image)
    if hash_esp(image, offset, esp_size) != esp_before:
        raise AssertionError("FAT32-root power transition modified the EFI System Partition")
    return log


def run_recovery_power_scenario(
    qemu: str, image: Path, code: Path, vars_image: Path, directory: Path,
    name: str, cpus: int, timeout: float, iso: Path | None = None,
) -> str:
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "exit",
         ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
        (("SHINU_RECOVERY_CONSOLE_READY",), "reboot",
         ("SHINU_KERNEL_READY", "SHINU_USER_SHELL_READY")),
        (("SHINU_USER_SHELL_READY", "shinu$ "), "exit",
         ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
        (("SHINU_RECOVERY_CONSOLE_READY",), "poweroff", ()),
    )
    log = run_boot(
        qemu, image, code, vars_image, directory, name, steps, (), timeout, cpus,
        iso=iso, expected_events={"reboot": "RESET", "poweroff": "SHUTDOWN"},
    )
    assert_smp_markers(log, cpus, name)
    assert_kernel_requester_bsp(log, name)
    assert_boot_markers(log, name)
    if log.count("SHINU_KERNEL_READY") < 2 or log.count("SHINU_RECOVERY_CONSOLE_READY") < 2:
        raise AssertionError(f"{name} did not reboot through the recovery shell")
    return log


def run_recovery_fault_scenario(
    qemu: str, image: Path, loader: Path, kernel: Path, base_config: Path,
    code: Path, template: Path, directory: Path, fault: str,
    error_message: str, cpus: int, timeout: float,
) -> str:
    config = write_fault_config(base_config, directory / f"recovery-power-{fault}.conf", fault)
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / f"recovery-power-{fault}-vars.fd"
    qemu_uefi.prepare_vars(template, vars_image)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "exit",
         ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY")),
        (("SHINU_RECOVERY_CONSOLE_READY",), "reboot",
         (error_message, "shinu> ")),
        (("shinu> ",), "reboot",
         ("SHINU_KERNEL_READY", "SHINU_USER_SHELL_READY"), "RESET"),
    )
    name = f"power-recovery-fault-{fault}"
    log = run_boot(
        qemu, image, code, vars_image, directory, name,
        steps, (), timeout, cpus,
    )
    if "SHINU_POWER_FAULT_INJECTION_REQUESTED=1" not in log:
        raise AssertionError(f"{fault} recovery-shell test did not arm its fault injection")
    if "SHINU_RECOVERY_REASON=USER_SHELL_EXITED" not in log:
        raise AssertionError("recovery-shell fault test did not reach the privileged console")
    if error_message not in log:
        raise AssertionError("recovery shell did not return the same typed power error")
    if "SHINU_POWER_ADMISSION_OPEN=1" not in log:
        raise AssertionError("recovery-shell failure did not restore process/storage admission")
    assert_smp_markers(log, cpus, name)
    assert_kernel_requester_bsp(log, name)
    assert_boot_markers(log, name)
    if log.count("SHINU_KERNEL_READY") < 2:
        raise AssertionError(
            "recovery shell did not recover and complete the subsequent guest reset"
        )
    return log


def run_flush_completion_timeout_scenario(
    qemu: str, image: Path, loader: Path, kernel: Path, base_config: Path,
    code: Path, template: Path, directory: Path, cpus: int, timeout: float,
) -> str:
    fault = "flush-timeout"
    config = write_fault_config(
        base_config, directory / "power-flush-completion-timeout.conf", fault
    )
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / "power-flush-completion-timeout-vars.fd"
    qemu_uefi.prepare_vars(template, vars_image)
    error_marker = power_error_marker(-110003)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "reboot",
         (error_marker, "shinu$ ")),
        ((error_marker, "shinu$ "), "echo power-shell-still-usable",
         ("power-shell-still-usable", "shinu$ ")),
    )
    name = "power-flush-completion-timeout"
    log = run_boot(
        qemu, image, code, vars_image, directory, name,
        steps, (), timeout, cpus,
    )
    if "SHINU_POWER_FAULT_INJECTION_REQUESTED=1" not in log:
        raise AssertionError("flush completion-timeout test did not arm its fault injection")
    if "SHINU_POWER_ADMISSION_GATES_CLOSED=1" not in log:
        raise AssertionError("storage admission was not closed before the flush request")
    if "SHINU_POWER_ADMISSION_GATE_FAILURE" in log:
        raise AssertionError("an admission gate remained open during the flush request")
    if log.count("SHINU_KERNEL_READY") != 1:
        raise AssertionError("flush completion timeout unexpectedly entered firmware")
    if "SHINU_POWER_FATAL_RESULT_HANDOFF_TIMEOUT" in log:
        raise AssertionError("bounded result handoff unexpectedly became fatal")
    if "SHINU_POWER_ADMISSION_OPEN=1" not in log:
        raise AssertionError("flush completion failure did not restore process/storage admission")
    if "SHINU_POWER_FLUSH_TIMEOUT_BEFORE_AP_QUIESCENCE=1" not in log:
        raise AssertionError("flush timeout occurred after AP quiescence began")
    assert_smp_markers(log, cpus, name)
    assert_user_requester_cpu(log, cpus, name)
    assert_boot_markers(log, name)
    return log


def run_active_process_scenario(
    qemu: str, image: Path, code: Path, vars_image: Path, directory: Path,
    cpus: int, timeout: float,
) -> str:
    active_error = power_error_marker(-17)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "test power-probe-child | test pipe-copy",
         ("SHINU_POWER_CHILD_UNAUTHORIZED=1", "SHINU_POWER_CHILD_DONE=1", "shinu$ ")),
        (("shinu$ ",), "test power-probe-child &",
         ("SHINU_POWER_CHILD_UNAUTHORIZED=1", "shinu$ ")),
        (("SHINU_POWER_CHILD_UNAUTHORIZED=1",), "reboot",
         (active_error, "shinu$ "), None),
        ((active_error,), "wait", ("shinu$ ",)),
        (("shinu$ ",), "reboot",
         ("SHINU_KERNEL_READY", "SHINU_USER_SHELL_READY"), "RESET"),
    )
    log = run_boot(
        qemu, image, code, vars_image, directory, "direct-disk-active-child",
        steps, (), timeout, cpus,
    )
    if log.count("SHINU_POWER_CHILD_UNAUTHORIZED=1") < 2:
        raise AssertionError("pipeline/background child unexpectedly received power-transition authority")
    if log.count("SHINU_POWER_CHILD_DONE=1") < 2:
        raise AssertionError("pipeline/background child did not finish before the parent retried")
    if "SHINU_POWER_CHILD_AUTHORIZATION_FAILED" in log:
        raise AssertionError("a child process unexpectedly received power-transition authority")
    if "SHINU_POWER_ADMISSION_OPEN=1" not in log:
        raise AssertionError("active-process refusal did not leave admission open")
    assert_smp_markers(log, cpus, "direct-disk-active-child")
    assert_user_requester_cpu(log, cpus, "direct-disk-active-child")
    assert_boot_markers(log, "direct-disk-active-child")
    if log.count("SHINU_KERNEL_READY") < 2:
        raise AssertionError("parent shell did not recover and complete the subsequent guest reset")
    return log


def write_fault_config(source: Path, destination: Path, fault: str) -> Path:
    text = source.read_text()
    if "cmdline:" in text:
        raise RuntimeError("power fault test requires a base Limine config without cmdline")
    destination.write_text(text.rstrip() + f"\ncmdline: shinu.power-test={fault}\n")
    return destination


POWER_ERROR_MESSAGES = {
    -95: "UEFI ResetSystem is unavailable on this boot path.",
    -13: "Permission denied: only the initial interactive shell may request system power.",
    -16: "Another power transition request is already active.",
    -17: "Power transition refused: other user processes are still active.",
    -19: "The BSP firmware worker is unavailable.",
    -110: "The BSP firmware worker did not accept the request before its deadline.",
    -116: "Timed out acquiring the kernel serialization lock.",
    -117: "Timed out acquiring the VFS synchronization lock.",
    -118: "Timed out acquiring the block-device lock.",
    -19001: "Storage synchronization is unavailable.",
    -95001: "The writable root device does not support a required durability flush.",
    -5: "The storage durability flush failed.",
    -110003: "The storage device did not complete its durability flush before the deadline.",
    -5001: "Storage write generation changed or remains unflushed after synchronization.",
    -110001: "An online AP did not acknowledge the power-transition quiescence request.",
    -110002: "Fatal: an AP did not confirm restoration after power-transition cancellation.",
    -11001: "The scheduler could not park the power-transition requester.",
}


def power_error_marker(code: int) -> str:
    message = POWER_ERROR_MESSAGES.get(code, "The scheduler could not park the power-transition requester.")
    return f"Power transition failed: {message} ({code})"


def run_recoverable_fault_scenario(
    qemu: str, image: Path, loader: Path, kernel: Path, base_config: Path,
    code: Path, template: Path, directory: Path, fault: str, error_code: int,
    cpus: int, timeout: float,
) -> str:
    config = write_fault_config(base_config, directory / f"power-{fault}.conf", fault)
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / f"power-{fault}-vars.fd"
    qemu_uefi.prepare_vars(template, vars_image)
    error_marker = power_error_marker(error_code)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "reboot", (error_marker, "shinu$ ")),
        ((error_marker, "shinu$ "), "reboot",
         ("SHINU_KERNEL_READY", "SHINU_USER_SHELL_READY"), "RESET"),
    )
    log = run_boot(
        qemu, image, code, vars_image, directory, f"power-fault-{fault}",
        steps, (), timeout, cpus,
    )
    if "SHINU_POWER_FAULT_INJECTION_REQUESTED=1" not in log:
        raise AssertionError(f"{fault} test boot did not arm its fault injection")
    if fault == "unsupported-firmware" and "SHINU_POWER_ADMISSION_GATES_CLOSED=1" in log:
        raise AssertionError("unsupported firmware changed admission state before rejecting the request")
    if fault == "flush-failed":
        if "SHINU_POWER_ADMISSION_GATES_CLOSED=1" not in log:
            raise AssertionError("process/storage admission gates were not closed before flush")
        if "SHINU_POWER_ADMISSION_GATE_FAILURE" in log:
            raise AssertionError("an admission gate remained open during the flush stage")
    if fault not in ("worker-unavailable", "worker-handoff-timeout", "unsupported-firmware"):
        if "SHINU_POWER_ADMISSION_OPEN=1" not in log:
            raise AssertionError(f"{fault} did not restore process/storage admission")
    if fault == "ap-quiescence-timeout":
        diagnostic = next(
            (line for line in log.splitlines()
             if line.startswith("SHINU_POWER_AP_QUIESCENCE_TIMEOUT generation=")),
            None,
        )
        if diagnostic is None or int(diagnostic.partition("missing_mask=0x")[2], 16) == 0:
            raise AssertionError("AP quiescence timeout did not identify missing CPUs and generation")
        if "SHINU_POWER_STALE_AP_IPI_IGNORED=1" not in log:
            raise AssertionError("a delayed IPI from the cancelled generation re-quiesced an AP")
    assert_smp_markers(log, cpus, f"power-fault-{fault}")
    assert_user_requester_cpu(log, cpus, f"power-fault-{fault}")
    assert_boot_markers(log, f"power-fault-{fault}")
    if log.count("SHINU_KERNEL_READY") < 2:
        raise AssertionError(f"{fault} did not recover and complete a subsequent guest reset")
    return log


def run_ap_release_fatal_scenario(
    qemu: str, image: Path, loader: Path, kernel: Path, base_config: Path,
    code: Path, template: Path, directory: Path, cpus: int, timeout: float,
) -> str:
    config = write_fault_config(
        base_config, directory / "power-ap-release-timeout.conf", "ap-release-timeout"
    )
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / "power-ap-release-timeout-vars.fd"
    qemu_uefi.prepare_vars(template, vars_image)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "reboot",
         ("SHINU_POWER_FATAL_AP_RELEASE generation=",)),
    )
    log = run_boot(
        qemu, image, code, vars_image, directory, "power-ap-release-fatal",
        steps, (), timeout, cpus,
    )
    if "SHINU_POWER_FAULT_INJECTION_REQUESTED=1" not in log:
        raise AssertionError("AP release fatal test did not arm its fault injection")
    if log.count("SHINU_KERNEL_READY") != 1:
        raise AssertionError("AP release failure unexpectedly returned to firmware or rebooted")
    diagnostic = next(
        (line for line in log.splitlines()
         if line.startswith("SHINU_POWER_AP_RELEASE_TIMEOUT generation=")),
        None,
    )
    if diagnostic is None or int(diagnostic.partition("missing_mask=0x")[2], 16) == 0:
        raise AssertionError("AP release timeout did not identify missing CPUs and generation")
    assert_boot_markers(log, "power-ap-release-fatal")
    assert_smp_markers(log, cpus, "power-ap-release-fatal")
    assert_user_requester_cpu(log, cpus, "power-ap-release-fatal")
    return log


def run_duplicate_request_scenario(
    qemu: str, image: Path, loader: Path, kernel: Path, base_config: Path,
    code: Path, template: Path, directory: Path, cpus: int, timeout: float,
) -> str:
    config = write_fault_config(
        base_config, directory / "power-duplicate-request.conf", "duplicate-request"
    )
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / "power-duplicate-request-vars.fd"
    qemu_uefi.prepare_vars(template, vars_image)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "reboot",
         ("SHINU_POWER_DUPLICATE_REQUEST_REJECTED=1",
          "SHINU_KERNEL_READY", "SHINU_USER_SHELL_READY"), "RESET"),
    )
    log = run_boot(
        qemu, image, code, vars_image, directory, "power-duplicate-request",
        steps, (), timeout, cpus,
    )
    if "SHINU_POWER_FAULT_INJECTION_REQUESTED=1" not in log:
        raise AssertionError("duplicate-request test did not arm its fault injection")
    assert_boot_markers(log, "power-duplicate-request")
    assert_smp_markers(log, cpus, "power-duplicate-request")
    assert_user_requester_cpu(log, cpus, "power-duplicate-request")
    if log.count("SHINU_KERNEL_READY") < 2:
        raise AssertionError("outer request did not complete after rejecting the duplicate")
    return log


def run_worker_result_timeout_fatal_scenario(
    qemu: str, image: Path, loader: Path, kernel: Path, base_config: Path,
    code: Path, template: Path, directory: Path, cpus: int, timeout: float,
) -> str:
    config = write_fault_config(
        base_config, directory / "power-worker-result-timeout.conf", "worker-result-timeout"
    )
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / "power-worker-result-timeout-vars.fd"
    qemu_uefi.prepare_vars(template, vars_image)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "reboot",
         ("SHINU_POWER_FATAL_RESULT_HANDOFF_TIMEOUT",)),
    )
    name = "power-worker-result-timeout"
    log = run_boot(
        qemu, image, code, vars_image, directory, name,
        steps, (), timeout, cpus,
    )
    if "SHINU_POWER_FAULT_INJECTION_REQUESTED=1" not in log:
        raise AssertionError("worker result-timeout test did not arm its fault injection")
    if log.count("SHINU_KERNEL_READY") != 1:
        raise AssertionError("worker result timeout unexpectedly entered firmware")
    diagnostic = next(
        (line for line in log.splitlines()
         if line.startswith("SHINU_POWER_FATAL_RESULT_HANDOFF_TIMEOUT generation=")),
        None,
    )
    if diagnostic is None:
        raise AssertionError("worker result timeout omitted its fatal diagnostic")
    fields = dict(
        item.split("=", 1) for item in diagnostic.split()
        if "=" in item
    )
    if int(fields.get("generation", "0")) == 0 or int(fields.get("cpu", "-1")) != 0:
        raise AssertionError(
            "worker result timeout did not identify its request generation and BSP"
        )
    assert_smp_markers(log, cpus, name)
    assert_user_requester_cpu(log, cpus, name)
    assert_boot_markers(log, name)
    return log


def run_reset_return_fatal_scenario(
    qemu: str, image: Path, loader: Path, kernel: Path, base_config: Path,
    code: Path, template: Path, directory: Path, cpus: int, timeout: float,
) -> str:
    config = write_fault_config(
        base_config, directory / "power-reset-system-returns.conf", "reset-system-returns"
    )
    qemu_esp.install(image, loader, kernel, config)
    vars_image = directory / "power-reset-system-returns-vars.fd"
    qemu_uefi.prepare_vars(template, vars_image)
    steps = (
        (("SHINU_USER_SHELL_READY", "shinu$ "), "reboot",
         ("SHINU_POWER_FATAL_RESET_SYSTEM_RETURNED",)),
    )
    log = run_boot(
        qemu, image, code, vars_image, directory, "power-reset-system-returns",
        steps, (), timeout, cpus,
    )
    if "SHINU_POWER_FAULT_INJECTION_REQUESTED=1" not in log:
        raise AssertionError("ResetSystem-return test did not arm its fault injection")
    if log.count("SHINU_KERNEL_READY") != 1:
        raise AssertionError("unexpected ResetSystem return was not terminal")
    if "SHINU_POWER_FATAL_RESULT_HANDOFF_TIMEOUT" in log:
        raise AssertionError("the guest applied a timeout after entering ResetSystem")
    assert_smp_markers(log, cpus, "power-reset-system-returns")
    assert_user_requester_cpu(log, cpus, "power-reset-system-returns")
    assert_boot_markers(log, "power-reset-system-returns")
    return log


def run_bios_unsupported_scenario(
    qemu: str, iso: Path, directory: Path, timeout: float, cpus: int,
) -> str:
    image = directory / "bios-unsupported-disk.img"
    qemu_disk.ensure_disk_image(image, 8, 512)
    qemu_disk.validate_existing_image(image)
    unsupported = "Power transition failed: UEFI ResetSystem is unavailable on this boot path."
    steps = (
        (("Enter size in whole GiB",), "1",
         ("Type 'yes' to commit partition metadata and format",)),
        (("Type 'yes' to commit partition metadata and format",), "yes",
         ("SHINU_USER_SHELL_READY",)),
        (("SHINU_USER_SHELL_READY", "shinu$ "), "reboot",
         (power_error_marker(-95), "shinu$ ")),
        (("shinu$ ",), "poweroff",
         (power_error_marker(-95), "shinu$ ")),
        (("shinu$ ",), "exit",
         ("SHINU_USER_SHELL_EXIT_STATUS=0", "SHINU_RECOVERY_CONSOLE_READY", "shinu> ")),
        (("SHINU_RECOVERY_CONSOLE_READY", "shinu> "), "reboot",
         (unsupported, "shinu> ")),
        (("shinu> ",), "poweroff", (unsupported, "shinu> ")),
    )
    log = interactive.run_qemu(
        qemu, iso, image, directory, "bios-unsupported-power",
        steps, ("shinu> ",), timeout, cpus=cpus,
    )
    for marker in (
        "SHINU_KERNEL_READY",
        "SHINU_VFS_JFS_READY",
        "SHINU_USER_SHELL_READY",
        "SHINU_RECOVERY_CONSOLE_READY",
    ):
        if marker not in log:
            raise AssertionError(f"BIOS power test did not emit {marker}")
    if "SHINU_UEFI_RESET_SYSTEM_READY" in log:
        raise AssertionError("BIOS boot unexpectedly published a UEFI ResetSystem entry point")
    if "SHINU_POWER_ADMISSION_GATES_CLOSED=1" in log:
        raise AssertionError("BIOS power request changed admission state before rejection")
    if log.count(power_error_marker(-95)) != 2:
        raise AssertionError("BIOS user shell did not return the descriptive unsupported-firmware error")
    if log.count(unsupported) != 4:
        raise AssertionError("BIOS user and recovery shells did not return the same unsupported diagnostic")
    if cpus == 1:
        if log.count("SHINU_POWER_REQUESTER_ON_BSP=1") < 4:
            raise AssertionError("BSP-only BIOS boot did not issue all power requests from the BSP")
    elif (
        log.count("SHINU_POWER_REQUESTER_ON_AP=1") < 2
        or log.count("SHINU_POWER_REQUESTER_ON_BSP=1") < 2
    ):
        smp_diagnostics = [
            line for line in log.splitlines()
            if line.startswith(("SMP ", "SHINU_SMP_", "SHINU_POWER_REQUESTER_"))
        ]
        raise AssertionError(
            "BIOS user shell must request from an AP and recovery shell from the BSP; "
            f"observed AP requests={log.count('SHINU_POWER_REQUESTER_ON_AP=1')}, "
            f"BSP requests={log.count('SHINU_POWER_REQUESTER_ON_BSP=1')}; "
            f"SMP diagnostics={smp_diagnostics}"
        )
    qemu_disk.validate_existing_image(image)
    return log


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, required=True)
    parser.add_argument("--loader", type=Path, required=True)
    parser.add_argument("--kernel", type=Path, required=True)
    parser.add_argument("--config", type=Path, default=Path("limine.conf"))
    parser.add_argument("--iso", type=Path, required=True, help="hybrid ISO to boot under OVMF")
    parser.add_argument("--code", type=Path)
    parser.add_argument("--vars-template", type=Path)
    parser.add_argument("--vars-image", type=Path, required=True)
    parser.add_argument("--qemu", default="qemu-system-x86_64")
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--timeout", type=float, default=240)
    parser.add_argument("--diagnostics-dir", type=Path)
    parser.add_argument(
        "--run-deferred-diagnostics",
        action="store_true",
        help="also run the deferred capacity and pipe-resource diagnostic tests",
    )
    args = parser.parse_args()
    if not args.run_deferred_diagnostics:
        print(
            "Deferred diagnostics skipped: capacity and pipe-resource-selftest "
            "remain opt-in pending investigation."
        )

    global DIAGNOSTICS_DIR, DIAGNOSTIC_SEQUENCE
    if args.diagnostics_dir is not None:
        DIAGNOSTICS_DIR = args.diagnostics_dir
        DIAGNOSTICS_DIR.mkdir(parents=True, exist_ok=True)
        for previous in DIAGNOSTICS_DIR.iterdir():
            if previous.is_file() or previous.is_symlink():
                previous.unlink()
        DIAGNOSTIC_SEQUENCE = 0
    if not 1 <= args.cpus <= 16:
        parser.error("--cpus must be between 1 and 16")
    if args.iso.is_symlink() or not args.iso.is_file():
        parser.error(f"hybrid ISO must be an existing regular file: {args.iso}")

    try:
        qemu_disk.ensure_disk_image(args.image, 8, 512)
        qemu_disk.validate_existing_image(args.image)
        qemu_esp.install(args.image, args.loader, args.kernel, args.config)
        code, template = qemu_uefi.resolve_firmware(args.code, args.vars_template)
        qemu_uefi.prepare_vars(template, args.vars_image)
        offset, esp_size, _ = qemu_esp._read_gpt(args.image)
        esp_before = hash_esp(args.image, offset, esp_size)
    except (OSError, qemu_disk.ImageError, qemu_esp.InstallError, qemu_uefi.FirmwareError) as error:
        parser.exit(2, f"UEFI disk test setup: {error}\n")

    with tempfile.TemporaryDirectory(prefix="shinu-uefi-power-test-") as temporary:
        directory = Path(temporary)

        run_bios_unsupported_scenario(
            args.qemu, args.iso, directory, args.timeout, args.cpus,
        )

        direct_user = run_user_power_scenario(
            args.qemu, args.image, code, args.vars_image, directory,
            "direct-disk-user", args.cpus, args.timeout,
            run_deferred_diagnostics=args.run_deferred_diagnostics,
        )
        active_vars = directory / "direct-active-child-vars.fd"
        qemu_uefi.prepare_vars(template, active_vars)
        run_active_process_scenario(
            args.qemu, args.image, code, active_vars, directory,
            args.cpus, args.timeout,
        )
        qemu_disk.validate_existing_image(args.image)
        offset, esp_size, _ = qemu_esp._read_gpt(args.image)
        if hash_esp(args.image, offset, esp_size) != esp_before:
            raise AssertionError("guest reset or shutdown modified the EFI System Partition")

        direct_recovery_vars = directory / "direct-recovery-vars.fd"
        qemu_uefi.prepare_vars(template, direct_recovery_vars)
        direct_recovery = run_recovery_power_scenario(
            args.qemu, args.image, code, direct_recovery_vars, directory,
            "direct-disk-recovery", args.cpus, args.timeout,
        )
        if "SHINU_RECOVERY_REASON=USER_SHELL_EXITED" not in direct_recovery:
            raise AssertionError("direct-disk recovery shell was not reached after user-shell exit")

        if args.cpus == 1:
            recoverable_faults = (
                ("worker-unavailable", -19),
                ("worker-handoff-timeout", -110),
                ("lock-timeout", -116),
                ("vfs-lock-timeout", -117),
                ("block-lock-timeout", -118),
                ("storage-unavailable", -19001),
                ("dirty-generation-mismatch", -5001),
                ("other-user-processes-active", -17),
            )
            for fault, error_code in recoverable_faults:
                run_recoverable_fault_scenario(
                    args.qemu, args.image, args.loader, args.kernel, args.config,
                    code, template, directory, fault, error_code, args.cpus, args.timeout,
                )
            run_worker_result_timeout_fatal_scenario(
                args.qemu, args.image, args.loader, args.kernel, args.config,
                code, template, directory, args.cpus, args.timeout,
            )
            run_reset_return_fatal_scenario(
                args.qemu, args.image, args.loader, args.kernel, args.config,
                code, template, directory, args.cpus, args.timeout,
            )
            run_fat32_root_power_scenario(
                args.qemu, args.loader, args.kernel, args.config,
                code, template, directory, args.timeout,
            )

        # These failures are part of the shared shell contract and run with
        # the initial user shell on the BSP (1 CPU) and on an AP (2/4 CPUs).
        for fault, error_code in (
            ("flush-unsupported", -95001),
            ("flush-failed", -5),
            ("unsupported-firmware", -95),
        ):
            run_recoverable_fault_scenario(
                args.qemu, args.image, args.loader, args.kernel, args.config,
                code, template, directory, fault, error_code, args.cpus, args.timeout,
            )
        run_recovery_fault_scenario(
            args.qemu, args.image, args.loader, args.kernel, args.config,
            code, template, directory, "flush-unsupported",
            (
                "Power transition failed: The writable root device does not support a required "
                "durability flush."
            ),
            args.cpus, args.timeout,
        )
        run_flush_completion_timeout_scenario(
            args.qemu, args.image, args.loader, args.kernel, args.config,
            code, template, directory, args.cpus, args.timeout,
        )

        if args.cpus >= 2:
            run_recoverable_fault_scenario(
                args.qemu, args.image, args.loader, args.kernel, args.config,
                code, template, directory, "ap-quiescence-timeout", -110001,
                args.cpus, args.timeout,
            )
            run_ap_release_fatal_scenario(
                args.qemu, args.image, args.loader, args.kernel, args.config,
                code, template, directory, args.cpus, args.timeout,
            )
            run_duplicate_request_scenario(
                args.qemu, args.image, args.loader, args.kernel, args.config,
                code, template, directory, args.cpus, args.timeout,
            )

        if args.cpus == 4:
            run_ap_safe_point_scenario(
                args.qemu, args.loader, args.kernel, args.config,
                code, template, directory, "ap-lock-safe-point",
                "SHINU_POWER_AP_LOCK_SAFE_POINT_DEFERRED=1", args.timeout,
            )
            run_ap_safe_point_scenario(
                args.qemu, args.loader, args.kernel, args.config,
                code, template, directory, "ap-nested-interrupt-safe-point",
                "SHINU_POWER_AP_NESTED_SAFE_POINT_DEFERRED=1", args.timeout,
                run_deferred_diagnostics=args.run_deferred_diagnostics,
            )

        # A separate blank disk exercises the hybrid ISO boot path with the
        # same real guest RESET/SHUTDOWN evidence and persistent JFS root.
        iso_image = directory / "hybrid-iso-disk.img"
        iso_vars = directory / "hybrid-iso-vars.fd"
        qemu_disk.ensure_disk_image(iso_image, 8, 512)
        qemu_disk.validate_existing_image(iso_image)
        qemu_uefi.prepare_vars(template, iso_vars)
        iso_offset, iso_esp_size, _ = qemu_esp._read_gpt(iso_image)
        iso_esp_before = hash_esp(iso_image, iso_offset, iso_esp_size)

        iso_user = run_user_power_scenario(
            args.qemu, iso_image, code, iso_vars, directory,
            "hybrid-iso-user", args.cpus, args.timeout, iso=args.iso,
            run_deferred_diagnostics=args.run_deferred_diagnostics,
        )
        qemu_disk.validate_existing_image(iso_image)
        if hash_esp(iso_image, iso_offset, iso_esp_size) != iso_esp_before:
            raise AssertionError("hybrid ISO guest reset or shutdown modified the EFI System Partition")

        iso_recovery_vars = directory / "hybrid-recovery-vars.fd"
        qemu_uefi.prepare_vars(template, iso_recovery_vars)
        iso_recovery = run_recovery_power_scenario(
            args.qemu, iso_image, code, iso_recovery_vars, directory,
            "hybrid-iso-recovery", args.cpus, args.timeout, iso=args.iso,
        )
        if "SHINU_RECOVERY_REASON=USER_SHELL_EXITED" not in iso_recovery:
            raise AssertionError("hybrid ISO recovery shell was not reached after user-shell exit")

    print(
        f"Verified {args.cpus}-CPU OVMF direct-disk and hybrid-ISO guest RESET/SHUTDOWN "
        "from both the initial user shell and kernel recovery shell; QMP guest=true "
        "events, fresh boots, persistent JFS files, and ESP preservation."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
