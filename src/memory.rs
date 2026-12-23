use core::{
    arch::asm,
    ptr::{NonNull, null_mut},
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU64, AtomicUsize, Ordering},
};

use limine::memmap::{Entry, MEMMAP_USABLE};

pub const PAGE_SIZE: u64 = 4096;

const MAX_MEMORY_REGIONS: usize = 256;
const UNINITIALIZED: u8 = 0;
const INITIALIZING: u8 = 1;
const INITIALIZED: u8 = 2;

struct MemoryRegion {
    start: AtomicU64,
    next: AtomicU64,
    end: AtomicU64,
}

#[repr(C)]
struct FreePage {
    next: *mut FreePage,
}

static FREE_PAGE_HEAD: AtomicPtr<FreePage> = AtomicPtr::new(null_mut());
// The last inserted node is a locality hint for monotonically increasing page
// releases (notably process teardown). It is invalidated whenever allocation
// removes a node from the free list.
static FREE_PAGE_RECENT: AtomicPtr<FreePage> = AtomicPtr::new(null_mut());
static FREE_PAGE_LOCK: AtomicBool = AtomicBool::new(false);
static FREE_PAGE_COUNT: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "smp-test-hooks")]
static ALLOCATED_PAGE_COUNT: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "smp-test-hooks")]
static ALLOCATION_FAILURE_AFTER: AtomicUsize = AtomicUsize::new(usize::MAX);
#[cfg(feature = "smp-test-hooks")]
static ALLOCATION_FAILURE_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);

impl MemoryRegion {
    const fn new() -> Self {
        Self {
            start: AtomicU64::new(0),
            next: AtomicU64::new(0),
            end: AtomicU64::new(0),
        }
    }
}

static REGIONS: [MemoryRegion; MAX_MEMORY_REGIONS] =
    [const { MemoryRegion::new() }; MAX_MEMORY_REGIONS];
