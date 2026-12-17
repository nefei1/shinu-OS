#!/usr/bin/env python3
"""Create and validate a persistent sparse GPT/FAT32 disk for local QEMU runs."""

from __future__ import annotations

import argparse
import os
import struct
import tempfile
import uuid
import zlib
from pathlib import Path

SECTOR_SIZE = 512
DEFAULT_SIZE_GIB = 8
DEFAULT_ESP_SIZE_MIB = 512
ESP_START_LBA = 2048
GPT_ENTRY_COUNT = 128
GPT_ENTRY_SIZE = 128
GPT_ENTRY_SECTORS = GPT_ENTRY_COUNT * GPT_ENTRY_SIZE // SECTOR_SIZE
ESP_TYPE = bytes.fromhex("28732ac11ff8d211ba4b00a0c93ec93b")
BASIC_DATA_TYPE = bytes.fromhex("a2a0d0ebe5b9334487c068b6b72699c7")


class ImageError(RuntimeError):
    """The configured image cannot safely be used or created."""


def _sector(file, lba: int, data: bytes) -> None:
    if len(data) != SECTOR_SIZE:
        raise ValueError("sector writes must be exactly 512 bytes")
    file.seek(lba * SECTOR_SIZE)
    file.write(data)


def _gpt_header(current: int, alternate: int, first_usable: int,
                last_usable: int, entries_lba: int, entries_crc: int,
                disk_guid: bytes) -> bytes:
    header = bytearray(SECTOR_SIZE)
    header[:8] = b"EFI PART"
    struct.pack_into("<II", header, 8, 0x00010000, 92)
    struct.pack_into("<QQQQ", header, 24, current, alternate,
                     first_usable, last_usable)
    header[56:72] = disk_guid
    struct.pack_into("<QIII", header, 72, entries_lba,
                     GPT_ENTRY_COUNT, GPT_ENTRY_SIZE, entries_crc)
    struct.pack_into("<I", header, 16, zlib.crc32(header[:92]) & 0xFFFFFFFF)
    return bytes(header)


def _fat32_geometry(total_sectors: int) -> tuple[int, int, int]:
    reserved, fats, sectors_per_cluster = 32, 2, 1
    fat_sectors = 1
    while True:
        data_sectors = total_sectors - reserved - fats * fat_sectors
        clusters = data_sectors // sectors_per_cluster
        required = ((clusters + 2) * 4 + SECTOR_SIZE - 1) // SECTOR_SIZE
        if required == fat_sectors:
            break
        fat_sectors = required
    if not 65_525 <= clusters <= 0x0FFF_FFEE:
        raise ImageError(f"ESP size is not valid for FAT32 ({clusters} clusters)")
    return fat_sectors, clusters, reserved + fats * fat_sectors


