use core::{
    arch::asm,
    ptr::{null_mut, NonNull},
    sync::atomic::{
        AtomicBool, AtomicPtr, AtomicU64, AtomicU8, AtomicUsize, Ordering,
    },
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
static FREE_PAGE_LOCK: AtomicBool = AtomicBool::new(false);
static FREE_PAGE_COUNT: AtomicUsize = AtomicUsize::new(0);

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

pub fn initialize(
    entries: &[&Entry],
    hhdm_offset: u64,
) -> Result<MemorySummary, InitError> {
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

fn initialize_inner(
    entries: &[&Entry],
    hhdm_offset: u64,
) -> Result<MemorySummary, InitError> {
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

fn take_reclaimed_page() -> Option<NonNull<u8>> {
    let _guard = lock_free_pages();
    let head = FREE_PAGE_HEAD.load(Ordering::Acquire);
    if head.is_null() {
        return None;
    }

    let next = unsafe { (*head).next };
    FREE_PAGE_HEAD.store(next, Ordering::Release);
    FREE_PAGE_COUNT.fetch_sub(1, Ordering::Relaxed);

    let page = head.cast::<u8>();
    unsafe {
        page.write_bytes(0, PAGE_SIZE as usize);
    }

    NonNull::new(page)
}

/// Returns one zero-filled 4 KiB page through the bootloader-provided HHDM.
///
/// Reclaimed frames are preferred; fresh frames are allocated from the
/// per-region atomic bump cursors when the free-page stack is empty.
pub fn allocate_zeroed_page() -> Option<NonNull<u8>> {
    if INITIALIZATION_STATE.load(Ordering::Acquire) != INITIALIZED {
        return None;
    }

    if let Some(page) = take_reclaimed_page() {
        return Some(page);
    }

    let region_count = REGION_COUNT.load(Ordering::Acquire);
    let hhdm_offset = HHDM_OFFSET.load(Ordering::Relaxed);

    for region in REGIONS.iter().take(region_count) {
        let end = region.end.load(Ordering::Relaxed);
        let mut current = region.next.load(Ordering::Relaxed);

        loop {
            let next = current.checked_add(PAGE_SIZE)?;
            if next > end {
                break;
            }

            let virtual_address = hhdm_offset.checked_add(current)?;
            let pointer = NonNull::new(virtual_address as *mut u8)?;

            match region.next.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    // Limine maps usable regions into the HHDM for base revision 3.
                    unsafe {
                        pointer
                            .as_ptr()
                            .write_bytes(0, PAGE_SIZE as usize);
                    }
                    return Some(pointer);
                }
                Err(observed) => current = observed,
            }
        }
    }

    None
}

/// Returns a page frame to the physical allocator.
///
/// # Safety
///
/// The caller must own the complete page frame, must have removed every
/// mapping that could still access it, and must not use the frame again until
/// it is returned by a later `allocate_zeroed_page` call. The frame must not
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
    let mut current = FREE_PAGE_HEAD.load(Ordering::Acquire);
    while !current.is_null() {
        if current == page.as_ptr().cast::<FreePage>() {
            return Err(PageFreeError::AlreadyFree);
        }
        current = unsafe { (*current).next };
    }

    let node = page.as_ptr().cast::<FreePage>();
    unsafe {
        node.write(FreePage {
            next: FREE_PAGE_HEAD.load(Ordering::Relaxed),
        });
    }
    FREE_PAGE_HEAD.store(node, Ordering::Release);
    FREE_PAGE_COUNT.fetch_add(1, Ordering::Relaxed);

    Ok(())
}

/// Number of page frames currently available in the reclaimed-page stack.
pub fn reclaimed_page_count() -> usize {
    FREE_PAGE_COUNT.load(Ordering::Acquire)
}

/// Returns the HHDM offset supplied by the bootloader after memory init.
pub fn hhdm_offset() -> u64 {
    HHDM_OFFSET.load(Ordering::Acquire)
}


pub fn usable_bytes() -> u64 {
    USABLE_BYTES.load(Ordering::Acquire)
}

pub fn region_count() -> usize {
    REGION_COUNT.load(Ordering::Acquire)
}
