#![cfg(test)]

use std::vec::Vec;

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
    assert_eq!(find_virtual_range(&[active, quarantined], 16, 5), None);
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
    assert_eq!(MAX_MAPPINGS, 128);
    assert_eq!(MAX_PROCESS_PAGES, 262_144);
    assert_eq!(MAX_MAPPING_PAGE_TABLES, 640);
    assert_eq!(MAX_GLOBAL_PAGES, 4_194_304);
    assert_eq!(MAX_GLOBAL_DYNAMIC_PAGES, 14_680_064);
    let heap_pages = 8_388_608;
    let anonymous_pages = MAX_GLOBAL_PAGES;
    let shared_pages = 2_097_152;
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
    assert_eq!(USER_MAPPING_ARENA_PAGES, 8_589_934_592);
    assert_eq!(
        USER_MAPPING_ARENA_END - USER_MAPPING_ARENA_BASE,
        32 * 1024 * 1024 * 1024 * 1024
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

#[path = "../../../src/user_mapping.rs"]
mod user_mapping;

use user_mapping::{
    MapFailure, MapOperation, OwnerRangeError, UnmapFailure, map_transaction, unmap_transaction,
};

#[derive(Debug, Eq, PartialEq)]
struct FakePage(usize);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Fault {
    Allocation,
    Mapping,
    Unmapping,
}

#[test]
fn allocation_failure_rolls_back_the_allocated_prefix() {
    let mut owners = [None, None, None];
    let mut next = 0usize;
    let mut released = Vec::new();
    let mut operations = Vec::new();
    let outcome = map_transaction(
        &mut owners,
        0,
        3,
        || {
            if next == 1 {
                return Err(Fault::Allocation);
            }
            let page = FakePage(next);
            next += 1;
            Ok(page)
        },
        |operation, _, _| {
            operations.push(operation);
            Ok(())
        },
        |page| {
            released.push(page.0);
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(
        outcome.failure,
        Some(MapFailure::Allocation(Fault::Allocation))
    );
    assert_eq!(outcome.allocated_pages, 1);
    assert_eq!(outcome.mapped_pages, 1);
    assert_eq!(outcome.released_pages, 1);
    assert_eq!(outcome.retained_pages, 0);
    assert!(!outcome.quarantined);
    assert_eq!(released, [0]);
    assert_eq!(operations, [MapOperation::Map, MapOperation::Unmap]);
    assert!(owners.iter().all(Option::is_none));
}

#[test]
fn mapping_failure_rolls_back_every_installed_page() {
    let mut owners = [None, None, None];
    let mut next = 0usize;
    let mut operations = Vec::new();
    let mut released = Vec::new();
    let outcome = map_transaction(
        &mut owners,
        0,
        3,
        || {
            let page = FakePage(next);
            next += 1;
            Ok::<_, Fault>(page)
        },
        |operation, offset, _| {
            operations.push((operation, offset));
            if operation == MapOperation::Map && offset == 1 {
                Err(Fault::Mapping)
            } else {
                Ok(())
            }
        },
        |page| {
            released.push(page.0);
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(outcome.failure, Some(MapFailure::Mapping(Fault::Mapping)));
    assert_eq!(
        operations,
        [
            (MapOperation::Map, 0),
            (MapOperation::Map, 1),
            (MapOperation::Unmap, 0),
        ]
    );
    assert_eq!(released, [0, 1]);
    assert_eq!(outcome.released_pages, 2);
    assert_eq!(outcome.retained_pages, 0);
    assert!(!outcome.quarantined);
    assert!(owners.iter().all(Option::is_none));
}

#[test]
fn rollback_unmap_failure_retains_the_owner_and_quarantines() {
    let mut owners = [None, None];
    let mut next = 0usize;
    let outcome = map_transaction(
        &mut owners,
        0,
        2,
        || {
            let page = FakePage(next);
            next += 1;
            Ok::<_, Fault>(page)
        },
        |operation, offset, _| match (operation, offset) {
            (MapOperation::Map, 0) => Ok(()),
            (MapOperation::Map, 1) => Err(Fault::Mapping),
            (MapOperation::Unmap, 0) => Err(Fault::Unmapping),
            _ => Ok(()),
        },
        |page| if page.0 == 0 { Err(page) } else { Ok(()) },
    )
    .unwrap();

    assert_eq!(outcome.failure, Some(MapFailure::Mapping(Fault::Mapping)));
    assert_eq!(outcome.retained_pages, 1);
    assert_eq!(outcome.released_pages, 1);
    assert!(outcome.quarantined);
    assert_eq!(owners[0], Some(FakePage(0)));
    assert_eq!(owners[1], None);
}

#[test]
fn frame_release_failure_restores_owner_and_quarantines() {
    let mut owners = [None, None];
    let mut next = 0usize;
    let outcome = map_transaction(
        &mut owners,
        0,
        2,
        || {
            let page = FakePage(next);
            next += 1;
            Ok::<_, Fault>(page)
        },
        |operation, offset, _| {
            if operation == MapOperation::Map && offset == 1 {
                Err(Fault::Mapping)
            } else {
                Ok(())
            }
        },
        |page| if page.0 == 0 { Err(page) } else { Ok(()) },
    )
    .unwrap();

    assert_eq!(outcome.retained_pages, 1);
    assert_eq!(outcome.released_pages, 1);
    assert!(outcome.quarantined);
    assert_eq!(owners[0], Some(FakePage(0)));
    assert_eq!(owners[1], None);
}

#[test]
fn unmap_pte_failure_releases_no_frames() {
    let mut owners = [Some(FakePage(0)), Some(FakePage(1))];
    let mut release_calls = 0usize;
    let outcome = unmap_transaction(
        &mut owners,
        0,
        2,
        |offset| {
            if offset == 1 {
                Err(Fault::Unmapping)
            } else {
                Ok(())
            }
        },
        |page| {
            release_calls += 1;
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(
        outcome.failure,
        Some(UnmapFailure::PageTable(Fault::Unmapping))
    );
    assert_eq!(outcome.unmapped_pages, 1);
    assert_eq!(outcome.released_pages, 0);
    assert_eq!(outcome.retained_pages, 2);
    assert!(outcome.quarantined);
    assert_eq!(release_calls, 0);
    assert_eq!(owners, [Some(FakePage(0)), Some(FakePage(1))]);
}

#[test]
fn unmap_release_failure_retains_only_the_failed_owner() {
    let mut owners = [Some(FakePage(0)), Some(FakePage(1))];
    let mut unmapped = Vec::new();
    let outcome = unmap_transaction(
        &mut owners,
        0,
        2,
        |offset| {
            unmapped.push(offset);
            Ok::<_, Fault>(())
        },
        |page| if page.0 == 1 { Err(page) } else { Ok(()) },
    )
    .unwrap();

    assert_eq!(unmapped, [0, 1]);
    assert_eq!(outcome.failure, Some(UnmapFailure::FrameRelease));
    assert_eq!(outcome.unmapped_pages, 2);
    assert_eq!(outcome.released_pages, 1);
    assert_eq!(outcome.retained_pages, 1);
    assert!(outcome.quarantined);
    assert_eq!(owners, [None, Some(FakePage(1))]);
}

#[test]
fn invalid_or_missing_owner_ranges_are_rejected_without_mutation() {
    let mut owners = [Some(FakePage(0)), None];
    assert_eq!(
        map_transaction(
            &mut owners,
            0,
            1,
            || Ok::<_, Fault>(FakePage(1)),
            |_, _, _| Ok(()),
            |_| Ok(()),
        ),
        Err(OwnerRangeError::Occupied),
    );
    assert_eq!(
        unmap_transaction(&mut owners, 0, 2, |_| Ok::<_, Fault>(()), |_| Ok(()),),
        Err(OwnerRangeError::MissingOwner),
    );
    assert_eq!(owners, [Some(FakePage(0)), None]);
    assert_eq!(
        map_transaction(
            &mut owners,
            usize::MAX,
            2,
            || Ok::<_, Fault>(FakePage(1)),
            |_, _, _| Ok(()),
            |_| Ok(()),
        ),
        Err(OwnerRangeError::InvalidRange),
    );
}
