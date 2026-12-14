# ADR 0010: Shinu Switch boot-entry and application contract

- **Status:** superseded for product identity, frontend, and delivery by [ADR 0011](0011-bootlane-cross-platform-product.md). Its UEFI boot-entry and BootNext contracts remain applicable.
- **Date:** 2026-12-14

## Context

Shinu Switch must provide a two-way user workflow:

- From Windows, a user selects Shinu in a Windows desktop application.
- From Shinu, a user selects Windows in a native Shinu application.

The project currently boots Shinu through Limine from the standard fallback path `\\EFI\\BOOT\\BOOTX64.EFI` on its EFI System Partition (ESP). ADR 0005 deliberately did not require a persistent UEFI NVRAM boot entry. That is sufficient for direct fallback-path boot, but it does not provide a stable named `Boot####` option for one-shot selection through UEFI `BootNext`.

The current Shinu kernel has no EFI Runtime Services interface. The current Shinu userland is a console environment; no graphical session or GUI toolkit exists yet. The initial platform promise remains x86-64 UEFI under QEMU/OVMF, with no physical-hardware certification or Secure Boot promise.

## Decision

### Shared firmware contract

- Use the UEFI global-variable namespace for `BootOrder`, `BootCurrent`, `BootNext`, and `Boot####`.
- Treat `BootNext` as a one-shot UINT16 boot-option number. Both applications must validate that the selected `Boot####` entry exists, is active, and has a structurally valid `EFI_LOAD_OPTION` before scheduling it.
- A normal switch must not rewrite or reorder the existing `BootOrder`. The firmware consumes/deletes `BootNext` before transferring control to the selected option and then resumes the normal boot-order policy if the selected option does not boot.
- Read and parse boot options using bounded, length-checked parsing. Display descriptions are informational only; identity is based on the boot-option number plus its validated device path, including the GPT partition identity and EFI file path where available.
- If a different `BootNext` is already pending, do not silently overwrite it. Show the pending selection and require explicit replacement confirmation.

### Shinu boot entry

- Keep the existing fallback loader at `\\EFI\\BOOT\\BOOTX64.EFI` for recovery and compatibility.
- Install a separately managed copy of the Limine EFI application at `\\EFI\\SHINU\\LIMINE.EFI`. Extend the ESP manifest and its transactional update/recovery protocol so this file is verified, backed up, and updated without overwriting unowned data.
- The Windows companion application discovers Shinu by locating and validating the Shinu ESP manifest and the dedicated loader file. It derives the GPT hard-drive device-path node from the actual ESP partition identity and creates or reuses a matching active `Boot####` entry pointing to `\\EFI\\SHINU\\LIMINE.EFI`.
- When registration is required, append the new identifier to the end of `BootOrder` without changing the relative order of existing entries. Treat registration as a separate, explicit setup action; a one-shot switch itself never changes the default order.
- Never overwrite an unrelated `Boot####` variable. If there is no free identifier, firmware denies the write, or the `BootOrder` update fails, stop and report the exact failure. Roll back only the newly created entry when safe; never delete an entry that predated the operation.

### Windows application

- Provide a native x64 Windows desktop application for Windows 10/11 UEFI installations. It is a normal user-mode application; no Windows kernel driver or always-running service is required.
- Use the documented Win32 firmware-variable APIs to read and write UEFI variables. Before writing, enable and verify the `SE_SYSTEM_ENVIRONMENT_NAME` privilege in the process token. Handle UAC/elevation and privilege errors explicitly.
- Present a clear Shinu detection/registration state, the selected Shinu installation, and an explicit confirmation before scheduling the switch and requesting a normal Windows restart. Do not force-close applications.
- Verify the `BootNext` write by reading it back. If restart initiation fails, clear the pending value only if it still equals the value this operation wrote; otherwise preserve the externally changed state and report it.

### Shinu application and kernel boundary