static REGION_COUNT: AtomicUsize = AtomicUsize::new(0);
static HHDM_OFFSET: AtomicU64 = AtomicU64::new(0);
static USABLE_BYTES: AtomicU64 = AtomicU64::new(0);
static INITIALIZATION_STATE: AtomicU8 = AtomicU8::new(UNINITIALIZED);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InitError {
    AlreadyInitialized,
    TooManyRegions,
    InvalidMemoryRange,
    AddressOverflow,
    NoUsableMemory,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PageFreeError {
    NotInitialized,
    Misaligned,
    OutsideUsableRegion,
    NotAllocated,
    AlreadyFree,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemorySummary {
    pub region_count: usize,
    pub usable_bytes: u64,
}

pub fn initialize(entries: &[&Entry], hhdm_offset: u64) -> Result<MemorySummary, InitError> {
    INITIALIZATION_STATE
        .compare_exchange(
            UNINITIALIZED,
            INITIALIZING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .map_err(|_| InitError::AlreadyInitialized)?;

    let result = initialize_inner(entries, hhdm_offset);

    INITIALIZATION_STATE.store(
        if result.is_ok() {
            INITIALIZED
        } else {
            UNINITIALIZED
        },
        Ordering::Release,
    );

    result
}

fn initialize_inner(entries: &[&Entry], hhdm_offset: u64) -> Result<MemorySummary, InitError> {
    let mut region_count = 0usize;
    let mut usable_bytes = 0u64;

    for entry in entries {
        if entry.type_ != MEMMAP_USABLE || entry.length == 0 {
            continue;
        }

        let raw_end = entry
            .base
            .checked_add(entry.length)
            .ok_or(InitError::InvalidMemoryRange)?;

        // Keep the null page unavailable and never return partial pages.
        let minimum_start = entry.base.max(PAGE_SIZE);
        let aligned_start = minimum_start
            .checked_add(PAGE_SIZE - 1)
            .ok_or(InitError::AddressOverflow)?
            & !(PAGE_SIZE - 1);
        let aligned_end = raw_end & !(PAGE_SIZE - 1);

        if aligned_start >= aligned_end {
            continue;
        }

        if region_count == MAX_MEMORY_REGIONS {
            return Err(InitError::TooManyRegions);
        }

        let region_bytes = aligned_end - aligned_start;
        usable_bytes = usable_bytes
            .checked_add(region_bytes)
            .ok_or(InitError::AddressOverflow)?;

        REGIONS[region_count]
            .start
            .store(aligned_start, Ordering::Relaxed);
        REGIONS[region_count]
            .next
            .store(aligned_start, Ordering::Relaxed);
        REGIONS[region_count]
            .end
            .store(aligned_end, Ordering::Relaxed);

        region_count += 1;
    }

    if region_count == 0 {
        return Err(InitError::NoUsableMemory);
    }

    HHDM_OFFSET.store(hhdm_offset, Ordering::Relaxed);
    FREE_PAGE_HEAD.store(null_mut(), Ordering::Relaxed);
    FREE_PAGE_COUNT.store(0, Ordering::Relaxed);
    #[cfg(feature = "smp-test-hooks")]
    ALLOCATED_PAGE_COUNT.store(0, Ordering::Relaxed);
    USABLE_BYTES.store(usable_bytes, Ordering::Relaxed);
    REGION_COUNT.store(region_count, Ordering::Release);

    Ok(MemorySummary {
        region_count,
        usable_bytes,
    })
}

struct FreePageLockGuard {
    restore_interrupts: bool,
}

fn lock_free_pages() -> FreePageLockGuard {
    let flags: u64;
    unsafe {
        asm!(
            "pushfq",
            "pop {}",
            out(reg) flags,
            options(preserves_flags),
        );
        asm!("cli", options(nomem, nostack));
    }

    while FREE_PAGE_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }

    FreePageLockGuard {
        restore_interrupts: flags & (1 << 9) != 0,
    }
}

impl Drop for FreePageLockGuard {
    fn drop(&mut self) {
        FREE_PAGE_LOCK.store(false, Ordering::Release);
        if self.restore_interrupts {
            unsafe {
                asm!("sti", options(nomem, nostack));
            }
        }
    }
}

/// Inserts a reclaimed frame into the address-ordered free list.
///
/// `recent` is only a locality hint. Sequential releases of adjacent frames can
/// be linked directly after the previous insertion instead of rescanning every
/// earlier free frame. Any allocator removal invalidates the hint.
unsafe fn insert_free_page(
    head: &mut *mut FreePage,
    recent: &mut *mut FreePage,
    node: *mut FreePage,
) -> Result<bool, PageFreeError> {
    let node_address = node as usize;
    let recent_node = *recent;

    if !recent_node.is_null() {
        let recent_address = recent_node as usize;
        if recent_node == node {
            return Err(PageFreeError::AlreadyFree);
        }

        if recent_address.checked_add(PAGE_SIZE as usize) == Some(node_address) {
            let next = unsafe { (*recent_node).next };
            if next == node {
                return Err(PageFreeError::AlreadyFree);
            }
            if next.is_null() || (next as usize) > node_address {
                unsafe {
                    (*node).next = next;
                    (*recent_node).next = node;
                }
                *recent = node;
                return Ok(true);
            }
        }
    }

    let mut previous: *mut FreePage = null_mut();
    let mut current = *head;
    while !current.is_null() && (current as usize) < node_address {
        previous = current;
        current = unsafe { (*current).next };
    }

    if current == node {
        return Err(PageFreeError::AlreadyFree);
    }

    unsafe {
        (*node).next = current;
        if previous.is_null() {
            *head = node;
        } else {
            (*previous).next = node;
        }
    }
    *recent = node;
    Ok(false)
}

fn take_reclaimed_pages_below(
    page_count: usize,
    max_physical_exclusive: u64,
) -> Option<NonNull<u8>> {
    if page_count == 0 {
        return None;
    }

    let byte_count = page_count.checked_mul(PAGE_SIZE as usize)?;
    let hhdm_offset = HHDM_OFFSET.load(Ordering::Acquire);
    let pages = {
        let _guard = lock_free_pages();
        let mut previous: *mut FreePage = null_mut();
        let mut current = FREE_PAGE_HEAD.load(Ordering::Acquire);
        let mut run_start: *mut FreePage = null_mut();
        let mut run_previous: *mut FreePage = null_mut();
        let mut run_length = 0usize;
        let mut expected_next_address = None;
        let mut result = None;

        while !current.is_null() {
            let address = current as usize;
            let physical_address = (address as u64).checked_sub(hhdm_offset);
            let within_limit = physical_address
                .and_then(|physical| physical.checked_add(PAGE_SIZE))
                .is_some_and(|end| end <= max_physical_exclusive);

            if !within_limit {
                run_length = 0;
            } else if expected_next_address == Some(address) {
                run_length += 1;
            } else {
                run_start = current;
                run_previous = previous;
                run_length = 1;
            }

            if run_length == page_count {
                let next = unsafe { (*current).next };
                if run_previous.is_null() {
                    FREE_PAGE_HEAD.store(next, Ordering::Release);
                } else {
                    unsafe {
                        (*run_previous).next = next;
                    }
                }
                // The cached insertion node may have been part of the removed
                // run. Clear it while the free-list lock is still held.
                FREE_PAGE_RECENT.store(null_mut(), Ordering::Relaxed);
                FREE_PAGE_COUNT.fetch_sub(page_count, Ordering::Relaxed);
                result = NonNull::new(run_start.cast::<u8>());
                break;
            }

            expected_next_address = if within_limit {
                address.checked_add(PAGE_SIZE as usize)
            } else {
                None
            };
            previous = current;
            current = unsafe { (*current).next };
        }

        result
    }?;

    // Clear memory after releasing the free-list lock.
    unsafe {
        pages.as_ptr().write_bytes(0, byte_count);
    }

    Some(pages)
}

#[cfg(feature = "smp-test-hooks")]
#[inline(always)]
fn should_fail_allocation_for_test() -> bool {
    let owner_cpu = ALLOCATION_FAILURE_CPU.load(Ordering::Acquire);
    let current_cpu = crate::smp::current_cpu_index().unwrap_or(usize::MAX);
    if owner_cpu != usize::MAX && owner_cpu != current_cpu {
        return false;
    }

    let mut remaining = ALLOCATION_FAILURE_AFTER.load(Ordering::Acquire);
    loop {
        if remaining == usize::MAX {
            return false;
        }
        let next = if remaining == 0 {
            usize::MAX
        } else {
            remaining - 1
        };
        match ALLOCATION_FAILURE_AFTER.compare_exchange_weak(
            remaining,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return remaining == 0,
            Err(observed) => remaining = observed,
        }
    }
}

#[cfg(not(feature = "smp-test-hooks"))]
#[inline(always)]
fn should_fail_allocation_for_test() -> bool {
    false
}

/// Returns a zero-filled run of physically contiguous pages below an exclusive
/// physical-address limit. This is used for legacy DMA interfaces with a
/// 32-bit queue address. Reclaimed frames above the limit are left untouched.
pub fn allocate_zeroed_pages_below(
    page_count: usize,
    max_physical_exclusive: u64,
) -> Option<NonNull<u8>> {
    if INITIALIZATION_STATE.load(Ordering::Acquire) != INITIALIZED
        || page_count == 0
        || max_physical_exclusive == 0
        || should_fail_allocation_for_test()
    {
        return None;
    }

    let page_count_u64 = u64::try_from(page_count).ok()?;
    let byte_count = PAGE_SIZE.checked_mul(page_count_u64)?;
    let byte_count_usize = usize::try_from(byte_count).ok()?;

    if let Some(pages) = take_reclaimed_pages_below(page_count, max_physical_exclusive) {
        #[cfg(feature = "smp-test-hooks")]
        ALLOCATED_PAGE_COUNT.fetch_add(page_count, Ordering::AcqRel);
        return Some(pages);
    }

    let region_count = REGION_COUNT.load(Ordering::Acquire);
    let hhdm_offset = HHDM_OFFSET.load(Ordering::Relaxed);

    for region in REGIONS.iter().take(region_count) {
        let end = region
            .end
            .load(Ordering::Relaxed)
            .min(max_physical_exclusive);
        let mut current = region.next.load(Ordering::Relaxed);

        loop {
            let Some(next) = current.checked_add(byte_count) else {
                break;
            };
            if next > end {
                break;
            }

            let Some(virtual_address) = hhdm_offset.checked_add(current) else {
                break;
            };
            let Some(pointer) = NonNull::new(virtual_address as *mut u8) else {
                break;
            };

            match region.next.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    // Limine maps usable regions into the HHDM; reserved regions remain unavailable to the allocator.
                    unsafe {
                        pointer.as_ptr().write_bytes(0, byte_count_usize);
                    }
                    #[cfg(feature = "smp-test-hooks")]
                    ALLOCATED_PAGE_COUNT.fetch_add(page_count, Ordering::AcqRel);
                    return Some(pointer);
                }
                Err(observed) => current = observed,
            }
        }
    }

    None
}