def _write_fat32(
    file, start_lba: int, total_sectors: int, label: str = "SHINU ESP",
) -> None:
    fat_sectors, clusters, first_data = _fat32_geometry(total_sectors)
    boot = bytearray(SECTOR_SIZE)
    boot[:3] = b"\xeb\x58\x90"
    boot[3:11] = b"SHINUOS "
    struct.pack_into("<HBHB", boot, 11, SECTOR_SIZE, 1, 32, 2)
    struct.pack_into("<HHBHHH", boot, 17, 0, 0, 0xF8, 0, 63, 255)
    struct.pack_into("<II", boot, 28, start_lba, total_sectors)
    struct.pack_into("<IHHIHH", boot, 36, fat_sectors, 0, 0, 2, 1, 6)
    boot[64] = 0x80
    boot[66] = 0x29
    struct.pack_into("<I", boot, 67, 0x5348494E)
    label_bytes = label.encode("ascii")
    if not 1 <= len(label_bytes) <= 11:
        raise ImageError("FAT32 volume label must contain 1 to 11 ASCII characters")
    boot[71:82] = label_bytes.ljust(11, b" ")
    boot[82:90] = b"FAT32   "
    boot[510:512] = b"\x55\xaa"

    fsinfo = bytearray(SECTOR_SIZE)
    struct.pack_into("<I", fsinfo, 0, 0x41615252)
    struct.pack_into("<I", fsinfo, 484, 0x61417272)
    struct.pack_into("<II", fsinfo, 488, clusters - 2, 4)
    struct.pack_into("<I", fsinfo, 508, 0xAA550000)

    _sector(file, start_lba, bytes(boot))
    _sector(file, start_lba + 1, bytes(fsinfo))
    _sector(file, start_lba + 6, bytes(boot))
    _sector(file, start_lba + 7, bytes(fsinfo))

    fat_start = start_lba + 32
    first_fat_sector = bytearray(SECTOR_SIZE)
    struct.pack_into("<IIII", first_fat_sector, 0,
                     0x0FFFFFF8, 0xFFFFFFFF, 0x0FFFFFFF, 0x0FFFFFFF)
    _sector(file, fat_start, bytes(first_fat_sector))
    _sector(file, fat_start + fat_sectors, bytes(first_fat_sector))

    root_lba = start_lba + first_data
    root = bytearray(SECTOR_SIZE)
    root[:11] = b"EFI        "
    root[11] = 0x10
    struct.pack_into("<H", root, 20, 0)
    struct.pack_into("<H", root, 26, 3)
    _sector(file, root_lba, bytes(root))

    efi_dir = bytearray(SECTOR_SIZE)
    for index, name, cluster in (
        (0, b".          ", 3),
        (1, b"..         ", 2),
    ):
        offset = index * 32
        efi_dir[offset:offset + 11] = name
        efi_dir[offset + 11] = 0x10
        struct.pack_into("<H", efi_dir, offset + 26, cluster)
    _sector(file, root_lba + 1, bytes(efi_dir))


