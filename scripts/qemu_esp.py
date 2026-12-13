#!/usr/bin/env python3
"""Safely install Shinu's UEFI boot files into the ESP of its QEMU disk image."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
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
STAGE_MARKER = f"{STAGE}/staging.json"
BACKUP = "/EFI/SHINU/BACKUP"
SCHEMA = 1
FILES = {
    "loader": "/EFI/BOOT/BOOTX64.EFI",
    "kernel": "/boot/shinu-kernel",
    "config": "/boot/limine/limine.conf",
}


class InstallError(RuntimeError):
    """The disk or ESP cannot be safely updated."""


class InvalidStateJson(InstallError):
    """A persisted installer state file is not valid JSON."""


class DuplicateJsonKey(ValueError):
    """A persisted JSON object contains a duplicate key."""


def _unique_json_object(pairs: list[tuple[str, object]]) -> dict:
    value = {}
    for key, item in pairs:
        if key in value:
            raise DuplicateJsonKey(f"duplicate JSON key {key!r}")
        value[key] = item
    return value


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
        value = json.loads(data, object_pairs_hook=_unique_json_object)
    except DuplicateJsonKey as error:
        raise InstallError(
            f"duplicate key in ESP state file {path}: {error}; manual recovery required"
        ) from error
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise InvalidStateJson(
            f"invalid JSON in ESP state file {path}; manual recovery required"
        ) from error
    if (
        not isinstance(value, dict) or
        type(value.get("schema")) is not int or
        value.get("schema") != SCHEMA
    ):
        raise InstallError(f"unsupported or malformed ESP state file: {path}; manual recovery required")
    return value


def _write_json(esp: Esp, path: str, value: dict, directory: Path) -> None:
    local = directory / Path(path).name
    local.write_bytes(_json_bytes(value))
    esp.put(local, "::" + path)
    if _read_json(esp, "::" + path, directory) != value:
        raise InstallError(f"ESP state file failed read-back verification: {path}")


def _verify_files(esp: Esp, entries: dict, directory: Path) -> bool:
    for name, metadata in entries.items():
        data = _read_esp(esp, metadata["path"], directory)
        if (
            data is None or len(data) != metadata["size"] or
            hashlib.sha256(data).hexdigest() != metadata["sha256"]
        ):
            return False
    return True


def _validate_file_metadata(name: str, metadata: object, path: str, field: str) -> None:
    if not isinstance(metadata, dict) or set(metadata) != {"path", "size", "sha256"}:
        raise InstallError(f"{field} metadata is malformed; manual recovery required")
    if metadata["path"] != path:
        raise InstallError(f"{field}.path is not the canonical Shinu path; manual recovery required")
    if type(metadata["size"]) is not int or metadata["size"] <= 0:
        raise InstallError(f"{field}.size must be a positive integer; manual recovery required")
    digest = metadata["sha256"]
    if not isinstance(digest, str) or re.fullmatch(r"[0-9a-f]{64}", digest) is None:
        raise InstallError(f"{field}.sha256 is not a lowercase SHA-256 digest; manual recovery required")


def _validate_backup_reference(name: str, path: object, field: str) -> str | None:
    if path is None:
        return None
    if (
        not isinstance(path, str) or
        re.fullmatch(rf"{re.escape(BACKUP)}/[0-9a-f]{{32}}-{re.escape(name)}", path) is None
    ):
        raise InstallError(f"{field} is not a canonical Shinu backup path; manual recovery required")
    return path


def _validate_manifest(manifest: object, field: str = "ESP boot manifest") -> dict:
    if (
        not isinstance(manifest, dict) or
        set(manifest) != {"schema", "files", "previous"} or
        type(manifest.get("schema")) is not int or manifest["schema"] != SCHEMA
    ):
        raise InstallError(f"{field} is malformed or has an unsupported schema; manual recovery required")

    files = manifest["files"]
    if not isinstance(files, dict) or set(files) != set(FILES):
        raise InstallError(f"{field}.files must contain exactly the Shinu boot files; manual recovery required")
    for name in FILES:
        _validate_file_metadata(name, files[name], FILES[name], f"{field}.files.{name}")

    previous = manifest["previous"]
    if not isinstance(previous, dict) or set(previous) != set(FILES):
        raise InstallError(f"{field}.previous must contain exactly the Shinu boot files; manual recovery required")
    for name in FILES:
        _validate_backup_reference(name, previous[name], f"{field}.previous.{name}")
    return manifest


def _validate_transaction_record(
    record: object, field: str = "ESP staging ownership record"
) -> tuple[dict, dict, str, dict | None]:
    expected_keys = {"schema", "id", "staged", "backups", "previous"}
    if (
        not isinstance(record, dict) or set(record) != expected_keys or
        type(record.get("schema")) is not int or record["schema"] != SCHEMA
    ):
        raise InstallError(f"{field} is malformed or has an unsupported schema; manual recovery required")

    transaction_id = record["id"]
    staged = record["staged"]
    backups = record["backups"]
    previous = record["previous"]
    if not isinstance(transaction_id, str) or re.fullmatch(r"[0-9a-f]{32}", transaction_id) is None:
        raise InstallError(f"{field}.id is not a canonical transaction ID; manual recovery required")
    if not isinstance(staged, dict) or set(staged) != set(FILES):
        raise InstallError(f"{field}.staged must contain exactly the Shinu boot files; manual recovery required")
    if not isinstance(backups, dict) or set(backups) != set(FILES):
        raise InstallError(f"{field}.backups must contain exactly the Shinu boot files; manual recovery required")

    for name in FILES:
        _validate_file_metadata(
            name, staged[name], f"{STAGE}/pending-{name}", f"{field}.staged.{name}"
        )
        backup_path = backups[name]
        if backup_path is not None and backup_path != f"{BACKUP}/{transaction_id}-{name}":
            raise InstallError(
                f"{field}.backups.{name} is not owned by this transaction; manual recovery required"
            )

    if previous is not None:
        _validate_manifest(previous, f"{field}.previous")
    return staged, backups, transaction_id, previous


def _manifest_matches_active(esp: Esp, manifest: dict, directory: Path) -> bool:
    _validate_manifest(manifest)
    return _verify_files(esp, manifest["files"], directory)


def _verify_backups(
    esp: Esp, previous: dict | None, backups: dict, directory: Path
) -> bool:
    if previous is None:
        return all(path is None for path in backups.values())
    _validate_manifest(previous, "ESP transaction.previous")
    for name in FILES:
        backup_path = backups[name]
        if backup_path is None:
            return False
        data = _read_esp(esp, backup_path, directory)
        metadata = previous["files"][name]
        if (
            data is None or len(data) != metadata["size"] or
            hashlib.sha256(data).hexdigest() != metadata["sha256"]
        ):
            return False
    return True


def _manifest_matches_record(
    esp: Esp, manifest: dict, staged: dict, directory: Path
) -> bool:
    _validate_manifest(manifest)
    for name in FILES:
        active = manifest["files"][name]
        pending = staged[name]
        if active["size"] != pending["size"] or active["sha256"] != pending["sha256"]:
            return False
    return _manifest_matches_active(esp, manifest, directory)


def _active_state_is_intact(esp: Esp, manifest: dict | None, directory: Path) -> bool:
    if manifest is not None:
        return _manifest_matches_active(esp, manifest, directory)
    return all(not esp.exists(f"::{target}") for target in FILES.values())


def _restore_manifest(esp: Esp, manifest: dict, directory: Path) -> None:
    _write_json(esp, MANIFEST, manifest, directory)


def _discard_uncommitted_staging(
    esp: Esp, record: dict, manifest: dict | None, directory: Path
) -> None:
    staged, backups, _, _ = _validate_transaction_record(record)
    if manifest is not None:
        _validate_manifest(manifest)
    if not _active_state_is_intact(esp, manifest, directory):
        raise InstallError("staging state exists but active boot files changed without a valid transaction; manual recovery required")
    for name in FILES:
        esp.delete(f"::{STAGE}/pending-{name}")
    retained_backups = (
        set(manifest["previous"].values()) if manifest is not None else set()
    )
    for name in FILES:
        backup_path = _validate_backup_reference(
            name, backups[name], f"ESP transaction.backups.{name}"
        )
        if backup_path is not None and backup_path not in retained_backups:
            esp.delete("::" + backup_path)
    esp.delete("::" + STAGE_MARKER)
    esp.delete(f"::{TRANSACTION}")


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

        state_paths = (MANIFEST, TRANSACTION, STAGE_MARKER)
        if any(
            esp.directory("::" + path) and not esp.exists("::" + path)
            for path in state_paths
        ):
            raise InstallError("an ESP installer-state path is occupied by a directory")
        transaction_error = None
        try:
            transaction = _read_json(esp, f"::{TRANSACTION}", temp)
        except InstallError as error:
            transaction = None
            transaction_error = error
        if transaction is not None:
            _validate_transaction_record(transaction, "ESP transaction")

        try:
            marker_record = _read_json(esp, f"::{STAGE_MARKER}", temp)
        except InstallError:
            if transaction is None:
                raise
            marker_record = None
        if marker_record is not None:
            _validate_transaction_record(marker_record, "ESP staging marker")
        if transaction is not None and marker_record is not None and transaction != marker_record:
            raise InstallError("ESP staging marker and transaction journal disagree; manual recovery required")

        try:
            manifest = _read_json(esp, f"::{MANIFEST}", temp)
        except InvalidStateJson:
            if transaction is None and marker_record is None:
                raise
            manifest = None
        if manifest is not None:
            _validate_manifest(manifest)

        if transaction_error is not None:
            if marker_record is not None:
                marker_staged, marker_backups, _, marker_previous = _validate_transaction_record(marker_record)
                if (
                    _verify_files(esp, marker_staged, temp) and
                    _verify_backups(esp, marker_previous, marker_backups, temp)
                ):
                    transaction = marker_record
                    _write_json(esp, TRANSACTION, transaction, temp)
                elif (
                    manifest is not None and
                    _manifest_matches_record(esp, manifest, marker_staged, temp)
                ):
                    if not _verify_backups(esp, marker_previous, marker_backups, temp):
                        raise InstallError("committed boot files are missing their retained recovery copy")
                    _discard_uncommitted_staging(esp, marker_record, manifest, temp)
                    marker_record = None
                elif _active_state_is_intact(esp, manifest or marker_previous, temp):
                    esp.delete(f"::{TRANSACTION}")
                    _discard_uncommitted_staging(esp, marker_record, manifest or marker_previous, temp)
                    if manifest is None and marker_previous is not None:
                        _restore_manifest(esp, marker_previous, temp)
                        manifest = marker_previous
                    marker_record = None
                else:
                    raise transaction_error
            elif _active_state_is_intact(esp, manifest, temp):
                esp.delete(f"::{TRANSACTION}")
            else:
                raise transaction_error

        if transaction is None and marker_record is not None:
            marker_staged, marker_backups, _, marker_previous = _validate_transaction_record(marker_record)
            stage_complete = _verify_files(esp, marker_staged, temp)
            backups_complete = _verify_backups(esp, marker_previous, marker_backups, temp)
            if (
                manifest is not None and
                _manifest_matches_record(esp, manifest, marker_staged, temp)
            ):
                if not backups_complete:
                    raise InstallError("committed boot files are missing their retained recovery copy")
                _discard_uncommitted_staging(esp, marker_record, manifest, temp)
                marker_record = None
            elif stage_complete and backups_complete:
                transaction = marker_record
                _write_json(esp, TRANSACTION, transaction, temp)
            elif _active_state_is_intact(esp, manifest or marker_previous, temp):
                _discard_uncommitted_staging(esp, marker_record, manifest or marker_previous, temp)
                if manifest is None and marker_previous is not None:
                    _restore_manifest(esp, marker_previous, temp)
                    manifest = marker_previous
                marker_record = None
            else:
                raise InstallError("incomplete staging state cannot be recovered without changing active files")

        if transaction is None and marker_record is None and any(
            esp.exists(f"::{STAGE}/pending-{name}") for name in FILES
        ):
            raise InstallError("unrecognized files occupy installer staging paths; refusing to overwrite")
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
            staged, backups, transaction_id, previous = _validate_transaction_record(transaction)
            stage_complete = _verify_files(esp, staged, temp)
            backups_complete = _verify_backups(esp, previous, backups, temp)
            if not stage_complete or not backups_complete:
                if manifest is not None and _manifest_matches_record(esp, manifest, staged, temp):
                    if not backups_complete:
                        raise InstallError("committed boot files are missing their retained recovery copy")
                    _discard_uncommitted_staging(esp, transaction, manifest, temp)
                    transaction = None
                    resuming_transaction = False
                elif _active_state_is_intact(esp, manifest or previous, temp):
                    _discard_uncommitted_staging(esp, transaction, manifest or previous, temp)
                    if manifest is None and previous is not None:
                        _restore_manifest(esp, previous, temp)
                        manifest = previous
                    transaction = None
                    resuming_transaction = False
                else:
                    raise InstallError("staged boot files or recovery copies are incomplete; manual recovery required")
            if transaction is not None:
                desired = {"schema": SCHEMA, "files": staged}
        if transaction is None:
            if manifest is None:
                for target in FILES.values():
                    if esp.exists(f"::{target}"):
                        raise InstallError(f"unmanaged file already occupies {target}; refusing to overwrite")
            elif not _manifest_matches_active(esp, manifest, temp):
                raise InstallError("installed Shinu files do not match their manifest; refusing to overwrite")
            if manifest is not None and manifest.get("files") == desired["files"] and _verify_files(esp, desired["files"], temp):
                print("Shinu UEFI boot files are already current.")
                return False

            transaction_id = uuid.uuid4().hex
            staged_paths = {}
            backup_paths = {}
            for name in sources:
                staged_paths[name] = {
                    **desired["files"][name],
                    "path": f"{STAGE}/pending-{name}",
                }
                backup_paths[name] = (
                    f"{BACKUP}/{transaction_id}-{name}"
                    if manifest is not None and esp.exists(f"::{FILES[name]}")
                    else None
                )

            journal = {
                "schema": SCHEMA,
                "id": transaction_id,
                "staged": staged_paths,
                "backups": backup_paths,
                "previous": manifest,
            }
            _write_json(esp, STAGE_MARKER, journal, temp)

            for name, source in sources.items():
                esp.put(source, f"::{staged_paths[name]['path']}")
            if not _verify_files(esp, staged_paths, temp):
                raise InstallError("staged ESP files failed read-back verification")

            for name, backup_path in backup_paths.items():
                if backup_path is None:
                    continue
                with tempfile.TemporaryDirectory(prefix="shinu-backup-") as backup_temp:
                    local = Path(backup_temp) / name
                    if not esp.get(f"::{FILES[name]}", local):
                        raise InstallError(f"could not read existing managed file {FILES[name]} for backup")
                    esp.put(local, f"::{backup_path}")
                    with tempfile.TemporaryDirectory(prefix="shinu-backup-check-") as verify_temp:
                        copied = Path(verify_temp) / name
                        if not esp.get(f"::{backup_path}", copied) or _digest(copied) != _digest(local):
                            raise InstallError(f"could not verify recovery copy for {FILES[name]}")
            _write_json(esp, TRANSACTION, journal, temp)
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
        _write_json(esp, MANIFEST, final_manifest, temp)
        previous_manifest = transaction["previous"]
        new_backups = set(transaction["backups"].values())
        if previous_manifest is not None:
            _validate_manifest(previous_manifest, "ESP transaction.previous")
            for name in FILES:
                old_backup = _validate_backup_reference(
                    name,
                    previous_manifest["previous"][name],
                    f"ESP transaction.previous.previous.{name}",
                )
                if old_backup is not None and old_backup not in new_backups:
                    esp.delete("::" + old_backup)
        esp.delete(f"::{TRANSACTION}")
        for metadata in desired["files"].values():
            esp.delete("::" + metadata["path"])
        if esp.exists("::" + STAGE_MARKER):
            esp.delete("::" + STAGE_MARKER)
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
