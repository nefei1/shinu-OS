RUST_TOOLCHAIN ?= nightly-2026-06-07
RUST_TARGET ?= x86_64-unknown-none
BUILD_PROFILE ?= release

LIMINE_REPO ?= https://github.com/Limine-Bootloader/Limine.git
LIMINE_REF ?= v9.x-binary
LIMINE_DIR ?= tools/limine

QEMU ?= qemu-system-x86_64
QEMU_MEMORY ?= 512M

KERNEL := target/$(RUST_TARGET)/$(BUILD_PROFILE)/shinu-kernel
ISO_ROOT ?= build/iso-root
ISO_IMAGE ?= build/shinu.iso
LIMINE_CONFIG ?= limine.conf

.PHONY: all kernel limine image run clean

all: image

kernel:
	cargo +$(RUST_TOOLCHAIN) build --target $(RUST_TARGET) --profile $(BUILD_PROFILE)

limine:
	@if [ ! -d "$(LIMINE_DIR)/.git" ]; then \
		mkdir -p tools; \
		git clone --depth=1 --branch "$(LIMINE_REF)" "$(LIMINE_REPO)" "$(LIMINE_DIR)"; \
	fi
	$(MAKE) -C $(LIMINE_DIR)

image: kernel limine
	rm -rf $(ISO_ROOT)
	mkdir -p $(ISO_ROOT)/boot/limine $(ISO_ROOT)/EFI/BOOT
	cp $(KERNEL) $(ISO_ROOT)/boot/shinu-kernel
	cp $(LIMINE_CONFIG) $(ISO_ROOT)/boot/limine/limine.conf
	cp $(LIMINE_DIR)/limine-bios.sys $(ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/limine-bios-cd.bin $(ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/limine-uefi-cd.bin $(ISO_ROOT)/boot/limine/
	cp $(LIMINE_DIR)/BOOTX64.EFI $(ISO_ROOT)/EFI/BOOT/
	xorriso -as mkisofs -R -r -J \
		-b boot/limine/limine-bios-cd.bin \
		-no-emul-boot -boot-load-size 4 -boot-info-table \
		--efi-boot boot/limine/limine-uefi-cd.bin \
		-efi-boot-part --efi-boot-image --protective-msdos-label \
		$(ISO_ROOT) -o $(ISO_IMAGE)
	$(LIMINE_DIR)/limine bios-install $(ISO_IMAGE)

run: image
	$(QEMU) -machine q35 -m $(QEMU_MEMORY) -cdrom $(ISO_IMAGE) -serial stdio -no-reboot

clean:
	rm -rf build target
