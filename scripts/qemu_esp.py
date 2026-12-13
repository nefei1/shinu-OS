#!/usr/bin/env python3
"""Safely install Shinu's UEFI boot files into the ESP of its QEMU disk image."""

from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import struct
import subprocess
import tempfile
import uuid
from pathlib import Path

import qemu_disk

SECTOR = 512
MANIFEST = "/EFI/SHINU/boot-manifest.json"
TRANSACTION = "/EFI/SHINU/transaction.json"
STAGE = "/EFI/SHINU/STAGE"
BACKUP = "/EFI/SHINU/BACKUP"
SCHEMA = 1
FILES = {
    "loader": "/EFI/BOOT/BOOTX64.EFI",
    "kernel": "/boot/shinu-kernel",
    "config": "/boot/limine/limine.conf",
}


class InstallError(RuntimeError):
    """The disk or ESP cannot be safely updated."""


def _read_gpt(path: Path) -> tuple[int, int, bytes]:
    if path.is_symlink() or not path.is_file():
        raise InstallError(f"disk image must be a regular, non-symlink file: {path}")
    size = path.stat().st_size
    if size < 2 * 1024**3 or size % SECTOR:
        raise InstallError("disk image must be at least 2 GiB and sector-aligned")
    sectors = size // SECTOR
    with path.open("rb") as image:
        mbr = qemu_disk._read_sector(image, 0)
        if mbr[510:512] != b"\x55\xaa":
            raise InstallError("protective MBR signature is invalid")
        protective = [
            i for i in range(4)
            if mbr[446 + i * 16 + 4] == 0xEE
        ]
        if len(protective) != 1:
            raise InstallError("disk must have exactly one protective GPT MBR entry")
        protective_entry = mbr[446 + protective[0] * 16:462 + protective[0] * 16]
        start_lba, sector_count = struct.unpack_from("<II", protective_entry, 8)
        extra_types = [
            mbr[446 + index * 16 + 4]
            for index in range(4) if index != protective[0]
        ]
        if (
            protective_entry[0] != 0 or start_lba != 1 or
            not 0 < sector_count <= sectors - 1 or any(extra_types)
        ):
            raise InstallError("protective MBR contains invalid or hybrid partition entries")
        entries, first_usable, last_usable = qemu_disk._validate_gpt(image, sectors)
        entry_sectors = qemu_disk.GPT_ENTRY_SECTORS
        for lba, expected_entries in ((1, 2), (sectors - 1, sectors - 1 - entry_sectors)):
            header = qemu_disk._read_sector(image, lba)
            entries_lba = struct.unpack_from("<Q", header, 72)[0]
            current, alternate, first, last = struct.unpack_from("<QQQQ", header, 24)
            if entries_lba != expected_entries:
                raise InstallError("GPT partition-entry array is outside the canonical safe location")
            if (first, last) != (first_usable, last_usable):
                raise InstallError("GPT usable-LBA ranges disagree")
            if current >= sectors or alternate >= sectors:
                raise InstallError("GPT header references an out-of-bounds LBA")

        partitions = []
        partition_guids = set()
        esp_entries = []
        for index in range(qemu_disk.GPT_ENTRY_COUNT):
            entry = entries[index * qemu_disk.GPT_ENTRY_SIZE:(index + 1) * qemu_disk.GPT_ENTRY_SIZE]
            if not any(entry[:16]):
                if any(entry):
                    raise InstallError("unused GPT entry contains non-zero metadata")
                continue
            if not any(entry[16:32]) or entry[16:32] in partition_guids:
                raise InstallError("GPT partition has a zero or duplicate unique GUID")
            partition_guids.add(entry[16:32])
            start, end = struct.unpack_from("<QQ", entry, 32)
            if start < first_usable or end > last_usable or end < start:
                raise InstallError("GPT partition bounds are invalid")
            partitions.append((start, end))
            if entry[:16] == qemu_disk.ESP_TYPE:
                esp_entries.append((start, end))
        partitions.sort()
        for previous, current in zip(partitions, partitions[1:]):
            if current[0] <= previous[1]:
                raise InstallError("GPT partitions overlap")
        if len(esp_entries) != 1:
            raise InstallError("disk must contain exactly one EFI System Partition")
        start, end = esp_entries[0]
        if start % 2048:
            raise InstallError("EFI System Partition is not 1 MiB aligned")
        boot = qemu_disk._read_sector(image, start)
        if boot[510:512] != b"\x55\xaa":
            raise InstallError("ESP FAT boot-sector signature is invalid")
        bps = struct.unpack_from("<H", boot, 11)[0]
        spc, reserved, fats = boot[13], struct.unpack_from("<H", boot, 14)[0], boot[16]
        total = struct.unpack_from("<I", boot, 32)[0]
        fat_size = struct.unpack_from("<I", boot, 36)[0]
        root_cluster = struct.unpack_from("<I", boot, 44)[0]
        partition_sectors = end - start + 1
        if (
            bps != SECTOR or spc == 0 or spc & (spc - 1) or
            reserved < 1 or fats != 2 or total != partition_sectors or
            fat_size == 0 or root_cluster < 2
        ):
            raise InstallError("ESP FAT32 BPB geometry is invalid")
        data_sectors = total - reserved - fats * fat_size
        clusters = data_sectors // spc
        if (
            data_sectors <= 0 or not 65_525 <= clusters <= 0x0FFF_FFEE or
            root_cluster > clusters + 1
        ):
            raise InstallError("ESP is not a valid FAT32 volume")
        fsinfo_sector = struct.unpack_from("<H", boot, 48)[0]
        if fsinfo_sector >= reserved:
            raise InstallError("FAT32 FSInfo sector is outside the reserved area")
        fsinfo = qemu_disk._read_sector(image, start + fsinfo_sector)
        if (
            struct.unpack_from("<I", fsinfo, 0)[0] != 0x41615252 or
            struct.unpack_from("<I", fsinfo, 484)[0] != 0x61417272 or
            struct.unpack_from("<I", fsinfo, 508)[0] != 0xAA550000
        ):
            raise InstallError("FAT32 FSInfo signatures are invalid")
        if (start + total) > sectors:
            raise InstallError("ESP extends beyond the disk image")
        return start * SECTOR, partition_sectors * SECTOR, boot


