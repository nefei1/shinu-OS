//! Fixed metadata and pure policy helpers for private anonymous mappings.

// The complete ABI surface is shared with separately compiled userland.
#![allow(dead_code)]

pub const PAGE_SIZE: usize = 4096;
pub const MAX_MAPPINGS: usize = 128;
pub const MAX_PROCESS_PAGES: usize = 262_144;
/// Conservative upper bound on 4 KiB page-table leaves touched by the
/// maximum number of contiguous mapping descriptors and backing pages.
pub const MAX_MAPPING_PAGE_TABLES: usize = MAX_MAPPINGS + (MAX_PROCESS_PAGES + 511) / 512;
pub const MAX_GLOBAL_PAGES: usize = 4_194_304;
pub const MAX_GLOBAL_DYNAMIC_PAGES: usize = 14_680_064;

pub const VM_READ: u64 = 1;
pub const VM_WRITE: u64 = 1 << 1;
pub const VM_VALID_FLAGS: u64 = VM_READ | VM_WRITE;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum MappingState {
    Free = 0,
    Active = 1,
    Quarantined = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MappingDescriptor {
    pub state: MappingState,
    pub virtual_start_page: usize,
    pub page_count: usize,
    pub owner_start: usize,
    pub owner_count: usize,
    pub writable: bool,
}

impl MappingDescriptor {
    pub const fn empty() -> Self {
        Self {
            state: MappingState::Free,
            virtual_start_page: 0,
            page_count: 0,
            owner_start: 0,
            owner_count: 0,
            writable: false,
        }
    }

    pub const fn new(
        state: MappingState,
        virtual_start_page: usize,
        page_count: usize,
        owner_start: usize,
        owner_count: usize,
        writable: bool,
    ) -> Self {
        Self {
            state,
            virtual_start_page,
            page_count,
            owner_start,
            owner_count,
            writable,
        }
    }
}

/// Rounds a positive byte length to its backing-page count.
pub const fn round_pages(length: usize) -> Option<usize> {
    if length == 0 {
        return None;
    }
    let Some(rounded) = length.checked_add(PAGE_SIZE - 1) else {
        return None;
    };
    Some(rounded / PAGE_SIZE)
}

pub const fn flags_valid(flags: u64) -> bool {
    flags & !VM_VALID_FLAGS == 0 && flags & VM_READ != 0
}

pub const fn quota_allows(current: usize, requested: usize, limit: usize) -> bool {
    match current.checked_add(requested) {
        Some(total) => total <= limit,
        None => false,
    }
}

pub const fn aggregate_quota_allows(current: usize, requested: usize) -> bool {
    quota_allows(current, requested, MAX_GLOBAL_DYNAMIC_PAGES)
}

/// Finds the first contiguous virtual interval not occupied by an active or
/// quarantined descriptor. Descriptor insertion order does not affect placement.
/// Corrupt or out-of-range metadata fails closed.
pub fn find_virtual_range(
    descriptors: &[MappingDescriptor],
    arena_pages: usize,
    requested_pages: usize,
) -> Option<usize> {
    if requested_pages == 0 || requested_pages > arena_pages {
        return None;
    }

    let mut candidate = 0usize;
    loop {
        let candidate_end = candidate.checked_add(requested_pages)?;
        if candidate_end > arena_pages {
            return None;
        }

        let mut conflict_end = candidate;
        for descriptor in descriptors {
            if descriptor.state == MappingState::Free {
                continue;
            }
            if descriptor.page_count == 0 {
                return None;
            }
            let end = descriptor
                .virtual_start_page
                .checked_add(descriptor.page_count)?;
            if end > arena_pages {
                return None;
            }
            if descriptor.virtual_start_page < candidate_end
                && candidate < end
                && end > conflict_end
            {
                conflict_end = end;
            }
        }

        if conflict_end == candidate {
            return Some(candidate);
        }
        candidate = conflict_end;
    }
}

/// Finds a contiguous run of unowned page-owner slots.
pub fn find_owner_range<T>(owners: &[Option<T>], requested: usize) -> Option<usize> {
    if requested == 0 || requested > owners.len() {
        return None;
    }
    owners
        .windows(requested)
        .position(|window| window.iter().all(Option::is_none))
}
