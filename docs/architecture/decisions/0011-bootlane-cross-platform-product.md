# ADR 0011: Bootlane cross-platform product and delivery

- **Status:** accepted
- **Date:** 2026-12-14
- **Supersedes:** the application identity, frontend, and delivery portions of [ADR 0010](0010-shinu-switch-boot-entry-and-application-contract.md). The UEFI boot-entry and BootNext contracts in ADR 0010 remain applicable unless explicitly changed here.

## Context

The initial Shinu Switch design described a Windows desktop companion and a separate Shinu ring-3 console command. The product owner clarified the intended product:

- It is one independent product named **Bootlane**, not a Shinu-branded utility and not two unrelated tools.
- It must be available on both Windows and Shinu OS.
- Its only purpose is switching between the supported operating systems and restarting.
- On Windows it should be a very small portable application, downloaded separately from the Shinu ISO.
- On Shinu OS it should be included with the OS and launchable like an ordinary desktop application when the graphical desktop is available.
- The two platform versions should share the same product identity, interaction model, and visual design without imposing a heavyweight cross-platform runtime.

Shinu currently has a console userland and no graphical session, application launcher, or GUI toolkit. Those foundations are planned in DESK-04 and DESK-05. Delivering a console command as the final Shinu experience would not meet the agreed cross-platform application experience.

## Decision

### Product identity and boundary

- The product name is **Bootlane**. Its identity is independent of Shinu OS and it must not be renamed or branded as a Shinu-only utility.
- Bootlane is one product with platform-native front ends, not one executable shared across incompatible operating systems and not two separately branded applications.
- Its complete user-facing scope is limited to detecting the supported counterpart OS, showing whether switching is available, asking for confirmation, scheduling the one-time boot selection, and requesting a normal restart.
- Do not add a boot manager, OS installer, partition editor, general-purpose firmware editor, settings suite, account system, telemetry, runtime network dependency, or self-updater.

### Shared product contract

- Maintain one platform-independent interaction/state specification, terminology, error model, and visual design.
- Keep the UI implementations native to their platforms. Share the bounded UEFI data model, parsing/validation rules, target classification, and common test vectors where this can be done without introducing a heavyweight dependency into the kernel.
- Platform-specific code remains responsible for Win32 firmware APIs and Shinu kernel/syscall integration.
- The Windows and Shinu interfaces must present the same essential states and actions. Differences are limited to platform conventions and the fact that the Shinu application is shipped as a system application.

### Windows distribution and runtime

- Ship a single portable x64 executable named `Bootlane.exe` for the supported Windows 10/11 UEFI environment.
- Publish the executable as a separate download artifact alongside the Shinu ISO on the project's release/download page. Do not embed the Windows executable in the ISO or attempt to install it into Windows automatically.
- The executable requires no installer, persistent service, kernel driver, scheduled task, autostart entry, or background agent.
- Use native Windows UI facilities and documented firmware-variable APIs. Do not introduce Electron, Qt, or another large GUI/runtime framework for this small utility.
- Request elevation only when required for the selected firmware operation. Enable and verify the required system-environment privilege in the process token; administrator membership alone is not sufficient.
- After launch, the app must not require internet access. No telemetry or account is required.

### Shinu OS distribution and launch

- Ship Bootlane as a preinstalled, system-owned Shinu application in the OS image; users must not need to download it separately inside Shinu.
- The supported Shinu experience is a native graphical application with the same product identity and essential interaction flow as the Windows app.
- Register Bootlane in the normal desktop application launcher. It must be discoverable and launchable like other built-in applications, not as a kernel-shell builtin or a command users must remember.
- Use Shinu's native GUI toolkit and application lifecycle. Do not port a heavyweight external GUI runtime into the OS.
- The Shinu GUI front end depends on DESK-04 (desktop shell/application launcher) and DESK-05 (GUI toolkit and essential application support). The complete Bootlane capability depends on CON-03 and CON-05 for safe shutdown and the console release baseline, plus DESK-04 and DESK-05 for the Shinu GUI.
- Do not ship a console-only `switch` command as a substitute for the agreed Shinu application. The Bootlane feature is not complete until the Shinu GUI application is integrated into the launcher.

### Download and installation semantics

- The Shinu ISO and Windows `Bootlane.exe` are separate artifacts. Downloading an ISO does not install Shinu or make it a selectable installed operating system.
- Bootlane does not boot Shinu directly from an ISO and does not install Shinu. It can offer a switch only after a supported Shinu installation, its managed EFI loader, and the corresponding firmware boot entry are present and validated.
- Keep the current validation boundary explicit: x86-64 UEFI under QEMU/OVMF with Windows 10/11 x64. This decision does not add physical-disk installation or certify arbitrary physical firmware.

### Firmware contract retained

- Continue to use the one-shot UEFI `BootNext` contract and the bounded boot-option validation rules from ADR 0010.
- Routine switching changes only `BootNext`; it does not change or reorder `BootOrder`.
- Preserve the dedicated Shinu EFI loader and fallback loader behavior, explicit registration semantics, firmware read-back verification, safe shutdown, and fail-closed behavior defined by ADRs 0009 and 0010.
- No UI may report a switch as scheduled until the firmware write has been read back successfully. Shinu must complete the normal storage durability barrier before setting `BootNext`.

## Alternatives considered

### One cross-platform GUI framework and one shared UI binary

Rejected because Shinu has no GUI runtime yet, and introducing a large framework solely for a two-action utility would increase image size, runtime cost, porting work, and long-term maintenance. A shared product specification and small common core provide consistency without coupling both platforms to one GUI framework.

### Separate independently branded utilities

Rejected because it fragments the product, duplicates user-facing behavior, and does not match the product owner's requirement for one application available on both systems.

### Keep the Shinu console command as the final application

Rejected because the agreed experience is a normal Shinu desktop application discoverable through the application launcher. The feature therefore waits for DESK-04 and DESK-05 instead of treating a temporary console command as completion.

### Embed or automatically install the Windows executable through the ISO

Rejected because an ISO is a Shinu installation/boot artifact, not a Windows application installer. The Windows app is distributed as a separate portable download and requires an installed, registered Shinu target.

## Consequences

- Bootlane becomes the stable, OS-neutral product name across documentation, UI, build artifacts, and release notes.
- The Windows deliverable remains very small and self-contained; no persistent privileged component is introduced.
- The Shinu deliverable is a built-in GUI system application and is launched through the desktop application launcher.
- The full SWITCH-01 implementation is sequenced after CON-03, CON-05, DESK-04, and DESK-05. It no longer claims that a console command satisfies the Shinu-side application requirement.
- The desktop UI foundations become an explicit dependency of Bootlane. This delays the complete two-platform feature but avoids shipping mismatched experiences or a temporary interface that must later be replaced.
- Downloading the ISO and Windows executable does not itself install Shinu or guarantee that a target boot entry exists. The app must report missing installation/registration clearly.
- The shared firmware contract remains independent of the UI and can be tested separately.

## References

- [ADR 0009 — UEFI Runtime Services after Limine handoff](0009-uefi-runtime-services-after-limine-handoff.md)
- [ADR 0010 — Shinu Switch boot-entry and application contract](0010-shinu-switch-boot-entry-and-application-contract.md)
- [UEFI Specification 2.10 — Boot Manager and BootNext](https://uefi.org/specs/UEFI/2.10/03_Boot_Manager.html)
- [Microsoft — SetFirmwareEnvironmentVariableExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setfirmwareenvironmentvariableexw)
- [Microsoft — GetFirmwareEnvironmentVariableExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getfirmwareenvironmentvariableexw)