def _run(args: list[str]) -> subprocess.CompletedProcess[str]:
    try:
        return subprocess.run(args, check=True, text=True, capture_output=True)
    except FileNotFoundError as error:
        raise InstallError(f"required mtools utility is missing: {args[0]}") from error
    except subprocess.CalledProcessError as error:
        detail = (error.stderr or error.stdout or "").strip()
        raise InstallError(f"{args[0]} failed: {detail or 'unknown mtools error'}") from error


class Esp:
    def __init__(self, image: Path, offset: int):
        self.image = image
        self.spec = f"{image}@@{offset}"

    @staticmethod
    def _fat_path(path: str) -> str:
        return "::" + path.removeprefix("::")

    def exists(self, path: str) -> bool:
        with tempfile.TemporaryDirectory(prefix="shinu-esp-probe-") as directory:
            target = Path(directory) / "probe"
            result = subprocess.run(
                ["mcopy", "-i", self.spec, self._fat_path(path), str(target)],
                text=True, capture_output=True,
            )
            return result.returncode == 0 and target.is_file()

    def directory(self, path: str) -> bool:
        result = subprocess.run(
            ["mdir", "-i", self.spec, self._fat_path(path)],
            text=True, capture_output=True,
        )
        return result.returncode == 0

    def mkdir(self, path: str) -> None:
        if self.directory(path):
            return
        _run(["mmd", "-i", self.spec, self._fat_path(path)])

    def put(self, source: Path, destination: str) -> None:
        _run(["mcopy", "-o", "-i", self.spec, str(source), self._fat_path(destination)])

    def get(self, source: str, destination: Path) -> bool:
        result = subprocess.run(
            ["mcopy", "-i", self.spec, self._fat_path(source), str(destination)],
            text=True, capture_output=True,
        )
        return result.returncode == 0 and destination.is_file()

    def delete(self, path: str) -> None:
        result = subprocess.run(
            ["mdel", "-i", self.spec, self._fat_path(path)],
            text=True, capture_output=True,
        )
        if result.returncode != 0 and self.exists(path):
            raise InstallError(f"could not remove installer transaction file {path}")