/// Returns a zero-filled run of physically contiguous 4 KiB pages through HHDM.
pub fn allocate_zeroed_pages(page_count: usize) -> Option<NonNull<u8>> {
    allocate_zeroed_pages_below(page_count, u64::MAX)
}

/// Returns one zero-filled 4 KiB page through the bootloader-provided HHDM.
pub fn allocate_zeroed_page() -> Option<NonNull<u8>> {
    allocate_zeroed_pages(1)
}

/// Returns a page frame to the physical allocator.
///
/// # Safety
///
/// The caller must own the complete page frame, must have removed every
/// mapping that could still access it, and must not use the frame again until
/// it is returned by a later `allocate_zeroed_pages` call. The frame must not
/// already have been freed. This routine validates its HHDM address, usable
/// region, allocation cursor, alignment, and current free-list membership.
pub unsafe fn free_page(page: NonNull<u8>) -> Result<(), PageFreeError> {
    if INITIALIZATION_STATE.load(Ordering::Acquire) != INITIALIZED {
        return Err(PageFreeError::NotInitialized);
    }

    let virtual_address = page.as_ptr() as u64;
    if virtual_address & (PAGE_SIZE - 1) != 0 {
        return Err(PageFreeError::Misaligned);
    }

    let hhdm_offset = HHDM_OFFSET.load(Ordering::Acquire);
    let physical_address = virtual_address
        .checked_sub(hhdm_offset)
        .ok_or(PageFreeError::OutsideUsableRegion)?;
    if physical_address & (PAGE_SIZE - 1) != 0 {
        return Err(PageFreeError::Misaligned);
    }

    let page_end = physical_address
        .checked_add(PAGE_SIZE)
        .ok_or(PageFreeError::OutsideUsableRegion)?;
    let region_count = REGION_COUNT.load(Ordering::Acquire);
    let mut belongs_to_allocated_region = false;

    for region in REGIONS.iter().take(region_count) {
        let start = region.start.load(Ordering::Acquire);
        let end = region.end.load(Ordering::Acquire);
        let next = region.next.load(Ordering::Acquire);

        if physical_address >= start && page_end <= end {
            if physical_address >= next {
                return Err(PageFreeError::NotAllocated);
            }

            belongs_to_allocated_region = true;
            break;
        }
    }

    if !belongs_to_allocated_region {
        return Err(PageFreeError::OutsideUsableRegion);
    }

    let _guard = lock_free_pages();
    let node = page.as_ptr().cast::<FreePage>();
    let mut head = FREE_PAGE_HEAD.load(Ordering::Acquire);
    let mut recent = FREE_PAGE_RECENT.load(Ordering::Relaxed);
    unsafe {
        insert_free_page(&mut head, &mut recent, node)?;
    }
    FREE_PAGE_HEAD.store(head, Ordering::Release);
    FREE_PAGE_RECENT.store(recent, Ordering::Relaxed);
    FREE_PAGE_COUNT.fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "smp-test-hooks")]
    ALLOCATED_PAGE_COUNT.fetch_sub(1, Ordering::AcqRel);

    Ok(())
}

