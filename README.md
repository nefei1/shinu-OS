# Shinu OS

Shinu is an experimental operating system built from its own kernel. It is not a Linux distribution or a BSD derivative.

The initial target is **x86_64**. The project is currently at the kernel bring-up stage; it is not suitable for daily use.

## Current foundation

- **Kernel:** freestanding Rust (`no_std`).
- **Low-level code:** x86_64 inline assembly for serial I/O and CPU halt instructions.
- **Boot protocol:** Limine, used as a temporary development bootloader while the kernel foundation is being built.
- **Image:** hybrid BIOS/UEFI bootable ISO.
- **Diagnostics:** COM1 serial output, suitable for QEMU and hardware debugging.
- **Memory map:** Limine memory-map and HHDM discovery.
- **Physical memory:** early monotonic page allocator over usable physical regions, returning zero-filled 4 KiB pages.

Limine is not the Shinu kernel. Keeping the early boot path simple lets kernel development start before a Shinu-owned boot manager or loader is designed.

## Build environment

The supported development environment for the first milestone is Linux or WSL2 with Ubuntu.

Install the system tools:

```bash
sudo apt update
sudo apt install -y build-essential git xorriso qemu-system-x86
```

Install Rust through rustup. The repository pins the required nightly toolchain and target in `rust-toolchain.toml`:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Restart the shell, then build and run:

```bash
make kernel
make image
make run
```

The first build downloads the Limine binary bootloader source into `tools/limine/`. That directory is generated and is not committed.

When QEMU starts, its serial console should show the Shinu kernel banner, memory-map summary, a verified zero-filled page allocation, and the `SHINU_KERNEL_READY` marker. The kernel then halts intentionally; this milestone validates the boot path and early physical-memory allocator, not a complete user experience.

## Architecture direction

See [the architecture overview](docs/architecture/overview.md) and [the Shinu Switch design](docs/architecture/shinu-switch.md).

The intended language split is:

- **Rust** for kernel logic and memory-sensitive subsystems.
- **C** for carefully scoped low-level interfaces or drivers where a C ABI or existing implementation is useful.
- **Assembly** for CPU entry, interrupt/context-switch paths, and instructions that require it.

The kernel architecture (for example, monolithic versus microkernel) remains an explicit design decision rather than an accidental consequence of the first boot milestone.
