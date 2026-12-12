#![cfg(test)]

#[path = "../../../src/user_layout.rs"]
mod user_layout;
#[path = "../../../abi/user_mapping.rs"]
mod user_mapping_abi;

use user_layout::{
    USER_MAPPING_ARENA_BASE, USER_MAPPING_ARENA_END, USER_MAPPING_ARENA_PAGES,
    USER_MAPPING_GUARD_BASE, USER_MAPPING_TRAILING_GUARD_END, overlaps_reserved,
};
use user_mapping_abi::{
    MAX_GLOBAL_DYNAMIC_PAGES, MAX_GLOBAL_PAGES, MAX_MAPPING_PAGE_TABLES, MAX_MAPPINGS,
    MAX_PROCESS_PAGES, MappingDescriptor, MappingState, PAGE_SIZE, VM_READ, VM_VALID_FLAGS,
    VM_WRITE, aggregate_quota_allows, find_owner_range, find_virtual_range, flags_valid,
    quota_allows, round_pages,
};

#[test]
fn byte_lengths_round_up_with_checked_arithmetic() {
    assert_eq!(round_pages(0), None);
    assert_eq!(round_pages(1), Some(1));
    assert_eq!(round_pages(PAGE_SIZE), Some(1));
    assert_eq!(round_pages(PAGE_SIZE + 1), Some(2));
    assert_eq!(round_pages(usize::MAX), None);
}

#[test]
fn mapping_flags_require_read_and_reject_unknown_bits() {
    assert!(!flags_valid(0));
    assert!(flags_valid(VM_READ));
    assert!(flags_valid(VM_READ | VM_WRITE));
    assert!(!flags_valid(VM_WRITE));
    assert!(!flags_valid(VM_VALID_FLAGS | (1 << 8)));
}

#[test]
fn virtual_first_fit_is_independent_of_descriptor_order() {
    let a = MappingDescriptor::new(MappingState::Active, 8, 4, 0, 4, true);
    let b = MappingDescriptor::new(MappingState::Active, 0, 3, 4, 3, false);
    let c = MappingDescriptor::new(MappingState::Active, 20, 2, 7, 2, true);
    assert_eq!(find_virtual_range(&[a, b, c], 32, 3), Some(3));
    assert_eq!(find_virtual_range(&[c, b, a], 32, 3), Some(3));
}

#[test]
fn quarantined_ranges_remain_reserved_and_freed_holes_are_reused() {
    let active = MappingDescriptor::new(MappingState::Active, 0, 4, 0, 4, true);
    let quarantined = MappingDescriptor::new(MappingState::Quarantined, 8, 4, 4, 4, false);
    assert_eq!(find_virtual_range(&[active, quarantined], 16, 4), Some(4));
    assert_eq!(find_virtual_range(&[quarantined], 16, 4), Some(0));
    assert_eq!(find_virtual_range(&[active, quarantined], 16, 5), Some(12));
}

#[test]
fn corrupt_descriptors_fail_closed() {
    let empty_range = MappingDescriptor::new(MappingState::Active, 0, 0, 0, 0, true);
    let overflow = MappingDescriptor::new(MappingState::Active, usize::MAX, 2, 0, 2, true);
    assert_eq!(find_virtual_range(&[empty_range], 16, 1), None);
    assert_eq!(find_virtual_range(&[overflow], 16, 1), None);
    assert_eq!(find_virtual_range(&[], 16, 0), None);
    assert_eq!(find_virtual_range(&[], 16, 17), None);
}

#[test]
fn owner_slot_selection_finds_contiguous_free_runs() {
    let owners = [Some(1u8), None, None, Some(2), None, None, None, Some(3)];
    assert_eq!(find_owner_range(&owners, 2), Some(1));
    assert_eq!(find_owner_range(&owners, 3), Some(4));
    assert_eq!(find_owner_range(&owners, 4), None);
    assert_eq!(find_owner_range(&owners, 0), None);
}

#[test]
fn process_category_and_aggregate_quotas_enforce_boundaries() {
    assert_eq!(MAX_MAPPINGS, 16);
    assert_eq!(MAX_PROCESS_PAGES, 1024);
    assert_eq!(MAX_MAPPING_PAGE_TABLES, 18);
    assert_eq!(MAX_GLOBAL_PAGES, 4096);
    assert_eq!(MAX_GLOBAL_DYNAMIC_PAGES, 16384);
    let heap_pages = 8 * 1024;
    let anonymous_pages = MAX_GLOBAL_PAGES;
    let shared_pages = 4 * 1024;
    let combined_pages = heap_pages + anonymous_pages + shared_pages;
    assert_eq!(combined_pages, MAX_GLOBAL_DYNAMIC_PAGES);
    assert!(aggregate_quota_allows(combined_pages - 1, 1));
    assert!(!aggregate_quota_allows(combined_pages, 1));
    assert!(quota_allows(0, MAX_PROCESS_PAGES, MAX_PROCESS_PAGES));
    assert!(!quota_allows(MAX_PROCESS_PAGES, 1, MAX_PROCESS_PAGES));
    assert!(quota_allows(MAX_GLOBAL_PAGES - 1, 1, MAX_GLOBAL_PAGES));
    assert!(!quota_allows(MAX_GLOBAL_PAGES, 1, MAX_GLOBAL_PAGES));
    assert!(aggregate_quota_allows(MAX_GLOBAL_DYNAMIC_PAGES - 1, 1));
    assert!(!aggregate_quota_allows(MAX_GLOBAL_DYNAMIC_PAGES, 1));
    assert!(!aggregate_quota_allows(usize::MAX, 1));
}

#[test]
fn anonymous_arena_and_guards_are_reserved_from_elf_segments() {
    assert_eq!(USER_MAPPING_ARENA_PAGES, 262_144);
    assert_eq!(
        USER_MAPPING_ARENA_END - USER_MAPPING_ARENA_BASE,
        1024 * 1024 * 1024
    );
    assert!(USER_MAPPING_ARENA_BASE % (2 * 1024 * 1024) == 0);
    assert!(overlaps_reserved(
        USER_MAPPING_GUARD_BASE,
        USER_MAPPING_ARENA_BASE
    ));
    assert!(overlaps_reserved(
        USER_MAPPING_ARENA_BASE,
        USER_MAPPING_ARENA_END
    ));
    assert!(overlaps_reserved(
        USER_MAPPING_ARENA_END,
        USER_MAPPING_TRAILING_GUARD_END
    ));
    assert!(!overlaps_reserved(
        USER_MAPPING_TRAILING_GUARD_END,
        USER_MAPPING_TRAILING_GUARD_END + PAGE_SIZE as u64
    ));
}