/// Number of page frames currently available in the address-ordered free list.
pub fn reclaimed_page_count() -> usize {
    FREE_PAGE_COUNT.load(Ordering::Acquire)
}

/// Test-only query used to prove that a quarantined frame is not allocator-visible.
#[cfg(feature = "smp-test-hooks")]
pub fn page_is_reclaimed_for_test(address: usize) -> bool {
    if address == 0 || address & (PAGE_SIZE as usize - 1) != 0 {
        return false;
    }

    let _guard = lock_free_pages();
    let mut current = FREE_PAGE_HEAD.load(Ordering::Acquire);
    let mut remaining = FREE_PAGE_COUNT.load(Ordering::Acquire);
    while !current.is_null() && remaining != 0 {
        if current as usize == address {
            return true;
        }
        current = unsafe { (*current).next };
        remaining -= 1;
    }
    // A count/list mismatch or cycle is an allocator-integrity failure; fail closed.
    !current.is_null() || remaining != 0
}

/// Returns the HHDM offset supplied by the bootloader after memory init.
pub fn hhdm_offset() -> u64 {
    HHDM_OFFSET.load(Ordering::Acquire)
}

pub fn usable_bytes() -> u64 {
    USABLE_BYTES.load(Ordering::Acquire)
}

/// Number of page frames currently owned by kernel subsystems.
#[cfg(feature = "smp-test-hooks")]
pub fn allocated_page_count() -> usize {
    ALLOCATED_PAGE_COUNT.load(Ordering::Acquire)
}

#[cfg(feature = "smp-test-hooks")]
pub fn set_allocation_failure_after_for_test(successful_allocations: usize) {
    let owner_cpu = crate::smp::current_cpu_index().unwrap_or(usize::MAX);
    ALLOCATION_FAILURE_CPU.store(owner_cpu, Ordering::Release);
    ALLOCATION_FAILURE_AFTER.store(successful_allocations, Ordering::Release);
}

