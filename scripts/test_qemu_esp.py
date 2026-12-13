#!/usr/bin/env python3
"""Host-side validation and lifecycle tests for direct UEFI disk installation."""

from __future__ import annotations

import hashlib
import shutil
import struct
import tempfile
import unittest
import zlib
from unittest import mock
from pathlib import Path

import qemu_disk
import qemu_esp


class QemuEspTests(unittest.TestCase):
    def make_disk(self, directory: str) -> Path:
        path = Path(directory) / "disk.img"
        qemu_disk.ensure_disk_image(path, 2, 128)
        return path

    def write_sources(self, root: Path, version: int) -> dict[str, Path]:
        sources = {
            "loader": root / "BOOTX64.EFI",
            "kernel": root / "shinu-kernel",
            "config": root / "limine.conf",
        }
        sources["loader"].write_bytes(f"EFI-LOADER-v{version}".encode() * 100)
        sources["kernel"].write_bytes(f"KERNEL-v{version}".encode() * 1000)
        sources["config"].write_text(
            "timeout: 3\n/Shinu OS\nprotocol: limine\n"
            "kernel_path: boot():/boot/shinu-kernel\n"
        )
        return sources

    def read_esp_file(self, esp: qemu_esp.Esp, path: str, root: Path) -> bytes:
        destination = root / f"read-{len(list(root.iterdir()))}"
        self.assertTrue(esp.get("::" + path, destination), path)
        return destination.read_bytes()

    def write_esp_json(self, esp: qemu_esp.Esp, path: str, value: dict, root: Path) -> None:
        source = root / f"write-{len(list(root.iterdir()))}.json"
        source.write_bytes(qemu_esp._json_bytes(value))
        esp.put(source, "::" + path)

    def prepare_installed_disk(self, root: Path):
        image = self.make_disk(str(root))
        sources = self.write_sources(root, 1)
        offset, _, _ = qemu_esp._read_gpt(image)
        esp = qemu_esp.Esp(image, offset)
        unrelated = root / "unrelated.txt"
        unrelated.write_bytes(b"unrelated sentinel")
        esp.put(unrelated, "::/EFI/UNRELATED.TXT")

        self.assertTrue(qemu_esp.install(
            image, sources["loader"], sources["kernel"], sources["config"]
        ))
        self.write_sources(root, 2)
        self.assertTrue(qemu_esp.install(
            image, sources["loader"], sources["kernel"], sources["config"]
        ))

        manifest_file = root / "manifest.json"
        self.assertTrue(esp.get("::" + qemu_esp.MANIFEST, manifest_file))
        import json
        manifest = json.loads(manifest_file.read_text())
        self.assertTrue(all(manifest["previous"].values()))
        return image, esp, sources, manifest

    def rewrite_gpt_entries(self, image: Path, transform) -> None:
        sectors = image.stat().st_size // qemu_disk.SECTOR_SIZE
        with image.open("r+b") as stream:
            stream.seek(qemu_disk.SECTOR_SIZE)
            primary = bytearray(stream.read(qemu_disk.SECTOR_SIZE))
            backup_lba = struct.unpack_from("<Q", primary, 32)[0]
            primary_entries_lba = struct.unpack_from("<Q", primary, 72)[0]
            entry_count, entry_size = struct.unpack_from("<II", primary, 80)
            entries_size = entry_count * entry_size
            stream.seek(primary_entries_lba * qemu_disk.SECTOR_SIZE)
            entries = bytearray(stream.read(entries_size))
            transform(entries, sectors)
            entries_crc = zlib.crc32(entries) & 0xFFFFFFFF
            stream.seek(primary_entries_lba * qemu_disk.SECTOR_SIZE)
            stream.write(entries)
            stream.seek(backup_lba * qemu_disk.SECTOR_SIZE)
            backup = bytearray(stream.read(qemu_disk.SECTOR_SIZE))
            backup_entries_lba = struct.unpack_from("<Q", backup, 72)[0]
            stream.seek(backup_entries_lba * qemu_disk.SECTOR_SIZE)
            stream.write(entries)
            for lba in (1, backup_lba):
                stream.seek(lba * qemu_disk.SECTOR_SIZE)
                header = bytearray(stream.read(qemu_disk.SECTOR_SIZE))
                header_size = struct.unpack_from("<I", header, 12)[0]
                struct.pack_into("<I", header, 88, entries_crc)
                struct.pack_into("<I", header, 16, 0)
                struct.pack_into("<I", header, 16, zlib.crc32(header[:header_size]) & 0xFFFFFFFF)
                stream.seek(lba * qemu_disk.SECTOR_SIZE)
                stream.write(header)

    def test_discovers_esp_from_gpt_and_validates_fat32(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)
            offset, size, _ = qemu_esp._read_gpt(image)
            self.assertEqual(offset, qemu_disk.ESP_START_LBA * qemu_disk.SECTOR_SIZE)
            self.assertEqual(size, 128 * 1024**2)


    def test_rejects_missing_esp(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)
            self.rewrite_gpt_entries(image, lambda entries, _: entries.__setitem__(slice(0, 128), bytes(128)))
            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp._read_gpt(image)

    def test_rejects_duplicate_esp(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)

            def duplicate(entries, _):
                second = bytearray(entries[:128])
                second[16:32] = b"\x11" * 16
                struct.pack_into("<QQ", second, 32, 1_200_128, 1_462_271)
                entries[128:256] = second

            self.rewrite_gpt_entries(image, duplicate)
            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp._read_gpt(image)

    def test_rejects_out_of_bounds_esp(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)
            self.rewrite_gpt_entries(
                image,
                lambda entries, sectors: struct.pack_into("<Q", entries, 40, sectors + 10),
            )
            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp._read_gpt(image)

    def test_rejects_truncated_disk_image(self):
        with tempfile.TemporaryDirectory() as directory:
            image = Path(directory) / "disk.img"
            qemu_disk.ensure_disk_image(image, 3, 128)
            with image.open("r+b") as stream:
                stream.truncate(image.stat().st_size - qemu_disk.SECTOR_SIZE)
            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp._read_gpt(image)

    def test_rejects_invalid_fat32_geometry(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)
            with image.open("r+b") as stream:
                stream.seek(qemu_disk.ESP_START_LBA * qemu_disk.SECTOR_SIZE + 13)
                stream.write(b"\x03")
            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp._read_gpt(image)



    @unittest.skipUnless(
        all(shutil.which(tool) for tool in ("mcopy", "mmd", "mdir", "mdel")),
        "mtools is required for ESP manifest validation",
    )
    def test_malformed_manifest_fails_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image = self.make_disk(directory)
            loader = root / "BOOTX64.EFI"
            kernel = root / "shinu-kernel"
            config = root / "limine.conf"
            loader.write_bytes(b"EFI-LOADER")
            kernel.write_bytes(b"KERNEL")
            config.write_text("timeout: 3\n/Shinu OS\nprotocol: limine\nkernel_path: boot():/boot/shinu-kernel\n")
            offset, _, _ = qemu_esp._read_gpt(image)
            esp = qemu_esp.Esp(image, offset)
            esp.mkdir("::/EFI/SHINU")
            malformed = root / "malformed-manifest"
            malformed.write_bytes(b"{not-json")
            esp.put(malformed, "::" + qemu_esp.MANIFEST)

            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp.install(image, loader, kernel, config)
            for target in qemu_esp.FILES.values():
                self.assertFalse(esp.exists("::" + target))


    @unittest.skipUnless(
        all(shutil.which(tool) for tool in ("mcopy", "mmd", "mdir", "mdel")),
        "mtools is required for ESP ownership validation",
    )
    def test_malicious_manifest_backup_references_fail_closed(self):
        mutations = {
            "active fallback loader": lambda previous: previous.__setitem__(
                "loader", qemu_esp.FILES["loader"]
            ),
            "unrelated ESP file": lambda previous: previous.__setitem__(
                "loader", "/EFI/UNRELATED.TXT"
            ),
            "path traversal": lambda previous: previous.__setitem__(
                "loader", f"{qemu_esp.BACKUP}/../BOOT/BOOTX64.EFI"
            ),
            "outside backup namespace": lambda previous: previous.__setitem__(
                "loader", "/EFI/SHINU/transaction.json"
            ),
            "mismatched logical file": lambda previous: previous.__setitem__(
                "loader", f"{qemu_esp.BACKUP}/{'a' * 32}-kernel"
            ),
            "invalid transaction ID": lambda previous: previous.__setitem__(
                "loader", f"{qemu_esp.BACKUP}/{'A' * 32}-loader"
            ),
            "missing previous key": lambda previous: previous.pop("loader"),
            "extra previous key": lambda previous: previous.__setitem__(
                "other", None
            ),
        }
        for label, mutate in mutations.items():
            with self.subTest(state=label), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                image, esp, sources, manifest = self.prepare_installed_disk(root)
                unrelated_path = "/EFI/UNRELATED.TXT"
                backup_paths = [
                    value for value in manifest["previous"].values() if value is not None
                ]
                sentinels = {
                    path: self.read_esp_file(esp, path, root)
                    for path in (*qemu_esp.FILES.values(), *backup_paths, unrelated_path)
                }

                mutate(manifest["previous"])
                self.write_esp_json(esp, qemu_esp.MANIFEST, manifest, root)
                sources["kernel"].write_bytes(b"KERNEL-v3" * 1000)

                with self.assertRaisesRegex(qemu_esp.InstallError, "manual recovery"):
                    qemu_esp.install(
                        image, sources["loader"], sources["kernel"], sources["config"]
                    )

                for path, expected in sentinels.items():
                    with self.subTest(state=label, path=path):
                        self.assertEqual(self.read_esp_file(esp, path, root), expected)

                manifest_after = root / "manifest-after.json"
                self.assertTrue(esp.get("::" + qemu_esp.MANIFEST, manifest_after))
                self.assertEqual(
                    manifest_after.read_bytes(), qemu_esp._json_bytes(manifest)
                )

    @unittest.skipUnless(
        all(shutil.which(tool) for tool in ("mcopy", "mmd", "mdir", "mdel")),
        "mtools is required for nested transaction ownership validation",
    )
    def test_invalid_nested_previous_manifest_in_transaction_fails_closed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image, esp, sources, manifest = self.prepare_installed_disk(root)
            backup_paths = [
                value for value in manifest["previous"].values() if value is not None
            ]
            sentinels = {
                path: self.read_esp_file(esp, path, root)
                for path in (*qemu_esp.FILES.values(), *backup_paths, "/EFI/UNRELATED.TXT")
            }

            transaction_id = "c" * 32
            staged = {
                name: {
                    "path": f"{qemu_esp.STAGE}/pending-{name}",
                    "size": source.stat().st_size,
                    "sha256": qemu_esp._digest(source),
                }
                for name, source in sources.items()
            }
            previous = dict(manifest)
            previous["previous"] = dict(manifest["previous"])
            previous["previous"]["loader"] = qemu_esp.FILES["loader"]
            record = {
                "schema": qemu_esp.SCHEMA,
                "id": transaction_id,
                "staged": staged,
                "backups": {
                    name: f"{qemu_esp.BACKUP}/{transaction_id}-{name}"
                    for name in qemu_esp.FILES
                },
                "previous": previous,
            }
            self.write_esp_json(esp, qemu_esp.TRANSACTION, record, root)
            self.write_esp_json(esp, qemu_esp.STAGE_MARKER, record, root)
            sources["kernel"].write_bytes(b"KERNEL-v3" * 1000)

            with self.assertRaisesRegex(qemu_esp.InstallError, "manual recovery"):
                qemu_esp.install(
                    image, sources["loader"], sources["kernel"], sources["config"]
                )

            for path, expected in sentinels.items():
                with self.subTest(path=path):
                    self.assertEqual(self.read_esp_file(esp, path, root), expected)
            self.assertTrue(esp.exists("::" + qemu_esp.TRANSACTION))
            self.assertTrue(esp.exists("::" + qemu_esp.STAGE_MARKER))

    def test_json_state_rejects_duplicate_object_keys(self):
        with self.assertRaises(qemu_esp.DuplicateJsonKey):
            qemu_esp._unique_json_object([("loader", None), ("loader", "/EFI/BOOT/BOOTX64.EFI")])

    def test_manifest_validation_accepts_canonical_backup_references(self):
        transaction_id = "d" * 32
        manifest = {
            "schema": qemu_esp.SCHEMA,
            "files": {
                name: {
                    "path": path,
                    "size": 1,
                    "sha256": "0" * 64,
                }
                for name, path in qemu_esp.FILES.items()
            },
            "previous": {
                name: f"{qemu_esp.BACKUP}/{transaction_id}-{name}"
                for name in qemu_esp.FILES
            },
        }
        self.assertIs(qemu_esp._validate_manifest(manifest), manifest)
        first_install = dict(manifest)
        first_install["previous"] = {name: None for name in qemu_esp.FILES}
        self.assertIs(qemu_esp._validate_manifest(first_install), first_install)

    def test_refuses_unmanaged_active_boot_file(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image = self.make_disk(directory)
            loader = root / "BOOTX64.EFI"
            kernel = root / "shinu-kernel"
            config = root / "limine.conf"
            loader.write_bytes(b"EFI-LOADER")
            kernel.write_bytes(b"KERNEL")
            config.write_text("timeout: 3\n/Shinu OS\nprotocol: limine\nkernel_path: boot():/boot/shinu-kernel\n")
            offset, _, _ = qemu_esp._read_gpt(image)
            esp = qemu_esp.Esp(image, offset)
            esp.mkdir("::/boot")
            unknown = root / "unmanaged-kernel"
            unknown.write_bytes(b"user-owned-kernel")
            esp.put(unknown, "::/boot/shinu-kernel")

            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp.install(image, loader, kernel, config)
            with tempfile.TemporaryDirectory() as verify_dir:
                preserved = Path(verify_dir) / "kernel"
                self.assertTrue(esp.get("::/boot/shinu-kernel", preserved))
                self.assertEqual(preserved.read_bytes(), b"user-owned-kernel")

    def test_missing_mtools_fails_before_disk_writes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image = self.make_disk(directory)
            loader = root / "BOOTX64.EFI"
            kernel = root / "shinu-kernel"
            config = root / "limine.conf"
            loader.write_bytes(b"EFI-LOADER")
            kernel.write_bytes(b"KERNEL")
            config.write_text("timeout: 3\n/Shinu OS\nprotocol: limine\nkernel_path: boot():/boot/shinu-kernel\n")
            offsets = (0, qemu_disk.SECTOR_SIZE, qemu_disk.ESP_START_LBA * qemu_disk.SECTOR_SIZE)
            with image.open("rb") as stream:
                before = []
                for offset in offsets:
                    stream.seek(offset)
                    before.append(stream.read(qemu_disk.SECTOR_SIZE))
            with mock.patch("qemu_esp.shutil.which", return_value=None):
                with self.assertRaises(qemu_esp.InstallError):
                    qemu_esp.install(image, loader, kernel, config)
            with image.open("rb") as stream:
                for offset, expected in zip(offsets, before, strict=True):
                    stream.seek(offset)
                    self.assertEqual(stream.read(qemu_disk.SECTOR_SIZE), expected)

    def test_rejects_symlink_disk_images(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)
            link = Path(directory) / "disk-link.img"
            link.symlink_to(image)
            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp._read_gpt(link)

    def test_rejects_invalid_fat32_boot_sector_before_mtools(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)
            with image.open("r+b") as stream:
                stream.seek(qemu_disk.ESP_START_LBA * qemu_disk.SECTOR_SIZE + 510)
                stream.write(b"\x00\x00")
            with self.assertRaises(qemu_esp.InstallError):
                qemu_esp._read_gpt(image)

    def test_rejects_corrupt_partition_array_crc(self):
        with tempfile.TemporaryDirectory() as directory:
            image = self.make_disk(directory)
            with image.open("r+b") as stream:
                for lba in (2, image.stat().st_size // 512 - 33):
                    stream.seek(lba * 512)
                    entry = bytearray(stream.read(128))
                    entry[:16] = bytes(16)
                    stream.seek(lba * 512)
                    stream.write(entry)
            # Corrupting the partition array also invalidates its CRC.
            with self.assertRaises(qemu_disk.ImageError):
                qemu_esp._read_gpt(image)

    @unittest.skipUnless(
        all(shutil.which(tool) for tool in ("mcopy", "mmd", "mdir", "mdel")),
        "mtools is required for ESP lifecycle integration",
    )
    def test_install_is_idempotent_preserves_unrelated_data_and_keeps_backup(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image = self.make_disk(directory)
            loader = root / "BOOTX64.EFI"
            kernel = root / "shinu-kernel"
            config = root / "limine.conf"
            loader.write_bytes(b"EFI-LOADER-v1" * 100)
            kernel.write_bytes(b"KERNEL-v1" * 1000)
            config.write_text("timeout: 3\n/Shinu OS\nprotocol: limine\nkernel_path: boot():/boot/shinu-kernel\n")
            offset, _, _ = qemu_esp._read_gpt(image)
            esp = qemu_esp.Esp(image, offset)
            unrelated = root / "unrelated.txt"
            unrelated.write_bytes(b"keep-this-file")
            esp.put(unrelated, "::/EFI/UNRELATED.TXT")
            esp.mkdir("::/EFI/SHINU")
            esp.mkdir("::/EFI/SHINU/STAGE")
            stale_stage = root / "stale-stage"
            stale_stage.write_bytes(b"partial interrupted staging file")
            esp.put(stale_stage, "::/EFI/SHINU/STAGE/pending-kernel")
            stage_record = {
                "schema": qemu_esp.SCHEMA,
                "id": "a" * 32,
                "staged": {
                    name: {
                        "path": f"{qemu_esp.STAGE}/pending-{name}",
                        "size": source.stat().st_size,
                        "sha256": qemu_esp._digest(source),
                    }
                    for name, source in (("loader", loader), ("kernel", kernel), ("config", config))
                },
                "backups": {"loader": None, "kernel": None, "config": None},
                "previous": None,
            }
            stage_marker = root / "staging.json"
            stage_marker.write_bytes(qemu_esp._json_bytes(stage_record))
            esp.put(stage_marker, "::" + qemu_esp.STAGE_MARKER)

            with image.open("r+b") as stream:
                stream.seek(700 * 1024**2)
                stream.write(b"JFS-PERSISTENT-MARKER")
            with image.open("rb") as stream:
                stream.seek(0)
                gpt_primary_before = stream.read(34 * 512)
                stream.seek(-33 * 512, 2)
                gpt_backup_before = stream.read(33 * 512)
                stream.seek(700 * 1024**2)
                jfs_before = stream.read(len(b"JFS-PERSISTENT-MARKER"))

            self.assertTrue(qemu_esp.install(image, loader, kernel, config))
            self.assertFalse(qemu_esp.install(image, loader, kernel, config))

            kernel.write_bytes(b"KERNEL-v2" * 1000)
            self.assertTrue(qemu_esp.install(image, loader, kernel, config))

            with tempfile.TemporaryDirectory() as verify_dir:
                verify = Path(verify_dir)
                installed = verify / "kernel"
                self.assertTrue(esp.get("::/boot/shinu-kernel", installed))
                self.assertEqual(installed.read_bytes(), kernel.read_bytes())
                self.assertFalse(esp.exists("::/EFI/SHINU/STAGE/pending-kernel"))
                self.assertFalse(esp.exists("::" + qemu_esp.STAGE_MARKER))
                manifest_file = verify / "manifest"
                self.assertTrue(esp.get("::/EFI/SHINU/boot-manifest.json", manifest_file))
                import json
                manifest = json.loads(manifest_file.read_text())
                backup_path = manifest["previous"]["kernel"]
                self.assertIsNotNone(backup_path)
                backup = verify / "previous-kernel"
                self.assertTrue(esp.get("::" + backup_path, backup))
                self.assertEqual(hashlib.sha256(backup.read_bytes()).hexdigest(),
                                 hashlib.sha256(b"KERNEL-v1" * 1000).hexdigest())
                kernel.write_bytes(b"KERNEL-v3" * 1000)
                self.assertTrue(qemu_esp.install(image, loader, kernel, config))
                next_manifest = verify / "next-manifest"
                self.assertTrue(esp.get("::/EFI/SHINU/boot-manifest.json", next_manifest))
                next_backup_path = json.loads(next_manifest.read_text())["previous"]["kernel"]
                next_backup = verify / "next-previous-kernel"
                self.assertTrue(esp.get("::" + next_backup_path, next_backup))
                self.assertEqual(next_backup.read_bytes(), b"KERNEL-v2" * 1000)
                self.assertFalse(esp.exists("::" + backup_path))
                unrelated_after = verify / "unrelated"
                self.assertTrue(esp.get("::/EFI/UNRELATED.TXT", unrelated_after))
                self.assertEqual(unrelated_after.read_bytes(), b"keep-this-file")

            with image.open("rb") as stream:
                self.assertEqual(stream.read(34 * 512), gpt_primary_before)
                stream.seek(-33 * 512, 2)
                self.assertEqual(stream.read(33 * 512), gpt_backup_before)
                stream.seek(700 * 1024**2)
                self.assertEqual(stream.read(len(jfs_before)), jfs_before)


    @unittest.skipUnless(
        all(shutil.which(tool) for tool in ("mcopy", "mmd", "mdir", "mdel")),
        "mtools is required for ESP transaction recovery",
    )
    def test_recovers_interrupted_publication_from_verified_staging(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image = self.make_disk(directory)
            loader = root / "BOOTX64.EFI"
            kernel = root / "shinu-kernel"
            config = root / "limine.conf"
            loader.write_bytes(b"EFI-LOADER-RECOVERY")
            kernel.write_bytes(b"KERNEL-RECOVERY" * 100)
            config.write_text("timeout: 3\n/Shinu OS\nprotocol: limine\nkernel_path: boot():/boot/shinu-kernel\n")
            offset, _, _ = qemu_esp._read_gpt(image)
            esp = qemu_esp.Esp(image, offset)
            for path in (
                "::/EFI/SHINU", "::/EFI/SHINU/STAGE", "::/EFI/SHINU/BACKUP",
                "::/EFI/BOOT", "::/boot", "::/boot/limine",
            ):
                esp.mkdir(path)

            staged = {}
            for name, source in (("loader", loader), ("kernel", kernel), ("config", config)):
                path = f"{qemu_esp.STAGE}/pending-{name}"
                esp.put(source, "::" + path)
                staged[name] = {
                    "path": path,
                    "size": source.stat().st_size,
                    "sha256": qemu_esp._digest(source),
                }
            journal = root / "transaction.json"
            journal_record = {
                "schema": qemu_esp.SCHEMA,
                "id": "b" * 32,
                "staged": staged,
                "backups": {"loader": None, "kernel": None, "config": None},
                "previous": None,
            }
            journal.write_bytes(qemu_esp._json_bytes(journal_record))
            esp.put(journal, "::" + qemu_esp.TRANSACTION)
            esp.put(journal, "::" + qemu_esp.STAGE_MARKER)
            broken_manifest = root / "broken-manifest.json"
            broken_manifest.write_bytes(b"{partial")
            esp.put(broken_manifest, "::" + qemu_esp.MANIFEST)

            # Simulate a crash after the loader was published but before kernel/config.
            esp.put(loader, "::" + qemu_esp.FILES["loader"])
            self.assertTrue(qemu_esp.install(image, loader, kernel, config))

            with tempfile.TemporaryDirectory() as verify_dir:
                verify = Path(verify_dir)
                for name, source in (("loader", loader), ("kernel", kernel), ("config", config)):
                    installed = verify / name
                    self.assertTrue(esp.get("::" + qemu_esp.FILES[name], installed))
                    self.assertEqual(installed.read_bytes(), source.read_bytes())
            self.assertFalse(esp.exists("::" + qemu_esp.TRANSACTION))


    @unittest.skipUnless(
        all(shutil.which(tool) for tool in ("mcopy", "mmd", "mdir", "mdel")),
        "mtools is required for interrupted-journal recovery",
    )
    def test_discards_incomplete_journal_when_active_manifest_is_intact(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image = self.make_disk(directory)
            loader = root / "BOOTX64.EFI"
            kernel = root / "shinu-kernel"
            config = root / "limine.conf"
            loader.write_bytes(b"EFI-LOADER-STABLE")
            kernel.write_bytes(b"KERNEL-STABLE" * 100)
            config.write_text("timeout: 3\n/Shinu OS\nprotocol: limine\nkernel_path: boot():/boot/shinu-kernel\n")
            self.assertTrue(qemu_esp.install(image, loader, kernel, config))

            offset, _, _ = qemu_esp._read_gpt(image)
            esp = qemu_esp.Esp(image, offset)
            corrupt = root / "corrupt-transaction.json"
            corrupt.write_bytes(b"{incomplete")
            esp.put(corrupt, "::" + qemu_esp.TRANSACTION)

            self.assertFalse(qemu_esp.install(image, loader, kernel, config))
            self.assertFalse(esp.exists("::" + qemu_esp.TRANSACTION))


if __name__ == "__main__":
    unittest.main()