def _build_image(path: Path, size_gib: int, esp_size_mib: int) -> None:
    total_sectors = size_gib * 1024**3 // SECTOR_SIZE
    esp_sectors = esp_size_mib * 1024**2 // SECTOR_SIZE
    backup_header = total_sectors - 1
    backup_entries = backup_header - GPT_ENTRY_SECTORS
    first_usable = 2 + GPT_ENTRY_SECTORS
    last_usable = backup_entries - 1
    esp_end = ESP_START_LBA + esp_sectors - 1
    if size_gib < 2 or esp_size_mib < 128 or esp_end > last_usable:
        raise ImageError("disk must be at least 2 GiB and ESP at least 128 MiB")

    disk_guid = uuid.uuid4().bytes_le
    esp_guid = uuid.uuid4().bytes_le
    while esp_guid == disk_guid:
        esp_guid = uuid.uuid4().bytes_le

    entries = bytearray(GPT_ENTRY_COUNT * GPT_ENTRY_SIZE)
    entry = memoryview(entries)[:GPT_ENTRY_SIZE]
    entry[:16] = ESP_TYPE
    entry[16:32] = esp_guid
    struct.pack_into("<QQQ", entry, 32, ESP_START_LBA, esp_end, 0)
    name = "Shinu EFI System".encode("utf-16le")
    entry[56:56 + len(name)] = name
    entries_crc = zlib.crc32(entries) & 0xFFFFFFFF
    primary_header = _gpt_header(1, backup_header, first_usable,
                                 last_usable, 2, entries_crc, disk_guid)
    backup_header_data = _gpt_header(backup_header, 1, first_usable,
                                     last_usable, backup_entries, entries_crc,
                                     disk_guid)

    with path.open("w+b") as image:
        image.truncate(total_sectors * SECTOR_SIZE)
        mbr = bytearray(SECTOR_SIZE)
        mbr[446] = 0
        mbr[450] = 0xEE
        struct.pack_into("<II", mbr, 454, 1, min(total_sectors - 1, 0xFFFFFFFF))
        mbr[510:512] = b"\x55\xaa"
        _sector(image, 0, bytes(mbr))
        _sector(image, 1, primary_header)
        _sector(image, backup_header, backup_header_data)
        for offset in range(0, len(entries), SECTOR_SIZE):
            sector = bytes(entries[offset:offset + SECTOR_SIZE])
            _sector(image, 2 + offset // SECTOR_SIZE, sector)
            _sector(image, backup_entries + offset // SECTOR_SIZE, sector)
        _write_fat32(image, ESP_START_LBA, esp_sectors)
        image.flush()
        os.fsync(image.fileno())



def _add_fat32_root_partition(path: Path) -> None:
    total_sectors = path.stat().st_size // SECTOR_SIZE
    backup_header = total_sectors - 1
    backup_entries = backup_header - GPT_ENTRY_SECTORS
    with path.open("r+b") as image:
        entries, first_usable, last_usable = _validate_gpt(image, total_sectors)
        entries = bytearray(entries)
        header = _read_sector(image, 1)
        disk_guid = header[56:72]
        esp = entries[:GPT_ENTRY_SIZE]
        if esp[:16] != ESP_TYPE:
            raise ImageError("first GPT partition is not an EFI System Partition")
        esp_guid = esp[16:32]
        esp_start, esp_end = struct.unpack_from("<QQ", esp, 32)
        if any(entries[2 * GPT_ENTRY_SIZE:]):
            raise ImageError("cannot add a FAT32 root to a disk with extra partitions")

        root_start = ((esp_end + 1 + 2047) // 2048) * 2048
        root_end = last_usable
        if root_start < first_usable or root_start >= root_end:
            raise ImageError("disk has insufficient aligned space for a FAT32 root")

        root_guid = uuid.uuid4().bytes_le
        while root_guid in (disk_guid, esp_guid):
            root_guid = uuid.uuid4().bytes_le
        root = memoryview(entries)[GPT_ENTRY_SIZE:2 * GPT_ENTRY_SIZE]
        root[:16] = BASIC_DATA_TYPE
        root[16:32] = root_guid
        struct.pack_into("<QQQ", root, 32, root_start, root_end, 0)
        name = "Shinu FAT32 Root".encode("utf-16le")
        root[56:56 + len(name)] = name

        entries_crc = zlib.crc32(entries) & 0xFFFFFFFF
        primary_header = _gpt_header(
            1, backup_header, first_usable, last_usable, 2, entries_crc, disk_guid,
        )
        backup_header_data = _gpt_header(
            backup_header, 1, first_usable, last_usable,
            backup_entries, entries_crc, disk_guid,
        )
        _sector(image, 1, primary_header)
        _sector(image, backup_header, backup_header_data)
        for offset in range(0, len(entries), SECTOR_SIZE):
            sector = bytes(entries[offset:offset + SECTOR_SIZE])
            _sector(image, 2 + offset // SECTOR_SIZE, sector)
            _sector(image, backup_entries + offset // SECTOR_SIZE, sector)

        _write_fat32(
            image, root_start, root_end - root_start + 1, label="SHINU ROOT",
        )
        image.flush()
        os.fsync(image.fileno())


def validate_fat32_root_image(path: Path) -> None:
    if path.is_symlink():
        raise ImageError("refusing to use a symlink as a FAT32-root disk image")
    if not path.is_file():
        raise ImageError(f"FAT32-root disk image is not a regular file: {path}")
    size = path.stat().st_size
    if size % SECTOR_SIZE or size < 2 * 1024**3:
        raise ImageError("FAT32-root disk must be sector-aligned and at least 2 GiB")
    with path.open("rb") as image:
        total_sectors = size // SECTOR_SIZE
        entries, first_usable, last_usable = _validate_gpt(image, total_sectors)
        disk_guid = _read_sector(image, 1)[56:72]
        esp = entries[:GPT_ENTRY_SIZE]
        root = entries[GPT_ENTRY_SIZE:2 * GPT_ENTRY_SIZE]
        if esp[:16] != ESP_TYPE or root[:16] != BASIC_DATA_TYPE:
            raise ImageError("disk must contain an ESP followed by a Basic Data FAT32 root")
        if any(entries[2 * GPT_ENTRY_SIZE:]):
            raise ImageError("FAT32-root disk contains unexpected extra partitions")

        esp_guid, root_guid = esp[16:32], root[16:32]
        esp_start, esp_end = struct.unpack_from("<QQ", esp, 32)
        root_start, root_end = struct.unpack_from("<QQ", root, 32)
        if (
            not any(esp_guid) or not any(root_guid)
            or len({disk_guid, esp_guid, root_guid}) != 3
        ):
            raise ImageError("FAT32-root GPT identifiers are invalid")
        if (
            esp_start != ESP_START_LBA or esp_start % 2048
            or esp_end < esp_start or esp_end > last_usable
            or root_start < first_usable or root_start % 2048
            or root_start <= esp_end or root_end < root_start
            or root_end > last_usable
        ):
            raise ImageError("FAT32-root partition bounds or alignment are invalid")

        partition_sectors = root_end - root_start + 1
        boot = _read_sector(image, root_start)
        if (
            boot[510:512] != b"\x55\xaa"
            or boot[71:82] != b"SHINU ROOT "
            or boot[82:90] != b"FAT32   "
        ):
            raise ImageError("Basic Data root does not contain the expected FAT32 volume")
        bps = struct.unpack_from("<H", boot, 11)[0]
        spc = boot[13]
        reserved = struct.unpack_from("<H", boot, 14)[0]
        fats = boot[16]
        total = struct.unpack_from("<I", boot, 32)[0]
        fat_size = struct.unpack_from("<I", boot, 36)[0]
        root_cluster = struct.unpack_from("<I", boot, 44)[0]
        if (bps, spc, reserved, fats) != (SECTOR_SIZE, 1, 32, 2):
            raise ImageError("FAT32 root BPB geometry is invalid")
        if total != partition_sectors or fat_size == 0 or root_cluster != 2:
            raise ImageError("FAT32 root size or root-cluster geometry is invalid")
        data_sectors = total - reserved - fats * fat_size
        clusters = data_sectors // spc
        if not 65_525 <= clusters <= 0x0FFF_FFEE:
            raise ImageError("FAT32 root cluster count is outside the FAT32 range")
        fsinfo_sector = struct.unpack_from("<H", boot, 48)[0]
        if fsinfo_sector >= reserved:
            raise ImageError("FAT32 root FSInfo sector is outside the reserved area")
        fsinfo = _read_sector(image, root_start + fsinfo_sector)
        if (
            struct.unpack_from("<I", fsinfo, 0)[0] != 0x41615252
            or struct.unpack_from("<I", fsinfo, 484)[0] != 0x61417272
            or struct.unpack_from("<I", fsinfo, 508)[0] != 0xAA550000
        ):
            raise ImageError("FAT32 root FSInfo signatures are invalid")
        root_lba = root_start + reserved + fats * fat_size
        root_dir = _read_sector(image, root_lba)
        if root_dir[:11] != b"EFI        " or root_dir[11] != 0x10:
            raise ImageError("FAT32 root directory is invalid")


def ensure_fat32_root_image(path: Path, size_gib: int, esp_size_mib: int) -> bool:
    """Create an ESP plus writable Basic Data FAT32 root; preserve existing images."""
    path = path.expanduser()
    if path.is_symlink():
        raise ImageError("refusing to use a symlink as a FAT32-root disk image")
    if path.exists():
        validate_fat32_root_image(path)
        print(f"Reusing existing FAT32-root QEMU disk without modifying it: {path}")
        return False
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary_name = tempfile.mkstemp(
        prefix=f".{path.name}.", suffix=".tmp", dir=path.parent,
    )
    os.close(fd)
    temporary = Path(temporary_name)
    try:
        _build_image(temporary, size_gib, esp_size_mib)
        _add_fat32_root_partition(temporary)
        validate_fat32_root_image(temporary)
        os.replace(temporary, path)
        print(f"Created persistent QEMU disk with FAT32 root: {path} ({size_gib} GiB)")
        return True
    except Exception:
        temporary.unlink(missing_ok=True)
        raise


def _read_sector(file, lba: int) -> bytes:
    file.seek(lba * SECTOR_SIZE)
    data = file.read(SECTOR_SIZE)
    if len(data) != SECTOR_SIZE:
        raise ImageError(f"truncated disk image at LBA {lba}")
    return data


def _validate_gpt(file, total_sectors: int) -> tuple[bytes, int, int]:
    primary = _read_sector(file, 1)
    backup = _read_sector(file, total_sectors - 1)
    copies = []
    for header, expected_current, expected_alternate in (
        (primary, 1, total_sectors - 1),
        (backup, total_sectors - 1, 1),
    ):
        if header[:8] != b"EFI PART":
            raise ImageError("existing GPT header signature is invalid")
        revision, header_size = struct.unpack_from("<II", header, 8)
        stored_crc = struct.unpack_from("<I", header, 16)[0]
        if revision != 0x00010000 or not 92 <= header_size <= SECTOR_SIZE:
            raise ImageError("unsupported GPT header geometry")
        checked = bytearray(header[:header_size])
        checked[16:20] = bytes(4)
        if zlib.crc32(checked) & 0xFFFFFFFF != stored_crc:
            raise ImageError("GPT header CRC mismatch")
        current, alternate, first, last = struct.unpack_from("<QQQQ", header, 24)
        entries_lba = struct.unpack_from("<Q", header, 72)[0]
        count, entry_size, entries_crc = struct.unpack_from("<III", header, 80)
        if (current, alternate) != (expected_current, expected_alternate):
            raise ImageError("GPT primary/backup locations are inconsistent")
        if count != GPT_ENTRY_COUNT or entry_size != GPT_ENTRY_SIZE:
            raise ImageError("unsupported GPT partition-entry geometry")
        entries_len = count * entry_size
        file.seek(entries_lba * SECTOR_SIZE)
        entries = file.read(entries_len)
        if len(entries) != entries_len or zlib.crc32(entries) & 0xFFFFFFFF != entries_crc:
            raise ImageError("GPT partition-entry array CRC mismatch")
        disk_guid = header[56:72]
        if not any(disk_guid):
            raise ImageError("GPT disk GUID is zero")
        copies.append((entries, first, last, disk_guid))
    if copies[0] != copies[1]:
        raise ImageError("GPT primary and backup metadata differ")
    return copies[0][0], copies[0][1], copies[0][2]


def validate_new_image(path: Path, expected_size: int | None = None) -> None:
    size = path.stat().st_size
    if size % SECTOR_SIZE or size < 2 * 1024**3:
        raise ImageError("disk image must be sector-aligned and at least 2 GiB")
    if expected_size is not None and size != expected_size:
        raise ImageError("new disk image has an unexpected size")
    with path.open("rb") as image:
        mbr = _read_sector(image, 0)
        if mbr[510:512] != b"\x55\xaa" or mbr[450] != 0xEE:
            raise ImageError("protective MBR is invalid")
        total_sectors = size // SECTOR_SIZE
        entries, first_usable, last_usable = _validate_gpt(image, total_sectors)
        disk_guid = _read_sector(image, 1)[56:72]
        esp = entries[:GPT_ENTRY_SIZE]
        if esp[:16] != ESP_TYPE:
            raise ImageError("first GPT partition is not an EFI System Partition")
        esp_guid = esp[16:32]
        if not any(esp_guid) or esp_guid == disk_guid:
            raise ImageError("EFI System Partition unique GUID is invalid")
        start, end = struct.unpack_from("<QQ", esp, 32)
        if start != ESP_START_LBA or start % 2048:
            raise ImageError("EFI System Partition alignment is invalid")
        if end < start or end > last_usable or start < first_usable:
            raise ImageError("EFI System Partition bounds are invalid")
        if any(entries[GPT_ENTRY_SIZE:]):
            raise ImageError("new disk unexpectedly contains additional partitions")
        partition_sectors = end - start + 1
        boot = _read_sector(image, start)
        if boot[510:512] != b"\x55\xaa" or boot[82:90] != b"FAT32   ":
            raise ImageError("EFI System Partition does not contain FAT32")
        bps = struct.unpack_from("<H", boot, 11)[0]
        spc, reserved, fats = boot[13], struct.unpack_from("<H", boot, 14)[0], boot[16]
        total = struct.unpack_from("<I", boot, 32)[0]
        fat_size = struct.unpack_from("<I", boot, 36)[0]
        root_cluster = struct.unpack_from("<I", boot, 44)[0]
        if (bps, spc, reserved, fats) != (SECTOR_SIZE, 1, 32, 2):
            raise ImageError("FAT32 BPB geometry is invalid")
        if total != partition_sectors or fat_size == 0:
            raise ImageError("FAT32 volume size does not match its partition")
        data_sectors = total - reserved - fats * fat_size
        clusters = data_sectors // spc
        if not 65_525 <= clusters <= 0x0FFF_FFEE or root_cluster != 2:
            raise ImageError("FAT32 cluster geometry is invalid")
        fsinfo = _read_sector(image, start + 1)
        if struct.unpack_from("<I", fsinfo, 0)[0] != 0x41615252:
            raise ImageError("FAT32 FSInfo lead signature is invalid")
        if struct.unpack_from("<I", fsinfo, 484)[0] != 0x61417272:
            raise ImageError("FAT32 FSInfo structure signature is invalid")
        root_lba = start + reserved + fats * fat_size
        root = _read_sector(image, root_lba)
        if root[:11] != b"EFI        " or root[11] != 0x10:
            raise ImageError("EFI directory is missing from FAT32 root")


def validate_existing_image(path: Path) -> None:
    if path.is_symlink():
        raise ImageError("refusing to use a symlink as a QEMU disk image")
    if not path.is_file():
        raise ImageError(f"existing disk image is not a regular file: {path}")
    size = path.stat().st_size
    if size < 1024**2 or size % SECTOR_SIZE:
        raise ImageError("existing disk image is empty, too small, or not sector-aligned")
    with path.open("rb") as image:
        mbr = _read_sector(image, 0)
        if mbr[510:512] != b"\x55\xaa":
            raise ImageError("existing disk image has no valid MBR signature")
        total_sectors = size // SECTOR_SIZE
        if any(mbr[446 + index * 16 + 4] == 0xEE for index in range(4)):
            _validate_gpt(image, total_sectors)


def ensure_disk_image(path: Path, size_gib: int, esp_size_mib: int) -> bool:
    """Return True when created; preserve and validate an existing image otherwise."""
    path = path.expanduser()
    if path.exists():
        validate_existing_image(path)
        print(f"Reusing existing QEMU disk without modifying it: {path}")
        return False
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp",
                                           dir=path.parent)
    os.close(fd)
    temporary = Path(temporary_name)
    try:
        _build_image(temporary, size_gib, esp_size_mib)
        expected = size_gib * 1024**3
        validate_new_image(temporary, expected)
        os.replace(temporary, path)
        print(f"Created persistent QEMU disk: {path} ({size_gib} GiB)")
        return True
    except Exception:
        temporary.unlink(missing_ok=True)
        raise


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--path", type=Path, default=Path(".local/shinu-qemu-disk.img"))
    parser.add_argument("--size-gib", type=int, default=DEFAULT_SIZE_GIB)
    parser.add_argument("--esp-size-mib", type=int, default=DEFAULT_ESP_SIZE_MIB)
    args = parser.parse_args()
    try:
        ensure_disk_image(args.path, args.size_gib, args.esp_size_mib)
    except (OSError, ImageError, ValueError) as error:
        parser.exit(2, f"qemu disk: {error}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
