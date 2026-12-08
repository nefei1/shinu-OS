use core::{
    ptr::NonNull,
    sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering},
};

use limine::memmap::{Entry, MEMMAP_USABLE};

pub const PAGE_SIZE: u64 = 4096;

const MAX_MEMORY_REGIONS: usize = 256;
const UNINITIALIZED: u8 = 0;
const INITIALIZING: u8 = 1;
const INITIALIZED: u8 = 2;

struct MemoryRegion {
    next: AtomicU64,
    end: AtomicU64,
}

impl MemoryRegion {
    const fn new() -> Self {
        Self {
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
    USABLE_BYTES.store(usable_bytes, Ordering::Relaxed);
    REGION_COUNT.store(region_count, Ordering::Release);

    Ok(MemorySummary {
        region_count,
        usable_bytes,
    })
}

/// Returns one zero-filled 4 KiB page through the bootloader-provided HHDM.
///
/// This early allocator is monotonic: allocated pages are not yet returned to
/// the pool. A reclaiming allocator will replace it once page ownership and
/// virtual-memory lifetimes are implemented.
pub fn allocate_zeroed_page() -> Option<NonNull<u8>> {
    if INITIALIZATION_STATE.load(Ordering::Acquire) != INITIALIZED {
        return None;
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

pub fn usable_bytes() -> u64 {
    USABLE_BYTES.load(Ordering::Acquire)
}

pub fn region_count() -> usize {
    REGION_COUNT.load(Ordering::Acquire)
}


/// Returns the HHDM offset supplied by the bootloader after memory init.
pub fn hhdm_offset() -> u64 {
    HHDM_OFFSET.load(Ordering::Acquire)
}
