# Shinu Switch

## Goal

Provide a consistent, two-way way to move between Shinu and another natively installed operating system, initially Windows, without manually opening the firmware boot menu.

The feature must work in both directions:

- Shinu → Windows.
- Windows → Shinu.

It must not run the other operating system as a virtual machine. Only one operating-system kernel is active at a time.

## Expected user experience

1. The user requests a switch in the current operating system.
2. The current OS checks that it can safely shut down and flushes pending writes.
3. It records the target OS as the next boot destination.
4. The machine performs a software restart.
5. Firmware starts the selected boot entry and the target OS boots natively.

This still involves a restart. The goal is to remove manual power cycling, BIOS/UEFI setup screens, and boot-menu selection—not to switch CPU ownership while the current kernel is still running.

## Candidate implementation

On UEFI systems, a one-shot boot selection using the UEFI BootNext variable is a promising foundation. Shinu can use EFI runtime services; Windows would need a small, privileged companion component using the supported Windows firmware-environment APIs. Both sides must agree on how boot entries are identified and validated.

This is a design direction, not an implementation commitment. Firmware differences, Secure Boot policy, permissions, and boot-entry reliability must be tested before choosing the final protocol.

## Safety and recovery requirements

- Never overwrite the permanent default boot order just to perform a one-time switch.
- Validate the requested target against known boot entries.
- Require explicit user intent before restarting.
- Refuse or defer switching during critical updates or unsafe storage states.
- Preserve a reliable fallback boot entry if the requested target fails.
- Avoid depending on a Windows kernel modification; the Windows-side component should be a separate, narrowly scoped utility/service.

## Status

Planned. The initial kernel foundation does not implement any part of Shinu Switch yet.