- Provide a normal ring-3 console application named `switch`, bundled with the other built-in userland programs. It lists valid boot entries, identifies Windows Boot Manager entries by validated device path rather than display name alone, lets the user choose a target, and requires an explicit confirmation.
- Expose a narrow, versioned kernel ABI for listing boot options and requesting a switch. Do not expose arbitrary UEFI variable names, GUIDs, attributes, or payloads to userland.
- The kernel validates the requested active boot option again, serializes firmware access on the BSP, and coordinates the safe reboot path. It must not schedule a switch when the runtime-service capability is unavailable or the storage shutdown barrier fails.
- The Shinu app is initially console-based. A future desktop UI may reuse the same kernel contract, but a Shinu GUI is not part of this decision or the initial brief.

### Restart and failure behavior

- Require an explicit user confirmation before changing `BootNext` or restarting.
- Flush filesystem and block-device writes using the existing storage durability contract; stop new user processes and perform the normal shutdown sequence before reboot.
- If validation, privilege acquisition, variable write/read-back, storage flush, or restart initiation fails, do not claim that a switch was scheduled. Preserve the normal boot path and return an actionable error where possible.
- Keep the existing fallback loader and default boot order as recovery routes. Do not promise that every firmware will honor `BootNext`; report unsupported or denied firmware operations rather than silently falling back to permanent boot-order changes.

## Alternatives considered

### Change BootOrder for every switch

Rejected because it permanently changes the default boot policy for an operation that is meant to affect only the next boot. It also creates a more difficult rollback and recovery problem.

### Use Windows BCD boot-sequence commands as the shared protocol

Rejected as the cross-OS contract because Shinu cannot use Windows BCD APIs and the requested target is a firmware boot option. Windows BCD may still be useful for diagnostics, but UEFI `BootNext` is the shared mechanism.

### Keep only the fallback EFI path and do not register a Shinu Boot#### entry

Rejected because the firmware's fallback path is not a stable, explicit boot option that can be selected by `BootNext`. A dedicated managed EFI path and registered entry are required for reliable Windows-to-Shinu selection.

### Add a Windows service or kernel driver

Rejected because the documented user-mode firmware-variable APIs provide the required operations when the process has the system-environment privilege. A persistent privileged service or kernel driver would add attack surface and lifecycle complexity without a demonstrated need.

### Wait for Shinu's graphical desktop before shipping the Shinu-side application

Rejected because the current console can already host a useful ring-3 application. A CLI delivers the capability earlier and the same narrow kernel contract can later support a GUI.

## Consequences

- Shinu Switch is one shared UEFI boot-selection capability with two native front ends, not two unrelated implementations.
- The Shinu ESP installer must own and verify a dedicated EFI loader path in addition to the fallback loader.
- The Windows app needs careful GPT/ESP discovery, bounded EFI load-option parsing, NVRAM quota/error handling, and narrowly scoped privilege use.
- The kernel needs a versioned boot-option ABI, a safe shutdown/reboot path, and the UEFI Runtime Services support described by ADR 0009.
- Existing BootOrder entries retain their relative order. Registration appends a Shinu entry only as an explicit setup operation; routine switching changes only BootNext.
- The initial supported validation environment remains QEMU/OVMF with Windows 10/11 x64 as the companion OS. Physical firmware compatibility, Secure Boot, TPM behavior, and encrypted Windows recovery behavior require separate validation before any broader support claim.
- The Windows application and Shinu CLI must report when the other OS is not installed, not registered, unavailable, or rejected by firmware.

## References

- [UEFI Specification 2.10 — Boot Manager and BootNext](https://uefi.org/specs/UEFI/2.10/03_Boot_Manager.html)
- [UEFI Specification 2.10 — Runtime Services and SetVariable](https://uefi.org/specs/UEFI/2.10/08_Services_Runtime_Services.html)
- [Microsoft — SetFirmwareEnvironmentVariableExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setfirmwareenvironmentvariableexw)
- [Microsoft — GetFirmwareEnvironmentVariableExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getfirmwareenvironmentvariableexw)
- [ADR 0005 — UEFI disk boot through the EFI System Partition](0005-uefi-disk-boot.md)
- [ADR 0009 — UEFI Runtime Services after Limine handoff](0009-uefi-runtime-services-after-limine-handoff.md)
