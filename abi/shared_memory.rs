pub const PAGE_SIZE: usize = 4096;
pub const MAX_OBJECT_SIZE: usize = 512 * 1024 * 1024;
pub const MAX_TOTAL_SIZE: usize = 8 * 1024 * 1024 * 1024;
pub const MAX_OBJECTS: usize = 16;
pub const MAX_HANDLES_PER_PROCESS: usize = 32;
pub const MAX_OBJECT_PAGES: usize = MAX_OBJECT_SIZE / PAGE_SIZE;
pub const MAX_TOTAL_PAGES: usize = MAX_TOTAL_SIZE / PAGE_SIZE;
pub const RIGHT_READ: u64 = 1;
pub const RIGHT_WRITE: u64 = 2;
pub const RIGHT_GRANT: u64 = 4;
pub const ALL_RIGHTS: u64 = RIGHT_READ | RIGHT_WRITE | RIGHT_GRANT;

pub fn round_size(requested: usize) -> Option<usize> {
    if requested == 0 || requested > MAX_OBJECT_SIZE {
        return None;
    }
    requested
        .checked_add(PAGE_SIZE - 1)
        .map(|size| size & !(PAGE_SIZE - 1))
}

pub const fn quota_allows(current_pages: usize, requested_pages: usize) -> bool {
    match current_pages.checked_add(requested_pages) {
        Some(total) => total <= MAX_TOTAL_PAGES,
        None => false,
    }
}

pub const fn rights_valid(requested: u64) -> bool {
    requested & !ALL_RIGHTS == 0 && requested & RIGHT_READ != 0
}

pub const fn rights_subset(requested: u64, granted: u64) -> bool {
    rights_valid(requested) && requested & !granted == 0
}

pub const fn next_generation(current: u64) -> Option<u64> {
    current.checked_add(1)
}

pub const fn next_token(current: u64) -> Option<(u64, u64)> {
    if current == 0 || current > i64::MAX as u64 {
        return None;
    }
    match current.checked_add(1) {
        Some(next) => Some((current, next)),
        None => None,
    }
}

pub const fn retain_reference(current: usize) -> Option<usize> {
    current.checked_add(1)
}

pub const fn release_reference(current: usize) -> Option<usize> {
    if current == 0 {
        None
    } else {
        Some(current - 1)
    }
}

pub const fn allocation_rollback(
    requested_pages: usize,
    allocated_pages: usize,
    freed_pages: usize,
) -> Option<usize> {
    if allocated_pages > requested_pages || freed_pages > allocated_pages {
        None
    } else {
        Some(allocated_pages - freed_pages)
    }
}

pub const fn generation_matches(active: bool, current: u64, expected: u64) -> bool {
    active && current != 0 && current == expected
}
