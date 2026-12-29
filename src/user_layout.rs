//! Reserved lower-half virtual-address regions shared by ELF loading and user tasks.
pub const PAGE_SIZE: u64 = 4096;
pub const USER_CANONICAL_LIMIT: u64 = 1 << 47;
pub const SHARED_ARENA_BASE: u64 = 0x0000_4000_0000_0000;
pub const SHARED_ARENA_SIZE: u64 = 8 * 1024 * 1024 * 1024;
pub const SHARED_ARENA_END: u64 = SHARED_ARENA_BASE + SHARED_ARENA_SIZE;
pub const USER_HEAP_GUARD_SIZE: u64 = 2 * 1024 * 1024;
pub const USER_HEAP_GUARD_BASE: u64 = SHARED_ARENA_END;
pub const USER_HEAP_BASE: u64 = USER_HEAP_GUARD_BASE + USER_HEAP_GUARD_SIZE;
pub const USER_HEAP_SIZE: u64 = 16 * 1024 * 1024 * 1024;
pub const USER_HEAP_END: u64 = USER_HEAP_BASE + USER_HEAP_SIZE;
pub const USER_HEAP_TRAILING_GUARD_END: u64 = USER_HEAP_END + PAGE_SIZE;
pub const MAX_USER_HEAP_PAGES: usize = (USER_HEAP_SIZE / PAGE_SIZE) as usize;
pub const MAX_GLOBAL_USER_HEAP_PAGES: usize = (32 * 1024 * 1024 * 1024) / PAGE_SIZE as usize;

pub const USER_MAPPING_GUARD_BASE: u64 = USER_HEAP_TRAILING_GUARD_END;
pub const USER_MAPPING_GUARD_SIZE: u64 = 2 * 1024 * 1024;
pub const USER_MAPPING_GUARD_END: u64 = USER_MAPPING_GUARD_BASE + USER_MAPPING_GUARD_SIZE;
pub const USER_MAPPING_ARENA_BASE: u64 =
    (USER_MAPPING_GUARD_END + (2 * 1024 * 1024 - 1)) & !(2 * 1024 * 1024 - 1);
pub const USER_MAPPING_ARENA_SIZE: u64 = 32 * 1024 * 1024 * 1024 * 1024;
pub const USER_MAPPING_ARENA_END: u64 = USER_MAPPING_ARENA_BASE + USER_MAPPING_ARENA_SIZE;
pub const USER_MAPPING_TRAILING_GUARD_SIZE: u64 = 2 * 1024 * 1024;
pub const USER_MAPPING_TRAILING_GUARD_END: u64 =
    USER_MAPPING_ARENA_END + USER_MAPPING_TRAILING_GUARD_SIZE;
pub const USER_MAPPING_ARENA_PAGES: usize = (USER_MAPPING_ARENA_SIZE / PAGE_SIZE) as usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeapGrowthLimitError {
    InvalidArgument,
    OutOfMemory,
}

