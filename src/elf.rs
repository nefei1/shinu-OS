use alloc::vec::Vec;

const ELF_HEADER_SIZE: usize = 64;
const ELF64_PROGRAM_HEADER_SIZE: usize = 56;
pub const MAX_LOAD_SEGMENTS: usize = 16;
const MAX_PROGRAM_HEADERS: usize = MAX_LOAD_SEGMENTS;
pub const MAX_LOAD_PAGES: usize = 44;
const PAGE_SIZE: u64 = 4096;
const USER_ADDRESS_MIN: u64 = 0x1_0000;
const USER_ADDRESS_END: u64 = 0x0000_7FFF_FFFF_A000;

const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_TLS: u32 = 7;

const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const PF_MASK: u32 = PF_X | PF_W | PF_R;

/// Errors returned while validating a static ELF64 executable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElfError {
    TruncatedFile,
    InvalidMagic,
    UnsupportedClass,
    UnsupportedEndianness,
    UnsupportedAbi,
    UnsupportedFileType,
    UnsupportedMachine,
    UnsupportedVersion,
    InvalidHeaderSize,
    InvalidProgramHeaderSize,
    InvalidProgramHeaderCount,
    InvalidProgramHeaderTable,
    UnsupportedDynamicLinking,
    UnsupportedThreadLocalStorage,
    InvalidSegment,
    InvalidAlignment,
    SegmentOutsideUserRange,
    SegmentOverlap,
    WritableExecutableSegment,
    TooManyLoadPages,
    NoLoadableSegments,
    EntryPointNotExecutable,
    IntegerOverflow,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoadSegment {
    pub file_offset: usize,
    pub virtual_address: u64,
    pub file_size: usize,
    pub memory_size: usize,
    pub page_start: u64,
    pub page_end: u64,
    pub writable: bool,
    pub executable: bool,
}

#[derive(Debug)]
pub struct ElfImage {
    pub entry_point: u64,
    pub segments: Vec<LoadSegment>,
    pub page_count: usize,
}

