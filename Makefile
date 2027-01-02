RUST_TOOLCHAIN ?= nightly-2026-06-07
RUST_TARGET ?= x86_64-unknown-none
BUILD_PROFILE ?= release

# Limine v12.11.3 supports the kernel's requested Limine Base Revision 6.
LIMINE_VERSION ?= 12.11.3
LIMINE_URL ?= https://github.com/Limine-Bootloader/Limine/releases/download/v$(LIMINE_VERSION)/limine-$(LIMINE_VERSION).tar.gz
LIMINE_SHA256 ?= cd64a0987cb6ee91a9f66bc0d3ebd207d08e53e5cf1c6bf9e72bcfbb0033ab97
LIMINE_DIR ?= tools/limine-$(LIMINE_VERSION)
# Select a complete host toolchain: some CI images expose LLVM tools only
# under versioned names, while minimal environments provide GNU binutils.
LIMINE_CC_FOR_TARGET ?= $(shell if command -v clang >/dev/null 2>&1; then printf clang; elif command -v clang-18 >/dev/null 2>&1; then printf clang-18; else printf gcc; fi)
LIMINE_LD_FOR_TARGET ?= $(shell if command -v ld.lld >/dev/null 2>&1; then printf ld.lld; elif command -v ld.lld-18 >/dev/null 2>&1; then printf ld.lld-18; else printf ld; fi)
LIMINE_OBJCOPY_FOR_TARGET ?= $(shell if command -v llvm-objcopy >/dev/null 2>&1; then printf llvm-objcopy; elif command -v llvm-objcopy-18 >/dev/null 2>&1; then printf llvm-objcopy-18; else printf objcopy; fi)
LIMINE_OBJDUMP_FOR_TARGET ?= $(shell if command -v llvm-objdump >/dev/null 2>&1; then printf llvm-objdump; elif command -v llvm-objdump-18 >/dev/null 2>&1; then printf llvm-objdump-18; else printf objdump; fi)
LIMINE_READELF_FOR_TARGET ?= $(shell if command -v llvm-readelf >/dev/null 2>&1; then printf llvm-readelf; elif command -v llvm-readelf-18 >/dev/null 2>&1; then printf llvm-readelf-18; else printf readelf; fi)

QEMU ?= qemu-system-x86_64
QEMU_MEMORY ?= 512M
QEMU_CPUS ?= auto
QEMU_DISPLAY ?= default
QEMU_DISK_IMAGE ?= .local/shinu-qemu-disk.img
QEMU_DISK_SIZE_GIB ?= 8
QEMU_ESP_SIZE_MIB ?= 512
OVMF_CODE ?=
OVMF_VARS_TEMPLATE ?=
OVMF_VARS_IMAGE ?= .local/shinu-ovmf-vars.fd