def _digest(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            hasher.update(chunk)
    return hasher.hexdigest()


def _read_esp(esp: Esp, path: str, directory: Path) -> bytes | None:
    target = directory / f"readback-{uuid.uuid4().hex}"
    if not esp.get(path, target):
        return None
    return target.read_bytes()


def _json_bytes(value: object) -> bytes:
    return (json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n").encode()


def _read_json(esp: Esp, path: str, directory: Path) -> dict | None:
    data = _read_esp(esp, path, directory)
    if data is None:
        return None
    try:
        value = json.loads(data)
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise InstallError(f"invalid JSON in ESP state file {path}") from error
    if not isinstance(value, dict) or value.get("schema") != SCHEMA:
        raise InstallError(f"unsupported or malformed ESP state file: {path}")
    return value


def _verify_files(esp: Esp, entries: dict, directory: Path) -> bool:
    for name, metadata in entries.items():
        data = _read_esp(esp, metadata.get("path", FILES[name]), directory)
        if data is None or len(data) != metadata["size"] or hashlib.sha256(data).hexdigest() != metadata["sha256"]:
            return False
    return True


def _manifest_matches_active(esp: Esp, manifest: dict, directory: Path) -> bool:
    files = manifest.get("files")
    if not isinstance(files, dict) or set(files) != set(FILES):
        return False
    for name in FILES:
        metadata = files[name]
        if (
            not isinstance(metadata, dict) or
            metadata.get("path") != FILES[name] or
            not isinstance(metadata.get("size"), int) or
            not isinstance(metadata.get("sha256"), str)
        ):
            return False
    return _verify_files(esp, files, directory)


def install(image: Path, loader: Path, kernel: Path, config: Path) -> bool:
    for utility in ("mcopy", "mmd", "mdir", "mdel"):
        if shutil.which(utility) is None:
            raise InstallError(f"required mtools utility is not installed: {utility}")
    sources = {"loader": loader, "kernel": kernel, "config": config}
    try:
        config_lines = {line.strip() for line in config.read_text(encoding="utf-8").splitlines()}
    except (OSError, UnicodeDecodeError) as error:
        raise InstallError(f"could not read Limine configuration: {error}") from error
    if "kernel_path: boot():/boot/shinu-kernel" not in config_lines:
        raise InstallError("Limine configuration must load boot():/boot/shinu-kernel")
    for name, path in sources.items():
        if path.is_symlink() or not path.is_file():
            raise InstallError(f"{name} input must be a regular file: {path}")
    offset, esp_size, _ = _read_gpt(image)
    payload_size = sum(path.stat().st_size for path in sources.values())
    if esp_size < payload_size * 2 + 16 * 1024 * 1024:
        raise InstallError("ESP is too small for staged boot files and a recovery copy")

    esp = Esp(image, offset)
    with tempfile.TemporaryDirectory(prefix="shinu-esp-install-") as temporary:
        temp = Path(temporary)
        if not esp.directory("::/EFI"):
            raise InstallError("ESP is missing its EFI directory")
        for target in FILES.values():
            if esp.directory("::" + target) and not esp.exists("::" + target):
                raise InstallError(f"directory already occupies Shinu boot-file path {target}")
        esp.mkdir("::/EFI/BOOT")
        esp.mkdir("::/boot")
        esp.mkdir("::/EFI/SHINU")
        esp.mkdir(f"::{STAGE}")
        esp.mkdir(f"::{BACKUP}")
        esp.mkdir("::/boot/limine")

        if (
            (esp.directory("::" + MANIFEST) and not esp.exists("::" + MANIFEST)) or
            (esp.directory("::" + TRANSACTION) and not esp.exists("::" + TRANSACTION))
        ):
            raise InstallError("an ESP state-file path is occupied by a directory")
        transaction_error = None
        try:
            transaction = _read_json(esp, f"::{TRANSACTION}", temp)
        except InstallError as error:
            transaction = None
            transaction_error = error
        try:
            manifest = _read_json(esp, f"::{MANIFEST}", temp)
        except InstallError:
            if transaction is None:
                raise
            # A valid transaction is sufficient to republish a manifest interrupted
            # after the active boot files were verified and written.
            manifest = None
        if transaction_error is not None:
            if (
                (manifest is not None and _manifest_matches_active(esp, manifest, temp)) or
                (manifest is None and all(not esp.exists(f"::{target}") for target in FILES.values()))
            ):
                # The journal was interrupted before publication; active files are
                # still intact, so discard it and retry from the deterministic stage.
                esp.delete(f"::{TRANSACTION}")
            else:
                raise transaction_error
        desired = {
            "schema": SCHEMA,
            "files": {
                name: {
                    "path": FILES[name],
                    "size": path.stat().st_size,
                    "sha256": _digest(path),
                }
                for name, path in sources.items()
            },
        }

        requested_files = desired["files"]
        resuming_transaction = transaction is not None
        if transaction is not None:
            staged = transaction.get("staged")
            if not isinstance(staged, dict) or set(staged) != set(FILES):
                raise InstallError("interrupted install journal is malformed; manual recovery required")
            for name, metadata in staged.items():
                stage_path = metadata.get("path", "") if isinstance(metadata, dict) else ""
                if (
                    not isinstance(metadata, dict) or
                    not isinstance(stage_path, str) or
                    not stage_path.startswith(STAGE + "/") or
                    ".." in stage_path.split("/") or
                    stage_path.count("/") != STAGE.count("/") + 1 or
                    not stage_path.endswith("-" + name)
                ):
                    raise InstallError("interrupted install journal references an unsafe staging path")
                if not isinstance(metadata.get("size"), int) or not isinstance(metadata.get("sha256"), str):
                    raise InstallError("interrupted install journal has invalid file metadata")
            if not _verify_files(esp, staged, temp):
                raise InstallError("staged boot files are incomplete; previous installation retained for manual recovery")
            desired = {"schema": SCHEMA, "files": staged}
        else:
            if manifest is None:
                for target in FILES.values():
                    if esp.exists(f"::{target}"):
                        raise InstallError(f"unmanaged file already occupies {target}; refusing to overwrite")
            elif not _manifest_matches_active(esp, manifest, temp):
                raise InstallError("installed Shinu files do not match their manifest; refusing to overwrite")
            if manifest is not None and manifest.get("files") == desired["files"] and _verify_files(esp, desired["files"], temp):
                print("Shinu UEFI boot files are already current.")
                return False

            transaction_id = "pending"
            staged_paths = {}
            backup_paths = {}
            for name, source in sources.items():
                stage_path = f"{STAGE}/{transaction_id}-{name}"
                esp.put(source, f"::{stage_path}")
                staged_paths[name] = {
                    **desired["files"][name],
                    "path": stage_path,
                }
                backup_path = f"{BACKUP}/previous-{name}"
                if manifest is not None and esp.exists(f"::{FILES[name]}"):
                    with tempfile.TemporaryDirectory(prefix="shinu-backup-") as backup_temp:
                        local = Path(backup_temp) / name
                        if not esp.get(f"::{FILES[name]}", local):
                            raise InstallError(f"could not read existing managed file {FILES[name]} for backup")
                        esp.put(local, f"::{backup_path}")
                        with tempfile.TemporaryDirectory(prefix="shinu-backup-check-") as verify_temp:
                            copied = Path(verify_temp) / name
                            if not esp.get(f"::{backup_path}", copied) or _digest(copied) != _digest(local):
                                raise InstallError(f"could not verify recovery copy for {FILES[name]}")
                    backup_paths[name] = backup_path
                else:
                    backup_paths[name] = None

            if not _verify_files(esp, staged_paths, temp):
                raise InstallError("staged ESP files failed read-back verification")
            journal = {
                "schema": SCHEMA,
                "staged": staged_paths,
                "backups": backup_paths,
            }
            journal_file = temp / "transaction.json"
            journal_file.write_bytes(_json_bytes(journal))
            esp.put(journal_file, f"::{TRANSACTION}")
            transaction = journal
            desired = {"schema": SCHEMA, "files": staged_paths}

        for name in ("loader", "kernel", "config"):
            stage_path = desired["files"][name]["path"]
            with tempfile.TemporaryDirectory(prefix="shinu-stage-") as stage_temp:
                local = Path(stage_temp) / name
                if not esp.get(f"::{stage_path}", local):
                    raise InstallError(f"staged {name} disappeared; recovery required")
                esp.put(local, f"::{FILES[name]}")
        published = {
            name: {**metadata, "path": FILES[name]}
            for name, metadata in desired["files"].items()
        }
        if not _verify_files(esp, published, temp):
            raise InstallError("published boot files failed read-back verification; transaction retained")

        final_manifest = {
            "schema": SCHEMA,
            "files": {
                name: {
                    "path": FILES[name],
                    "size": desired["files"][name]["size"],
                    "sha256": desired["files"][name]["sha256"],
                }
                for name in FILES
            },
            "previous": transaction.get("backups", {}) if transaction else {},
        }
        manifest_file = temp / "manifest.json"
        manifest_file.write_bytes(_json_bytes(final_manifest))
        esp.put(manifest_file, f"::{MANIFEST}")
        esp.delete(f"::{TRANSACTION}")
        print("Installed and verified Shinu UEFI boot files in the ESP.")
        if resuming_transaction and any(
            requested_files[name]["size"] != desired["files"][name]["size"] or
            requested_files[name]["sha256"] != desired["files"][name]["sha256"]
            for name in FILES
        ):
            return install(image, loader, kernel, config)
        return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", type=Path, required=True)
    parser.add_argument("--loader", type=Path, required=True)
    parser.add_argument("--kernel", type=Path, required=True)
    parser.add_argument("--config", type=Path, default=Path("limine.conf"))
    args = parser.parse_args()
    try:
        install(args.image.expanduser(), args.loader, args.kernel, args.config)
    except (OSError, InstallError, qemu_disk.ImageError, ValueError, struct.error) as error:
        parser.exit(2, f"UEFI disk install: {error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