/// Parses a little-endian x86-64 ET_EXEC image using only static PT_LOAD segments.
///
/// Dynamic linking, interpreters, TLS, relocations, PIE/ET_DYN and overlapping
/// page ranges are deliberately rejected until their runtime support exists.
pub fn parse(bytes: &[u8]) -> Result<ElfImage, ElfError> {
    if bytes.len() < ELF_HEADER_SIZE {
        return Err(ElfError::TruncatedFile);
    }
    if bytes.get(0..4) != Some(b"\x7FELF") {
        return Err(ElfError::InvalidMagic);
    }
    if bytes[4] != 2 {
        return Err(ElfError::UnsupportedClass);
    }
    if bytes[5] != 1 {
        return Err(ElfError::UnsupportedEndianness);
    }
    if bytes[6] != 1 {
        return Err(ElfError::UnsupportedVersion);
    }
    // Accept the generic System V ABI identifier. The executable contains no
    // OS-specific ABI extension or dynamic loader contract.
    if bytes[7] != 0 {
        return Err(ElfError::UnsupportedAbi);
    }

    if read_u16(bytes, 16)? != ET_EXEC {
        return Err(ElfError::UnsupportedFileType);
    }
    if read_u16(bytes, 18)? != EM_X86_64 {
        return Err(ElfError::UnsupportedMachine);
    }
    if read_u32(bytes, 20)? != 1 {
        return Err(ElfError::UnsupportedVersion);
    }
    let entry_point = read_u64(bytes, 24)?;
    let program_header_offset = usize::try_from(read_u64(bytes, 32)?)
        .map_err(|_| ElfError::IntegerOverflow)?;
    if read_u16(bytes, 52)? as usize != ELF_HEADER_SIZE {
        return Err(ElfError::InvalidHeaderSize);
    }
    if read_u16(bytes, 54)? as usize != ELF64_PROGRAM_HEADER_SIZE {
        return Err(ElfError::InvalidProgramHeaderSize);
    }
    let program_header_count = read_u16(bytes, 56)? as usize;
    if program_header_count == 0 || program_header_count > MAX_PROGRAM_HEADERS {
        return Err(ElfError::InvalidProgramHeaderCount);
    }

    let table_size = program_header_count
        .checked_mul(ELF64_PROGRAM_HEADER_SIZE)
        .ok_or(ElfError::IntegerOverflow)?;
    let table_end = program_header_offset
        .checked_add(table_size)
        .ok_or(ElfError::IntegerOverflow)?;
    if program_header_offset < ELF_HEADER_SIZE || table_end > bytes.len() {
        return Err(ElfError::InvalidProgramHeaderTable);
    }

    let mut segments = Vec::new();
    let mut total_pages = 0usize;
    let mut previous_page_end = USER_ADDRESS_MIN;
    let mut previous_virtual_end = USER_ADDRESS_MIN;
    let mut entry_is_executable = false;

    for index in 0..program_header_count {
        let header_offset = program_header_offset
            .checked_add(
                index
                    .checked_mul(ELF64_PROGRAM_HEADER_SIZE)
                    .ok_or(ElfError::IntegerOverflow)?,
            )
            .ok_or(ElfError::IntegerOverflow)?;
        let segment_type = read_u32(bytes, header_offset)?;

        match segment_type {
            PT_DYNAMIC | PT_INTERP => return Err(ElfError::UnsupportedDynamicLinking),
            PT_TLS => return Err(ElfError::UnsupportedThreadLocalStorage),
            PT_LOAD => {}
            _ => continue,
        }

        let flags = read_u32(bytes, header_offset + 4)?;
        let file_offset_u64 = read_u64(bytes, header_offset + 8)?;
        let virtual_address = read_u64(bytes, header_offset + 16)?;
        let file_size_u64 = read_u64(bytes, header_offset + 32)?;
        let memory_size_u64 = read_u64(bytes, header_offset + 40)?;
        let alignment = read_u64(bytes, header_offset + 48)?;

        if flags & !PF_MASK != 0 || file_size_u64 > memory_size_u64 {
            return Err(ElfError::InvalidSegment);
        }
        if flags & (PF_W | PF_X) == (PF_W | PF_X) {
            return Err(ElfError::WritableExecutableSegment);
        }

        if alignment > 1 {
            if !alignment.is_power_of_two()
                || virtual_address % alignment != file_offset_u64 % alignment
            {
                return Err(ElfError::InvalidAlignment);
            }
        }
        if virtual_address % PAGE_SIZE != file_offset_u64 % PAGE_SIZE {
            return Err(ElfError::InvalidAlignment);
        }

        if memory_size_u64 == 0 {
            if file_size_u64 != 0 {
                return Err(ElfError::InvalidSegment);
            }
            continue;
        }

        let virtual_end = virtual_address
            .checked_add(memory_size_u64)
            .ok_or(ElfError::IntegerOverflow)?;
        if virtual_address < USER_ADDRESS_MIN || virtual_end > USER_ADDRESS_END {
            return Err(ElfError::SegmentOutsideUserRange);
        }
        if virtual_address < previous_virtual_end {
            return Err(ElfError::SegmentOverlap);
        }

        let page_start = virtual_address & !(PAGE_SIZE - 1);
        let page_end = align_up(virtual_end, PAGE_SIZE)
            .ok_or(ElfError::IntegerOverflow)?;
        if page_start < USER_ADDRESS_MIN
            || page_end > USER_ADDRESS_END
            || crate::user_layout::overlaps_reserved(page_start, page_end)
        {
            return Err(ElfError::SegmentOutsideUserRange);
        }
        if page_start < previous_page_end {
            return Err(ElfError::SegmentOverlap);
        }

        let file_offset = usize::try_from(file_offset_u64)
            .map_err(|_| ElfError::IntegerOverflow)?;
        let file_size = usize::try_from(file_size_u64)
            .map_err(|_| ElfError::IntegerOverflow)?;
        let memory_size = usize::try_from(memory_size_u64)
            .map_err(|_| ElfError::IntegerOverflow)?;
        let file_end = file_offset
            .checked_add(file_size)
            .ok_or(ElfError::IntegerOverflow)?;
        if file_end > bytes.len() {
            return Err(ElfError::InvalidSegment);
        }

        let page_count = usize::try_from((page_end - page_start) / PAGE_SIZE)
            .map_err(|_| ElfError::IntegerOverflow)?;
        total_pages = total_pages
            .checked_add(page_count)
            .ok_or(ElfError::IntegerOverflow)?;
        if total_pages > MAX_LOAD_PAGES {
            return Err(ElfError::TooManyLoadPages);
        }

        let executable = flags & PF_X != 0;
        if executable
            && entry_point >= virtual_address
            && entry_point < virtual_end
        {
            entry_is_executable = true;
        }

        segments.push(LoadSegment {
            file_offset,
            virtual_address,
            file_size,
            memory_size,
            page_start,
            page_end,
            writable: flags & PF_W != 0,
            executable,
        });
        previous_virtual_end = virtual_end;
        previous_page_end = page_end;
    }

    if segments.is_empty() {
        return Err(ElfError::NoLoadableSegments);
    }
    if !entry_is_executable {
        return Err(ElfError::EntryPointNotExecutable);
    }

    Ok(ElfImage {
        entry_point,
        segments,
        page_count: total_pages,
    })
}

