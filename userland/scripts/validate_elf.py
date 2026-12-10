#!/usr/bin/env python3
"""Validate a Shinu user executable against the kernel's static ELF loader."""

from __future__ import annotations

import struct
import sys
from pathlib import Path

ELF_HEADER = struct.Struct("<16sHHIQQQIHHHHHH")
PROGRAM_HEADER = struct.Struct("<IIQQQQQQ")
USER_MIN = 0x10000
USER_END = 0x00007FFFFFFFA000
PAGE_SIZE = 4096
MAX_LOAD_SEGMENTS = 16
MAX_LOAD_PAGES = 44
MAX_FILE_SIZE = 1024 * 1024


def validate(path: Path) -> None:
    data = path.read_bytes()
    if not 64 <= len(data) <= MAX_FILE_SIZE:
        raise ValueError(f"{path}: file size {len(data)} is outside 64..{MAX_FILE_SIZE}")

    header = ELF_HEADER.unpack_from(data)
    ident, file_type, machine, version, entry, phoff, _shoff, _flags, ehsize, phentsize, phnum, *_ = header
    if ident[:4] != b"\x7fELF" or ident[4:7] != bytes((2, 1, 1)) or ident[7] != 0:
        raise ValueError(f"{path}: expected little-endian ELF64 System V ABI")
    if (file_type, machine, version, ehsize, phentsize) != (2, 62, 1, 64, 56):
        raise ValueError(f"{path}: unsupported ELF header contract")
    if phnum == 0 or phnum > MAX_LOAD_SEGMENTS:
        raise ValueError(f"{path}: invalid program-header count {phnum}")
    if phoff < ehsize or phoff + phnum * phentsize > len(data):
        raise ValueError(f"{path}: program-header table is outside the file")

    ranges: list[tuple[int, int, int, int]] = []
    load_pages = 0
    entry_executable = False
    load_segments = 0
    for index in range(phnum):
        p_type, flags, offset, vaddr, _paddr, filesz, memsz, align = PROGRAM_HEADER.unpack_from(
            data, phoff + index * phentsize
        )
        if p_type in (2, 3, 7):
            raise ValueError(f"{path}: dynamic, interpreter, and TLS segments are unsupported")
        if p_type != 1:
            continue
        load_segments += 1
        if flags & ~7 or filesz > memsz:
            raise ValueError(f"{path}: invalid PT_LOAD flags or sizes")
        if flags & 3 == 3:
            raise ValueError(f"{path}: writable-executable PT_LOAD is forbidden")
        if align > 1 and (align & (align - 1) or vaddr % align != offset % align):
            raise ValueError(f"{path}: invalid PT_LOAD alignment")
        if vaddr % PAGE_SIZE != offset % PAGE_SIZE:
            raise ValueError(f"{path}: PT_LOAD virtual/file page offsets differ")
        if memsz == 0:
            if filesz:
                raise ValueError(f"{path}: empty PT_LOAD has file contents")
            continue
        end = vaddr + memsz
        if end < vaddr or vaddr < USER_MIN or end > USER_END:
            raise ValueError(f"{path}: PT_LOAD is outside the accepted user range")
        file_end = offset + filesz
        if file_end < offset or file_end > len(data):
            raise ValueError(f"{path}: PT_LOAD file range is outside the executable")
        page_start = vaddr & ~(PAGE_SIZE - 1)
        page_end = (end + PAGE_SIZE - 1) & ~(PAGE_SIZE - 1)
        if page_end < end or page_end > USER_END:
            raise ValueError(f"{path}: PT_LOAD page range is invalid")
        pages = (page_end - page_start) // PAGE_SIZE
        load_pages += pages
        if load_pages > MAX_LOAD_PAGES:
            raise ValueError(f"{path}: {load_pages} load pages exceed {MAX_LOAD_PAGES}")
        ranges.append((page_start, page_end, vaddr, end))
        if flags & 1 and vaddr <= entry < end:
            entry_executable = True

    if load_segments == 0 or len(ranges) == 0:
        raise ValueError(f"{path}: no loadable segments")
    ranges.sort()
    for previous, current in zip(ranges, ranges[1:]):
        if current[0] < previous[1] or current[2] < previous[3]:
            raise ValueError(f"{path}: PT_LOAD segments overlap")
    if not entry_executable:
        raise ValueError(f"{path}: entry point is not inside an executable PT_LOAD")

    print(f"{path}: ELF64 ET_EXEC valid; {load_segments} PT_LOAD segments, {load_pages} pages, entry=0x{entry:x}")


def main() -> int:
    if len(sys.argv) < 2:
        print("usage: validate_elf.py EXECUTABLE...", file=sys.stderr)
        return 2
    try:
        for name in sys.argv[1:]:
            validate(Path(name))
    except (OSError, ValueError, struct.error) as error:
        print(f"ELF validation failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
