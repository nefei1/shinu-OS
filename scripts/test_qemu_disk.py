#!/usr/bin/env python3
"""Host-side regression tests for the persistent QEMU disk image lifecycle."""

from __future__ import annotations

import struct
import tempfile
import unittest
from pathlib import Path

import qemu_disk


class QemuDiskTests(unittest.TestCase):
    def test_creates_valid_sparse_gpt_disk_with_fat32_esp(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "disk.img"
            self.assertTrue(qemu_disk.ensure_disk_image(path, 2, 128))
            self.assertEqual(path.stat().st_size, 2 * 1024**3)
            qemu_disk.validate_new_image(path, 2 * 1024**3)
            with path.open("rb") as image:
                self.assertEqual(qemu_disk._read_sector(image, 1)[:8], b"EFI PART")
                self.assertEqual(qemu_disk._read_sector(image, 2)[0:16],
                                 qemu_disk.ESP_TYPE)

    def test_new_images_receive_unique_gpt_identifiers(self):
        with tempfile.TemporaryDirectory() as directory:
            identifiers = []
            for name in ("first.img", "second.img"):
                path = Path(directory) / name
                qemu_disk.ensure_disk_image(path, 2, 128)
                with path.open("rb") as image:
                    disk_guid = qemu_disk._read_sector(image, 1)[56:72]
                    esp_guid = qemu_disk._read_sector(image, 2)[16:32]
                self.assertTrue(any(disk_guid))
                self.assertTrue(any(esp_guid))
                self.assertNotEqual(disk_guid, esp_guid)
                identifiers.append((disk_guid, esp_guid))

            self.assertNotEqual(identifiers[0][0], identifiers[1][0])
            self.assertNotEqual(identifiers[0][1], identifiers[1][1])

    def test_creates_and_preserves_a_writable_fat32_root_partition(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "fat32-root.img"
            self.assertTrue(qemu_disk.ensure_fat32_root_image(path, 2, 128))
            qemu_disk.validate_fat32_root_image(path)
            with path.open("r+b") as image:
                entries = qemu_disk._read_sector(image, 2)
                root_entry = entries[
                    qemu_disk.GPT_ENTRY_SIZE:2 * qemu_disk.GPT_ENTRY_SIZE
                ]
                self.assertEqual(root_entry[:16], qemu_disk.BASIC_DATA_TYPE)
                root_start, root_end = struct.unpack_from("<QQ", root_entry, 32)
                self.assertGreater(root_end, root_start)
                boot = qemu_disk._read_sector(image, root_start)
                self.assertEqual(boot[71:82], b"SHINU ROOT ")
                marker_lba = root_start + 100_000
                image.seek(marker_lba * qemu_disk.SECTOR_SIZE)
                image.write(b"fat32-root-preserved")

            self.assertFalse(qemu_disk.ensure_fat32_root_image(path, 8, 512))
            with path.open("rb") as image:
                image.seek(marker_lba * qemu_disk.SECTOR_SIZE)
                self.assertEqual(
                    image.read(len(b"fat32-root-preserved")),
                    b"fat32-root-preserved",
                )


    def test_existing_image_is_never_recreated_or_resized(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "disk.img"
            qemu_disk.ensure_disk_image(path, 2, 128)
            with path.open("r+b") as image:
                image.seek(700 * 1024**2)
                image.write(b"persistent-user-data")
            before = path.stat().st_size
            with path.open("rb") as image:
                image.seek(700 * 1024**2)
                marker = image.read(len(b"persistent-user-data"))
            self.assertFalse(qemu_disk.ensure_disk_image(path, 8, 512))
            self.assertEqual(path.stat().st_size, before)
            with path.open("rb") as image:
                image.seek(700 * 1024**2)
                self.assertEqual(image.read(len(marker)), marker)

    def test_malformed_existing_image_is_rejected_without_replacement(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "disk.img"
            path.write_bytes(b"not-a-disk" + bytes(502))
            before = path.read_bytes()
            with self.assertRaises(qemu_disk.ImageError):
                qemu_disk.ensure_disk_image(path, 8, 512)
            self.assertEqual(path.read_bytes(), before)

    def test_gpt_crc_corruption_is_detected(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "disk.img"
            qemu_disk.ensure_disk_image(path, 2, 128)
            with path.open("r+b") as image:
                image.seek(512 + 16)
                image.write(b"\x00\x00\x00\x00")
            with self.assertRaises(qemu_disk.ImageError):
                qemu_disk.validate_new_image(path)


if __name__ == "__main__":
    unittest.main()