fn align_up(value: u64, alignment: u64) -> Option<u64> {
    value
        .checked_add(alignment - 1)
        .map(|rounded| rounded & !(alignment - 1))
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, ElfError> {
    let end = offset.checked_add(2).ok_or(ElfError::IntegerOverflow)?;
    let value = bytes.get(offset..end).ok_or(ElfError::TruncatedFile)?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, ElfError> {
    let end = offset.checked_add(4).ok_or(ElfError::IntegerOverflow)?;
    let value = bytes.get(offset..end).ok_or(ElfError::TruncatedFile)?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, ElfError> {
    let end = offset.checked_add(8).ok_or(ElfError::IntegerOverflow)?;
    let value = bytes.get(offset..end).ok_or(ElfError::TruncatedFile)?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3],
        value[4], value[5], value[6], value[7],
    ]))
}


/// Exercises the static ELF64 parser with a minimal executable and malformed variants.
pub fn self_test() -> bool {
    let mut valid = alloc::vec![0u8; 0x1001];
    valid[0..4].copy_from_slice(b"\x7FELF");
    valid[4] = 2;
    valid[5] = 1;
    valid[6] = 1;
    valid[7] = 0;
    valid[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
    valid[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
    valid[20..24].copy_from_slice(&1u32.to_le_bytes());
    valid[24..32].copy_from_slice(&0x0040_0000u64.to_le_bytes());
    valid[32..40].copy_from_slice(&(ELF_HEADER_SIZE as u64).to_le_bytes());
    valid[52..54].copy_from_slice(&(ELF_HEADER_SIZE as u16).to_le_bytes());
    valid[54..56].copy_from_slice(&(ELF64_PROGRAM_HEADER_SIZE as u16).to_le_bytes());
    valid[56..58].copy_from_slice(&1u16.to_le_bytes());

    let header = ELF_HEADER_SIZE;
    valid[header..header + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
    valid[header + 4..header + 8].copy_from_slice(&(PF_R | PF_X).to_le_bytes());
    valid[header + 8..header + 16].copy_from_slice(&0x1000u64.to_le_bytes());
    valid[header + 16..header + 24].copy_from_slice(&0x0040_0000u64.to_le_bytes());
    valid[header + 32..header + 40].copy_from_slice(&1u64.to_le_bytes());
    valid[header + 40..header + 48].copy_from_slice(&1u64.to_le_bytes());
    valid[header + 48..header + 56].copy_from_slice(&PAGE_SIZE.to_le_bytes());
    valid[0x1000] = 0xC3;

    let image = match parse(&valid) {
        Ok(image) => image,
        Err(_) => return false,
    };
    let Some(segment) = image.segments.first() else {
        return false;
    };
    if image.entry_point != 0x0040_0000
        || image.page_count != 1
        || image.segments.len() != 1
        || segment.file_offset != 0x1000
        || segment.virtual_address != 0x0040_0000
        || segment.file_size != 1
        || segment.memory_size != 1
        || segment.page_start != 0x0040_0000
        || segment.page_end != 0x0040_1000
        || segment.writable
        || !segment.executable
        || MAX_LOAD_PAGES < image.page_count
    {
        return false;
    }

    for reserved_address in [
        crate::user_layout::SHARED_ARENA_BASE,
        crate::user_layout::SHARED_ARENA_END,
        crate::user_layout::USER_HEAP_BASE,
        crate::user_layout::USER_HEAP_END,
        crate::user_layout::USER_STACK_BASE,
    ] {
        let mut reserved_image = valid.clone();
        reserved_image[24..32].copy_from_slice(&reserved_address.to_le_bytes());
        reserved_image[header + 16..header + 24]
            .copy_from_slice(&reserved_address.to_le_bytes());
        if !matches!(parse(&reserved_image), Err(ElfError::SegmentOutsideUserRange)) {
            return false;
        }
    }

    let mut invalid_magic = valid.clone();
    invalid_magic[0] = 0;
    if !matches!(parse(&invalid_magic), Err(ElfError::InvalidMagic)) {
        return false;
    }

    let mut writable_executable = valid.clone();
    writable_executable[header + 4..header + 8]
        .copy_from_slice(&(PF_R | PF_W | PF_X).to_le_bytes());
    if !matches!(
        parse(&writable_executable),
        Err(ElfError::WritableExecutableSegment)
    ) {
        return false;
    }

    let mut interpreter = valid;
    interpreter[header..header + 4].copy_from_slice(&PT_INTERP.to_le_bytes());
    matches!(
        parse(&interpreter),
        Err(ElfError::UnsupportedDynamicLinking)
    )
}