KERNEL := target/$(RUST_TARGET)/$(BUILD_PROFILE)/shinu-kernel
SMP_TIMEOUT_TARGET_DIR ?= target/smp-timeout-qemu-self-test
SMP_TIMEOUT_KERNEL := $(SMP_TIMEOUT_TARGET_DIR)/$(RUST_TARGET)/$(BUILD_PROFILE)/shinu-kernel
SMP_TIMEOUT_ISO_ROOT ?= build/smp-timeout-iso-root
SMP_TIMEOUT_ISO_IMAGE ?= build/shinu-smp-timeout-test.iso
SMP_TIMEOUT_NO_ARG_ISO_ROOT ?= build/smp-timeout-no-arg-iso-root
SMP_TIMEOUT_NO_ARG_ISO_IMAGE ?= build/shinu-smp-timeout-feature-no-arg.iso
SMP_TIMEOUT_IGNORED_ISO_ROOT ?= build/smp-timeout-ignored-iso-root
SMP_TIMEOUT_IGNORED_ISO_IMAGE ?= build/shinu-smp-timeout-normal-arg.iso
SMP_AP_TIMER_TIMEOUT_ISO_ROOT ?= build/smp-ap-timer-timeout-iso-root
SMP_AP_TIMER_TIMEOUT_ISO_IMAGE ?= build/shinu-smp-ap-timer-timeout-test.iso
SMP_TIMEOUT_LATE_ISO_ROOT ?= build/smp-timeout-late-iso-root
SMP_TIMEOUT_LATE_ISO_IMAGE ?= build/shinu-smp-timeout-late-test.iso
SMP_TLB_TIMEOUT_ISO_ROOT ?= build/smp-tlb-timeout-iso-root
SMP_TLB_TIMEOUT_ISO_IMAGE ?= build/shinu-smp-tlb-timeout-test.iso
POWER_TEST_TARGET_DIR ?= target/uefi-power-test
POWER_TEST_KERNEL := $(POWER_TEST_TARGET_DIR)/$(RUST_TARGET)/$(BUILD_PROFILE)/shinu-kernel
POWER_TEST_ISO_ROOT ?= build/uefi-power-test-iso-root
POWER_TEST_ISO_IMAGE ?= build/shinu-uefi-power-test.iso
POWER_TEST_LIMINE_CONFIG ?= limine.conf
EXCEPTION_TEST_ISO_ROOT ?= build/exception-test-iso-root
EXCEPTION_TEST_ISO_IMAGE ?= build/shinu-exception-test.iso
EXCEPTION_TEST_LIMINE_CONFIG ?= limine-exception-test.conf
VIRTIO_FAULT_ISO_ROOT ?= build/virtio-fault-test-iso-root
VIRTIO_FAULT_ISO_IMAGE ?= build/shinu-virtio-fault-test.iso
VIRTIO_FAULT_LIMINE_CONFIG ?= limine-virtio-fault-test.conf
VIRTIO_USERLAND_TEST_ISO_ROOT ?= build/virtio-userland-test-iso-root
VIRTIO_USERLAND_TEST_ISO_IMAGE ?= build/shinu-virtio-blk-test.iso
ISO_ROOT ?= build/iso-root
ISO_IMAGE ?= build/shinu.iso
LIMINE_CONFIG ?= limine.conf

USERLAND_NORMAL_TARGET_DIR ?= target/userland/normal
USERLAND_TEST_TARGET_DIR ?= target/userland/test
USERLAND_NORMAL_BIN_DIR := $(USERLAND_NORMAL_TARGET_DIR)/$(RUST_TARGET)/release
USERLAND_TEST_TARGET_DIR_ABS := $(abspath $(USERLAND_TEST_TARGET_DIR))
USERLAND_TEST_BIN_DIR := $(USERLAND_TEST_TARGET_DIR_ABS)/$(RUST_TARGET)/release

.PHONY: all kernel userland userland-test validate-userland limine image smp-timeout-test-image power-test-image exception-test-image virtio-fault-test-image virtio-userland-test-image qemu-disk install-disk run run-bios run-disk clean

all: image

# The kernel embeds the validated normal userland bundle, so even a direct
# kernel build must produce those artifacts first.
kernel: userland
	SHINU_USERLAND_NORMAL_BIN_DIR="$(abspath $(USERLAND_NORMAL_BIN_DIR))" cargo +$(RUST_TOOLCHAIN) build --target $(RUST_TARGET) --profile $(BUILD_PROFILE)

limine:
	@if [ ! -f "$(LIMINE_DIR)/configure" ]; then \
		if [ -e "$(LIMINE_DIR)" ]; then \
			echo "Limine source directory exists but is incomplete: $(LIMINE_DIR)" >&2; \
			exit 1; \
		fi; \
		set -eu; \
		mkdir -p build "$(dir $(LIMINE_DIR))"; \
		archive="build/limine-$(LIMINE_VERSION).tar.gz"; \
		curl --proto '=https' --tlsv1.2 --fail --location --retry 3 "$(LIMINE_URL)" -o "$$archive"; \
		printf '%s  %s\n' "$(LIMINE_SHA256)" "$$archive" | sha256sum --check; \
		temporary="$$(mktemp -d)"; \
		trap 'rm -rf "$$temporary"' EXIT; \
		tar -xzf "$$archive" -C "$$temporary"; \
		source_dir="$$(find "$$temporary" -type f -name configure -print -quit | sed 's#/configure$$##')"; \
		test -n "$$source_dir"; \
		mkdir -p "$(LIMINE_DIR)"; \
		cp -a "$$source_dir"/. "$(LIMINE_DIR)"/; \
	fi
	@if [ ! -f "$(LIMINE_DIR)/config.status" ]; then \
		cd "$(LIMINE_DIR)" && \
			CC_FOR_TARGET="$(LIMINE_CC_FOR_TARGET)" \
			LD_FOR_TARGET="$(LIMINE_LD_FOR_TARGET)" \
			OBJCOPY_FOR_TARGET="$(LIMINE_OBJCOPY_FOR_TARGET)" \
			OBJDUMP_FOR_TARGET="$(LIMINE_OBJDUMP_FOR_TARGET)" \
			READELF_FOR_TARGET="$(LIMINE_READELF_FOR_TARGET)" \
			./configure --enable-bios --enable-bios-cd --enable-uefi-x86-64 --enable-uefi-cd; \
	fi
	$(MAKE) -C $(LIMINE_DIR)

