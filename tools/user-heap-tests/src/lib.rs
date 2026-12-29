#![cfg(test)]

#[path = "../../../userland/src/user_heap.rs"]
mod user_heap;
#[path = "../../../src/user_layout.rs"]
mod user_layout;
#[path = "../../../abi/user_mapping.rs"]
mod user_mapping_abi;

use core::{alloc::Layout, ptr::NonNull};
use user_heap::{FreeList, MAX_ALIGNMENT, MIN_GROWTH_PAGES, PAGE_SIZE};
use user_layout::{
    HeapGrowthLimitError, MAX_GLOBAL_USER_HEAP_PAGES, MAX_USER_HEAP_PAGES, validate_heap_growth,
};

#[repr(align(4096))]
struct Arena([u8; 16 * PAGE_SIZE]);

#[test]
fn first_fit_splits_and_honors_alignment() {
    let mut arena = Arena([0; 16 * PAGE_SIZE]);
    let mut heap = FreeList::new();
    unsafe {
        assert!(heap.add_region(arena.0.as_mut_ptr(), arena.0.len()));
        let layout = Layout::from_size_align(257, 256).unwrap();
        let first = heap.allocate(layout);
        assert!(!first.is_null());
        assert_eq!(first as usize & 255, 0);
        first.write_bytes(0x5A, layout.size());
        assert!(
            core::slice::from_raw_parts(first, layout.size())
                .iter()
                .all(|byte| *byte == 0x5A)
        );
        heap.deallocate(first);
        let second = heap.allocate(layout);
        assert_eq!(second, first);
        heap.deallocate(second);
    }
}

#[test]
fn adjacent_freed_blocks_coalesce() {
    let mut arena = Arena([0; 16 * PAGE_SIZE]);
    let mut heap = FreeList::new();
    unsafe {
        assert!(heap.add_region(arena.0.as_mut_ptr(), arena.0.len()));
        let layout = Layout::from_size_align(128, 8).unwrap();
        let first = heap.allocate(layout);
        let second = heap.allocate(layout);
        let third = heap.allocate(layout);
        assert!(!first.is_null() && !second.is_null() && !third.is_null());
        heap.deallocate(first);
        heap.deallocate(second);
        let merged = heap.allocate(Layout::from_size_align(256, 8).unwrap());
        assert_eq!(merged, first);
        heap.deallocate(merged);
        heap.deallocate(third);
    }
}

#[test]
fn growth_provider_runs_only_after_free_list_misses() {
    let mut arena = Arena([0; 16 * PAGE_SIZE]);
    let mut heap = FreeList::new();
    let mut calls = 0usize;
    unsafe {
        let layout = Layout::from_size_align(6000, 16).unwrap();
        let first = heap.allocate_with_growth(layout, |pages| {
            calls += 1;
            assert!(pages >= MIN_GROWTH_PAGES);
            Some((NonNull::new(arena.0.as_mut_ptr()).unwrap(), arena.0.len()))
        });
        assert!(!first.is_null());
        assert_eq!(calls, 1);
        let second = heap.allocate_with_growth(layout, |_| {
            calls += 1;
            None
        });
        assert!(!second.is_null());
        assert_eq!(calls, 1);
        heap.deallocate(first);
        heap.deallocate(second);
    }
}

#[test]
fn large_allocations_cross_pages_without_overlapping_live_blocks() {
    let mut arena = Arena([0; 16 * PAGE_SIZE]);
    let mut heap = FreeList::new();
    unsafe {
        assert!(heap.add_region(arena.0.as_mut_ptr(), arena.0.len()));
        let first_layout = Layout::from_size_align(9000, 64).unwrap();
        let second_layout = Layout::from_size_align(7000, 4096).unwrap();
        let first = heap.allocate(first_layout);
        let second = heap.allocate(second_layout);
        assert!(!first.is_null() && !second.is_null());
        let first_start = first as usize;
        let first_end = first_start + first_layout.size();
        let second_start = second as usize;
        let second_end = second_start + second_layout.size();
        assert!(first_end <= second_start || second_end <= first_start);
        first.write_bytes(0xA5, first_layout.size());
        second.write_bytes(0x5A, second_layout.size());
        assert!(
            core::slice::from_raw_parts(first, first_layout.size())
                .iter()
                .all(|byte| *byte == 0xA5)
        );
        assert!(
            core::slice::from_raw_parts(second, second_layout.size())
                .iter()
                .all(|byte| *byte == 0x5A)
        );
        heap.deallocate(first);
        heap.deallocate(second);
    }
}

#[test]
fn invalid_alignment_and_failed_growth_do_not_corrupt_the_list() {
    let mut arena = Arena([0; 16 * PAGE_SIZE]);
    let mut heap = FreeList::new();
    unsafe {
        assert!(heap.add_region(arena.0.as_mut_ptr(), arena.0.len()));
        assert!(!heap.add_region(arena.0.as_mut_ptr().add(1), PAGE_SIZE));
        assert!(!heap.add_region(arena.0.as_mut_ptr(), 0));
        let unsupported = Layout::from_size_align(8, MAX_ALIGNMENT * 2).unwrap();
        assert!(heap.allocate(unsupported).is_null());
        let missing = Layout::from_size_align(32 * PAGE_SIZE, 16).unwrap();
        assert!(heap.allocate_with_growth(missing, |_| None).is_null());
        let available = heap.allocate(Layout::from_size_align(1024, 8).unwrap());
        assert!(!available.is_null());
        heap.deallocate(available);
    }
}

#[test]
fn process_and_global_heap_quotas_enforce_exact_boundaries() {
    const PROCESS_LIMIT: usize = 4_194_304; // 16 GiB
    const GLOBAL_LIMIT: usize = 8_388_608; // 32 GiB
    assert_eq!(MAX_USER_HEAP_PAGES, PROCESS_LIMIT);
    assert_eq!(MAX_GLOBAL_USER_HEAP_PAGES, GLOBAL_LIMIT);
    assert_eq!(validate_heap_growth(0, 0, PROCESS_LIMIT), Ok(PROCESS_LIMIT));
    assert_eq!(
        validate_heap_growth(PROCESS_LIMIT, 0, 1),
        Err(HeapGrowthLimitError::OutOfMemory)
    );
    assert_eq!(validate_heap_growth(0, GLOBAL_LIMIT - 1, 1), Ok(1));
    assert_eq!(
        validate_heap_growth(0, GLOBAL_LIMIT, 1),
        Err(HeapGrowthLimitError::OutOfMemory)
    );
    assert_eq!(
        validate_heap_growth(usize::MAX, 0, 1),
        Err(HeapGrowthLimitError::InvalidArgument)
    );
    assert_eq!(
        validate_heap_growth(0, 0, 0),
        Err(HeapGrowthLimitError::InvalidArgument)
    );
}