/// Validates per-process and global heap quotas before any page is mapped.
pub const fn validate_heap_growth(
    process_pages: usize,
    global_pages: usize,
    requested_pages: usize,
) -> Result<usize, HeapGrowthLimitError> {
    if requested_pages == 0 {
        return Err(HeapGrowthLimitError::InvalidArgument);
    }
    let Some(process_end) = process_pages.checked_add(requested_pages) else {
        return Err(HeapGrowthLimitError::InvalidArgument);
    };
    if process_end > MAX_USER_HEAP_PAGES {
        return Err(HeapGrowthLimitError::OutOfMemory);
    }
    let Some(global_end) = global_pages.checked_add(requested_pages) else {
        return Err(HeapGrowthLimitError::OutOfMemory);
    };
    if global_end > MAX_GLOBAL_USER_HEAP_PAGES {
        return Err(HeapGrowthLimitError::OutOfMemory);
    }
    Ok(process_end)
}
pub const USER_STACK_END: u64 = 0x0000_7FFF_FFFF_F000;
pub const USER_STACK_SIZE: u64 = 8 * 1024 * 1024;
pub const USER_STACK_BASE: u64 = USER_STACK_END - USER_STACK_SIZE;
pub const USER_STACK_PAGES: usize = (USER_STACK_SIZE / PAGE_SIZE) as usize;
pub const USER_ELF_ADDRESS_END: u64 = 0x0000_7FFF_FF00_0000;
const _: () = assert!(SHARED_ARENA_BASE % PAGE_SIZE == 0);
const _: () = assert!(SHARED_ARENA_SIZE % PAGE_SIZE == 0);
const _: () = assert!(SHARED_ARENA_BASE % (2 * 1024 * 1024) == 0);
const _: () = assert!(SHARED_ARENA_END <= USER_HEAP_GUARD_BASE);
const _: () = assert!(USER_HEAP_GUARD_SIZE >= 2 * 1024 * 1024);
const _: () = assert!(USER_HEAP_BASE % PAGE_SIZE == 0);
const _: () = assert!(USER_HEAP_SIZE % PAGE_SIZE == 0);
const _: () = assert!(USER_HEAP_END <= USER_CANONICAL_LIMIT);
const _: () = assert!(USER_HEAP_TRAILING_GUARD_END < USER_MAPPING_GUARD_END);
const _: () = assert!(USER_MAPPING_GUARD_END <= USER_MAPPING_ARENA_BASE);
const _: () = assert!(USER_MAPPING_ARENA_BASE % (2 * 1024 * 1024) == 0);
const _: () = assert!(USER_MAPPING_ARENA_SIZE % PAGE_SIZE == 0);
const _: () = assert!(USER_MAPPING_ARENA_END <= USER_CANONICAL_LIMIT);
const _: () = assert!(USER_MAPPING_ARENA_END < USER_MAPPING_TRAILING_GUARD_END);
const _: () = assert!(USER_MAPPING_TRAILING_GUARD_END < USER_STACK_BASE);
const _: () = assert!(USER_MAPPING_ARENA_PAGES == 8_589_934_592);
const _: () = assert!(USER_HEAP_TRAILING_GUARD_END < USER_STACK_BASE);
const _: () = assert!(USER_STACK_SIZE % PAGE_SIZE == 0);
const _: () = assert!(USER_STACK_PAGES >= 4);
const _: () = assert!(USER_STACK_END - USER_STACK_BASE == USER_STACK_SIZE);
const _: () = assert!(USER_ELF_ADDRESS_END + PAGE_SIZE <= USER_STACK_BASE);
const _: () = assert!(USER_STACK_END <= USER_CANONICAL_LIMIT);
const _: () = assert!(USER_HEAP_TRAILING_GUARD_END < USER_ELF_ADDRESS_END);
const fn overlaps(start: u64, end: u64, region_start: u64, region_end: u64) -> bool {
    start < region_end && end > region_start
}
/// Returns whether a non-empty half-open range intersects a reserved user region.
pub const fn overlaps_reserved(start: u64, end: u64) -> bool {
    start < end
        && (overlaps(start, end, SHARED_ARENA_BASE, SHARED_ARENA_END)
            || overlaps(start, end, USER_HEAP_GUARD_BASE, USER_HEAP_BASE)
            || overlaps(start, end, USER_HEAP_BASE, USER_HEAP_END)
            || overlaps(start, end, USER_HEAP_END, USER_HEAP_TRAILING_GUARD_END)
            || overlaps(start, end, USER_MAPPING_GUARD_BASE, USER_MAPPING_ARENA_BASE)
            || overlaps(start, end, USER_MAPPING_ARENA_BASE, USER_MAPPING_ARENA_END)
            || overlaps(
                start,
                end,
                USER_MAPPING_ARENA_END,
                USER_MAPPING_TRAILING_GUARD_END,
            )
            || overlaps(start, end, USER_STACK_BASE, USER_STACK_END))
}