image: kernel limine
	rm -rf $(ISO_ROOT)
	mkdir -p $(ISO_ROOT)/boot/limine $(ISO_ROOT)/EFI/BOOT
	cp $(KERNEL) $(ISO_ROOT)/boot/shinu-kernel
	cp $(LIMINE_CONFIG) $(ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(ISO_ROOT) -o $(ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(ISO_IMAGE)

# Builds an isolated UEFI power-transition test image with fault hooks enabled.
# Normal kernel and ISO artifacts remain unchanged.
power-test-image: userland limine
	SHINU_USERLAND_NORMAL_BIN_DIR="$(abspath $(USERLAND_NORMAL_BIN_DIR))" \
	CARGO_TARGET_DIR="$(abspath $(POWER_TEST_TARGET_DIR))" \
	cargo +$(RUST_TOOLCHAIN) build --target $(RUST_TARGET) --profile $(BUILD_PROFILE) --features smp-test-hooks
	rm -rf $(POWER_TEST_ISO_ROOT)
	mkdir -p $(POWER_TEST_ISO_ROOT)/boot/limine $(POWER_TEST_ISO_ROOT)/EFI/BOOT
	cp $(POWER_TEST_KERNEL) $(POWER_TEST_ISO_ROOT)/boot/shinu-kernel
	cp $(POWER_TEST_LIMINE_CONFIG) $(POWER_TEST_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(POWER_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(POWER_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(POWER_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(POWER_TEST_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(POWER_TEST_ISO_ROOT) -o $(POWER_TEST_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(POWER_TEST_ISO_IMAGE)

# The deliberate #UD dispatch test uses the same isolated smp-test-hooks
# kernel as the power tests; the normal kernel never parses this boot argument.
exception-test-image: power-test-image
	rm -rf $(EXCEPTION_TEST_ISO_ROOT)
	mkdir -p $(EXCEPTION_TEST_ISO_ROOT)/boot/limine $(EXCEPTION_TEST_ISO_ROOT)/EFI/BOOT
	cp $(POWER_TEST_KERNEL) $(EXCEPTION_TEST_ISO_ROOT)/boot/shinu-kernel
	cp $(EXCEPTION_TEST_LIMINE_CONFIG) $(EXCEPTION_TEST_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(EXCEPTION_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(EXCEPTION_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(EXCEPTION_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(EXCEPTION_TEST_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(EXCEPTION_TEST_ISO_ROOT) -o $(EXCEPTION_TEST_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(EXCEPTION_TEST_ISO_IMAGE)

# Repackage the already-built smp-test-hooks kernel with a VirtIO fault-test
# command line. This avoids a second feature-enabled kernel compilation.
virtio-fault-test-image: smp-timeout-test-image
	rm -rf $(VIRTIO_FAULT_ISO_ROOT)
	mkdir -p $(VIRTIO_FAULT_ISO_ROOT)/boot/limine $(VIRTIO_FAULT_ISO_ROOT)/EFI/BOOT
	cp $(SMP_TIMEOUT_KERNEL) $(VIRTIO_FAULT_ISO_ROOT)/boot/shinu-kernel
	cp $(VIRTIO_FAULT_LIMINE_CONFIG) $(VIRTIO_FAULT_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(VIRTIO_FAULT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(VIRTIO_FAULT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(VIRTIO_FAULT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(VIRTIO_FAULT_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(VIRTIO_FAULT_ISO_ROOT) -o $(VIRTIO_FAULT_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(VIRTIO_FAULT_ISO_IMAGE)

# Build the userland integration image with the isolated smp-test-hooks
# kernel. This keeps fault-injection entry points out of normal artifacts while
# allowing QEMU integration to exercise allocator and VirtIO failure paths.
virtio-userland-test-image: userland-test limine
	SHINU_USERLAND_NORMAL_BIN_DIR="$(USERLAND_TEST_BIN_DIR)" \
	CARGO_TARGET_DIR="$(abspath $(SMP_TIMEOUT_TARGET_DIR))" \
	cargo +$(RUST_TOOLCHAIN) build --target $(RUST_TARGET) --profile $(BUILD_PROFILE) --features smp-test-hooks,qemu-perf-counter
	rm -rf $(VIRTIO_USERLAND_TEST_ISO_ROOT)
	mkdir -p $(VIRTIO_USERLAND_TEST_ISO_ROOT)/boot/limine $(VIRTIO_USERLAND_TEST_ISO_ROOT)/EFI/BOOT
	cp $(SMP_TIMEOUT_KERNEL) $(VIRTIO_USERLAND_TEST_ISO_ROOT)/boot/shinu-kernel
	cp limine-virtio-blk-test.conf $(VIRTIO_USERLAND_TEST_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(VIRTIO_USERLAND_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(VIRTIO_USERLAND_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(VIRTIO_USERLAND_TEST_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(VIRTIO_USERLAND_TEST_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(VIRTIO_USERLAND_TEST_ISO_ROOT) -o $(VIRTIO_USERLAND_TEST_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(VIRTIO_USERLAND_TEST_ISO_IMAGE)

# This image uses a separate kernel target and the qemu-self-test userland
# bundle. Normal kernel/userland/image outputs never include fault entry points.
smp-timeout-test-image: userland-test limine
	SHINU_USERLAND_NORMAL_BIN_DIR="$(USERLAND_TEST_BIN_DIR)" \
	CARGO_TARGET_DIR="$(abspath $(SMP_TIMEOUT_TARGET_DIR))" \
	cargo +$(RUST_TOOLCHAIN) build --target $(RUST_TARGET) --profile $(BUILD_PROFILE) --features smp-test-hooks
	rm -rf $(SMP_TIMEOUT_ISO_ROOT)
	mkdir -p $(SMP_TIMEOUT_ISO_ROOT)/boot/limine $(SMP_TIMEOUT_ISO_ROOT)/EFI/BOOT
	cp $(SMP_TIMEOUT_KERNEL) $(SMP_TIMEOUT_ISO_ROOT)/boot/shinu-kernel
	cp limine-smp-timeout-test.conf $(SMP_TIMEOUT_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(SMP_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(SMP_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(SMP_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(SMP_TIMEOUT_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(SMP_TIMEOUT_ISO_ROOT) -o $(SMP_TIMEOUT_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(SMP_TIMEOUT_ISO_IMAGE)
	# Exercise the feature-enabled kernel without its opt-in test argument.
	rm -rf $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)
	mkdir -p $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/boot/limine $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/EFI/BOOT
	cp $(SMP_TIMEOUT_KERNEL) $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/boot/shinu-kernel
	cp limine.conf $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(SMP_TIMEOUT_NO_ARG_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(SMP_TIMEOUT_NO_ARG_ISO_ROOT) -o $(SMP_TIMEOUT_NO_ARG_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(SMP_TIMEOUT_NO_ARG_ISO_IMAGE)
	# Exercise a normal kernel with the test argument present; it must ignore it.
	@test -f "$(KERNEL)" || { echo "Build the normal kernel first with 'make image'." >&2; exit 1; }
	rm -rf $(SMP_TIMEOUT_IGNORED_ISO_ROOT)
	mkdir -p $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/boot/limine $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/EFI/BOOT
	cp $(KERNEL) $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/boot/shinu-kernel
	cp limine-smp-timeout-test.conf $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(SMP_TIMEOUT_IGNORED_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(SMP_TIMEOUT_IGNORED_ISO_ROOT) -o $(SMP_TIMEOUT_IGNORED_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(SMP_TIMEOUT_IGNORED_ISO_IMAGE)
	rm -rf $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)
	mkdir -p $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/boot/limine $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/EFI/BOOT
	cp $(SMP_TIMEOUT_KERNEL) $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/boot/shinu-kernel
	cp limine-smp-ap-timer-timeout-test.conf $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(SMP_AP_TIMER_TIMEOUT_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(SMP_AP_TIMER_TIMEOUT_ISO_ROOT) -o $(SMP_AP_TIMER_TIMEOUT_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(SMP_AP_TIMER_TIMEOUT_ISO_IMAGE)
	# Delay the real ap_entry call until the BSP has committed Starting -> Failed.
	rm -rf $(SMP_TIMEOUT_LATE_ISO_ROOT)
	mkdir -p $(SMP_TIMEOUT_LATE_ISO_ROOT)/boot/limine $(SMP_TIMEOUT_LATE_ISO_ROOT)/EFI/BOOT
	cp $(SMP_TIMEOUT_KERNEL) $(SMP_TIMEOUT_LATE_ISO_ROOT)/boot/shinu-kernel
	cp limine-smp-timeout-late-test.conf $(SMP_TIMEOUT_LATE_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(SMP_TIMEOUT_LATE_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(SMP_TIMEOUT_LATE_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(SMP_TIMEOUT_LATE_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(SMP_TIMEOUT_LATE_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(SMP_TIMEOUT_LATE_ISO_ROOT) -o $(SMP_TIMEOUT_LATE_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(SMP_TIMEOUT_LATE_ISO_IMAGE)
	# The TLB timeout image uses the same isolated test kernel but a separate opt-in.
	rm -rf $(SMP_TLB_TIMEOUT_ISO_ROOT)
	mkdir -p $(SMP_TLB_TIMEOUT_ISO_ROOT)/boot/limine $(SMP_TLB_TIMEOUT_ISO_ROOT)/EFI/BOOT
	cp $(SMP_TIMEOUT_KERNEL) $(SMP_TLB_TIMEOUT_ISO_ROOT)/boot/shinu-kernel
	cp limine-smp-tlb-timeout-test.conf $(SMP_TLB_TIMEOUT_ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/common-bios/limine-bios.sys $(SMP_TLB_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-bios-cd.bin $(SMP_TLB_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/limine-uefi-cd.bin $(SMP_TLB_TIMEOUT_ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/bin/BOOTX64.EFI $(SMP_TLB_TIMEOUT_ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(SMP_TLB_TIMEOUT_ISO_ROOT) -o $(SMP_TLB_TIMEOUT_ISO_IMAGE)
	$(LIMINE_DIR)/bin/limine bios-install $(SMP_TLB_TIMEOUT_ISO_IMAGE)

qemu-disk:
	python3 scripts/qemu_disk.py --path "$(QEMU_DISK_IMAGE)" --size-gib "$(QEMU_DISK_SIZE_GIB)" --esp-size-mib "$(QEMU_ESP_SIZE_MIB)"

install-disk: kernel limine qemu-disk
	python3 scripts/qemu_esp.py --image "$(QEMU_DISK_IMAGE)" \
		--loader "$(LIMINE_DIR)/bin/BOOTX64.EFI" --kernel "$(KERNEL)" --config "$(LIMINE_CONFIG)"

run-disk: install-disk
	python3 scripts/qemu_uefi.py --disk "$(QEMU_DISK_IMAGE)" \
		--vars-image "$(OVMF_VARS_IMAGE)" --qemu "$(QEMU)" --memory "$(QEMU_MEMORY)" --cpus "$(QEMU_CPUS)" \
		--display "$(QEMU_DISPLAY)" --allow-guest-reboot --fresh-vars \
		$(if $(OVMF_CODE),--code "$(OVMF_CODE)") \
		$(if $(OVMF_VARS_TEMPLATE),--vars-template "$(OVMF_VARS_TEMPLATE)")

# The normal interactive ISO workflow uses OVMF so guest reboot/poweroff can
# call validated UEFI Runtime Services. Keep BIOS available as an explicit
# compatibility path where those commands correctly remain unsupported.
run: image qemu-disk
	python3 scripts/qemu_uefi.py --disk "$(QEMU_DISK_IMAGE)" \
		--vars-image "$(OVMF_VARS_IMAGE)" --iso "$(ISO_IMAGE)" \
		--qemu "$(QEMU)" --memory "$(QEMU_MEMORY)" --cpus "$(QEMU_CPUS)" \
		--display "$(QEMU_DISPLAY)" --allow-guest-reboot --fresh-vars \
		$(if $(OVMF_CODE),--code "$(OVMF_CODE)") \
		$(if $(OVMF_VARS_TEMPLATE),--vars-template "$(OVMF_VARS_TEMPLATE)")

run-bios: image qemu-disk
	$(QEMU) -machine q35 -smp $(QEMU_CPUS) -m $(QEMU_MEMORY) \
		-drive "id=shinu-disk,file=$(QEMU_DISK_IMAGE),if=none,format=raw" \
		-device pcie-root-port,id=rp1,bus=pcie.0,port=0x10,chassis=1,slot=5,addr=0x5 \
		-device pcie-pci-bridge,id=pcie_pci,bus=pcie.0,addr=0x3 \
		-device pci-bridge,id=pci.1,bus=pcie_pci,chassis_nr=2,addr=0x1 \
		-device virtio-blk-pci,drive=shinu-disk,bus=pci.1,addr=0x0,disable-legacy=on \
		-cdrom $(ISO_IMAGE) -boot order=d -serial stdio -no-reboot

clean:
	rm -rf build target

USERLAND_RUSTFLAGS = -C target-feature=-avx,-avx2,-avx512f,-fma -C relocation-model=static -C code-model=small -C link-arg=-Tlinker/x86_64-user.ld -C link-arg=--gc-sections -C codegen-units=1
SHINU_OS_VERSION := $(shell python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["package"]["version"])')

# Normal artifacts are isolated from the self-test feature build. The kernel
# embeds only this directory, preventing make userland-test from contaminating
# a subsequent normal image.
userland:
	cd userland && SHINU_OS_VERSION="$(SHINU_OS_VERSION)" CARGO_TARGET_DIR="$(abspath $(USERLAND_NORMAL_TARGET_DIR))" CARGO_ENCODED_RUSTFLAGS="$$(printf '%s' '$(USERLAND_RUSTFLAGS)' | tr ' ' '\037')" cargo +$(RUST_TOOLCHAIN) -Z build-std=core,alloc,compiler_builtins build --locked --release --target $(RUST_TARGET)
	python3 userland/scripts/validate_elf.py $(USERLAND_NORMAL_BIN_DIR)/sh $(USERLAND_NORMAL_BIN_DIR)/test $(USERLAND_NORMAL_BIN_DIR)/capacity $(USERLAND_NORMAL_BIN_DIR)/fault $(USERLAND_NORMAL_BIN_DIR)/edit $(USERLAND_NORMAL_BIN_DIR)/desktop $(USERLAND_NORMAL_BIN_DIR)/terminal $(USERLAND_NORMAL_BIN_DIR)/demo

userland-test:
	cd userland && SHINU_OS_VERSION="$(SHINU_OS_VERSION)" CARGO_TARGET_DIR="$(USERLAND_TEST_TARGET_DIR_ABS)" CARGO_ENCODED_RUSTFLAGS="$$(printf '%s' '$(USERLAND_RUSTFLAGS)' | tr ' ' '\037')" cargo +$(RUST_TOOLCHAIN) -Z build-std=core,alloc,compiler_builtins build --locked --release --target $(RUST_TARGET) --features qemu-self-test
	python3 userland/scripts/validate_elf.py $(USERLAND_TEST_BIN_DIR)/sh $(USERLAND_TEST_BIN_DIR)/test $(USERLAND_TEST_BIN_DIR)/capacity $(USERLAND_TEST_BIN_DIR)/fault $(USERLAND_TEST_BIN_DIR)/edit $(USERLAND_TEST_BIN_DIR)/desktop $(USERLAND_TEST_BIN_DIR)/terminal $(USERLAND_TEST_BIN_DIR)/demo
