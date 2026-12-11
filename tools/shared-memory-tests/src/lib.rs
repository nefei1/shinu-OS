#[path = "../../../abi/shared_memory.rs"]
mod shared_memory;

#[cfg(test)]
mod tests {
    use super::shared_memory::*;

    #[test]
    fn size_validation_and_page_rounding_are_bounded() {
        assert_eq!(round_size(0), None);
        assert_eq!(round_size(1), Some(PAGE_SIZE));
        assert_eq!(round_size(PAGE_SIZE), Some(PAGE_SIZE));
        assert_eq!(round_size(PAGE_SIZE + 1), Some(PAGE_SIZE * 2));
        assert_eq!(round_size(MAX_OBJECT_SIZE), Some(MAX_OBJECT_SIZE));
        assert_eq!(round_size(MAX_OBJECT_SIZE + 1), None);
        assert_eq!(round_size(usize::MAX), None);
    }

    #[test]
    fn global_quota_rejects_overflow_and_exactly_bounds_capacity() {
        assert!(quota_allows(0, MAX_TOTAL_PAGES));
        assert!(quota_allows(MAX_TOTAL_PAGES - 1, 1));
        assert!(!quota_allows(MAX_TOTAL_PAGES, 1));
        assert!(!quota_allows(usize::MAX, 1));
    }

    #[test]
    fn rights_require_read_and_reject_unknown_bits() {
        assert!(rights_valid(RIGHT_READ));
        assert!(rights_valid(RIGHT_READ | RIGHT_WRITE));
        assert!(rights_valid(ALL_RIGHTS));
        assert!(!rights_valid(0));
        assert!(!rights_valid(RIGHT_WRITE));
        assert!(!rights_valid(ALL_RIGHTS | (1 << 8)));
    }

    #[test]
    fn delegated_rights_cannot_exceed_the_grantor() {
        assert!(rights_subset(RIGHT_READ, ALL_RIGHTS));
        assert!(rights_subset(
            RIGHT_READ | RIGHT_WRITE,
            RIGHT_READ | RIGHT_WRITE
        ));
        assert!(!rights_subset(RIGHT_READ | RIGHT_WRITE, RIGHT_READ));
        assert!(!rights_subset(RIGHT_READ | RIGHT_GRANT, RIGHT_READ));
        assert!(!rights_subset(0, ALL_RIGHTS));
    }

    #[test]
    fn generations_and_handle_tokens_never_wrap_or_reuse() {
        assert_eq!(next_generation(0), Some(1));
        assert_eq!(next_generation(41), Some(42));
        assert_eq!(next_generation(u64::MAX), None);
        assert!(generation_matches(true, 7, 7));
        assert!(!generation_matches(false, 7, 7));
        assert!(!generation_matches(true, 8, 7));
        assert_eq!(next_token(1), Some((1, 2)));
        assert_eq!(
            next_token(i64::MAX as u64),
            Some((i64::MAX as u64, i64::MAX as u64 + 1))
        );
        assert_eq!(next_token(i64::MAX as u64 + 1), None);
        assert_eq!(next_token(0), None);
    }

    #[test]
    fn object_references_destroy_only_after_the_final_release() {
        let one = retain_reference(0).unwrap();
        assert_eq!(one, 1);
        let two = retain_reference(one).unwrap();
        assert_eq!(two, 2);
        assert_eq!(release_reference(two), Some(1));
        assert_eq!(release_reference(1), Some(0));
        assert_eq!(release_reference(0), None);
        assert_eq!(retain_reference(usize::MAX), None);
    }

    #[test]
    fn failed_allocation_rollback_accounts_for_unfreed_frames() {
        assert_eq!(allocation_rollback(10, 7, 7), Some(0));
        assert_eq!(allocation_rollback(10, 7, 5), Some(2));
        assert_eq!(allocation_rollback(10, 10, 0), Some(10));
        assert_eq!(allocation_rollback(10, 11, 0), None);
        assert_eq!(allocation_rollback(10, 7, 8), None);
    }
}