/// Exercises partial owner-range setup against the real physical allocator.
/// The second phase deliberately fails rollback and verifies that the frame
/// remains charged until the test explicitly releases its retained owner.
#[cfg(feature = "smp-test-hooks")]
pub fn allocation_failure_self_test() -> bool {
    use crate::user_mapping::{MapFailure, MapOperation, map_transaction};

    let baseline = allocated_page_count();
    let mut owners = [None, None];

    set_allocation_failure_after_for_test(1);
    let rollback = map_transaction(
        &mut owners,
        0,
        2,
        || allocate_zeroed_page().ok_or(()),
        |operation, _, _| match operation {
            MapOperation::Map | MapOperation::Unmap => Ok(()),
        },
        |page| unsafe { free_page(page) }.map_err(|_| page),
    );
    set_allocation_failure_after_for_test(usize::MAX);

    let Ok(rollback) = rollback else {
        return false;
    };
    if rollback.failure != Some(MapFailure::Allocation(()))
        || rollback.allocated_pages != 1
        || rollback.mapped_pages != 1
        || rollback.released_pages != 1
        || rollback.retained_pages != 0
        || rollback.quarantined
        || owners.iter().any(Option::is_some)
        || allocated_page_count() != baseline
    {
        return false;
    }

    set_allocation_failure_after_for_test(1);
    let quarantine = map_transaction(
        &mut owners,
        0,
        2,
        || allocate_zeroed_page().ok_or(()),
        |operation, _, _| match operation {
            MapOperation::Map => Ok(()),
            MapOperation::Unmap => Err(()),
        },
        |page| unsafe { free_page(page) }.map_err(|_| page),
    );
    set_allocation_failure_after_for_test(usize::MAX);

    let Ok(quarantine) = quarantine else {
        return false;
    };
    if quarantine.failure != Some(MapFailure::Allocation(()))
        || quarantine.retained_pages != 1
        || quarantine.released_pages != 0
        || !quarantine.quarantined
        || owners[0].is_none_or(|page| page_is_reclaimed_for_test(page.as_ptr() as usize))
        || allocated_page_count() != baseline + 1
    {
        return false;
    }

    let Some(retained) = owners[0].take() else {
        return false;
    };
    let released = unsafe { free_page(retained).is_ok() };
    released && allocated_page_count() == baseline
}

pub fn region_count() -> usize {
    REGION_COUNT.load(Ordering::Acquire)
}


#[cfg(test)]
mod free_page_list_tests {
    use super::*;

    #[repr(C, align(4096))]
    struct TestPage {
        node: FreePage,
    }

    fn pages<const N: usize>() -> [TestPage; N] {
        core::array::from_fn(|_| TestPage {
            node: FreePage { next: null_mut() },
        })
    }

    #[test]
    fn contiguous_releases_use_recent_cursor_and_preserve_order() {
        const COUNT: usize = 32;
        let mut storage = pages::<COUNT>();
        let mut head = null_mut();
        let mut recent = null_mut();

        for index in 0..COUNT {
            let fast_path = unsafe {
                insert_free_page(
                    &mut head,
                    &mut recent,
                    &mut storage[index].node,
                )
            }
            .expect("unique frame insertion must succeed");
            assert_eq!(fast_path, index != 0);
        }

        let mut current = head;
        for page in &mut storage {
            assert_eq!(current, &mut page.node as *mut FreePage);
            current = unsafe { (*current).next };
        }
        assert!(current.is_null());
    }

    #[test]
    fn out_of_order_releases_remain_sorted_and_duplicates_are_rejected() {
        let mut storage = pages::<4>();
        let mut head = null_mut();
        let mut recent = null_mut();

        for index in [2usize, 0, 1, 3] {
            unsafe {
                insert_free_page(
                    &mut head,
                    &mut recent,
                    &mut storage[index].node,
                )
            }
            .expect("unique frame insertion must succeed");
        }

        let mut current = head;
        for page in &mut storage {
            assert_eq!(current, &mut page.node as *mut FreePage);
            current = unsafe { (*current).next };
        }
        assert!(current.is_null());

        let duplicate = unsafe {
            insert_free_page(
                &mut head,
                &mut recent,
                &mut storage[1].node,
            )
        };
        assert_eq!(duplicate, Err(PageFreeError::AlreadyFree));
    }
}
