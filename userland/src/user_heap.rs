//! Allocation-free in-band free-list allocator core.
use core::{
    alloc::Layout,
    mem::{align_of, size_of},
    ptr::{NonNull, null_mut},
};

pub const PAGE_SIZE: usize = 4096;
pub const MAX_ALIGNMENT: usize = PAGE_SIZE;
pub const MIN_GROWTH_PAGES: usize = 4;
const MIN_FREE_BLOCK: usize = size_of::<FreeBlock>();
const HEADER_SIZE: usize = size_of::<AllocationHeader>();

#[repr(C)]
struct FreeBlock {
    size: usize,
    next: *mut FreeBlock,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AllocationHeader {
    block_start: usize,
    block_size: usize,
}

pub struct FreeList {
    free_head: *mut FreeBlock,
}

impl FreeList {
    pub const fn new() -> Self {
        Self {
            free_head: null_mut(),
        }
    }

    /// Adds a fresh, exclusively owned, writable region.
    ///
    /// # Safety
    /// The region must remain mapped and writable, must not overlap any
    /// existing region, and must not contain live allocations or metadata.
    pub unsafe fn add_region(&mut self, start: *mut u8, size: usize) -> bool {
        if start.is_null()
            || size < MIN_FREE_BLOCK
            || start as usize & (align_of::<FreeBlock>() - 1) != 0
            || size & (align_of::<FreeBlock>() - 1) != 0
            || (start as usize).checked_add(size).is_none()
        {
            return false;
        }
        unsafe { self.insert_free_block(start, size) };
        true
    }

    unsafe fn insert_free_block(&mut self, start: *mut u8, size: usize) {
        let address = start as usize;
        let mut previous: *mut FreeBlock = null_mut();
        let mut current = self.free_head;

        while !current.is_null() && (current as usize) < address {
            previous = current;
            current = unsafe { (*current).next };
        }

        let new_block = start.cast::<FreeBlock>();
        unsafe {
            new_block.write(FreeBlock {
                size,
                next: current,
            });
            if previous.is_null() {
                self.free_head = new_block;
            } else {
                (*previous).next = new_block;
            }
        }

        if !current.is_null() && address.checked_add(size) == Some(current as usize) {
            unsafe {
                (*new_block).size += (*current).size;
                (*new_block).next = (*current).next;
            }
        }

        if !previous.is_null()
            && (previous as usize).checked_add(unsafe { (*previous).size }) == Some(address)
        {
            unsafe {
                (*previous).size += (*new_block).size;
                (*previous).next = (*new_block).next;
            }
        }
    }

    /// Allocates a block from existing regions using first-fit placement.
    ///
    /// # Safety
    /// All registered regions must remain valid and exclusively owned.
    pub unsafe fn allocate(&mut self, layout: Layout) -> *mut u8 {
        if layout.align() > MAX_ALIGNMENT {
            return null_mut();
        }

        let requested_size = layout.size().max(1);
        let requested_align = layout.align().max(align_of::<AllocationHeader>());
        let mut previous: *mut FreeBlock = null_mut();
        let mut current = self.free_head;

        while !current.is_null() {
            let block_start = current as usize;
            let block_size = unsafe { (*current).size };
            let Some(block_end) = block_start.checked_add(block_size) else {
                return null_mut();
            };
            let Some(minimum_payload) = block_start.checked_add(HEADER_SIZE) else {
                return null_mut();
            };
            let Some(payload_start) = align_up(minimum_payload, requested_align) else {
                return null_mut();
            };
            let header_start = payload_start - HEADER_SIZE;
            let Some(payload_end) = payload_start.checked_add(requested_size) else {
                return null_mut();
            };
            let Some(aligned_end) = align_up(payload_end, align_of::<FreeBlock>()) else {
                return null_mut();
            };

            if aligned_end <= block_end {
                let prefix_size = header_start - block_start;
                let allocation_start = if prefix_size >= MIN_FREE_BLOCK {
                    header_start
                } else {
                    block_start
                };
                let suffix_size = block_end - aligned_end;
                let allocation_end = if suffix_size >= MIN_FREE_BLOCK {
                    aligned_end
                } else {
                    block_end
                };
                let allocation_size = allocation_end - allocation_start;
                let next = unsafe { (*current).next };

                if previous.is_null() {
                    self.free_head = next;
                } else {
                    unsafe {
                        (*previous).next = next;
                    }
                }

                if prefix_size >= MIN_FREE_BLOCK {
                    unsafe {
                        self.insert_free_block(block_start as *mut u8, prefix_size);
                    }
                }
                if suffix_size >= MIN_FREE_BLOCK {
                    unsafe {
                        self.insert_free_block(aligned_end as *mut u8, suffix_size);
                    }
                }

                unsafe {
                    (header_start as *mut AllocationHeader).write(AllocationHeader {
                        block_start: allocation_start,
                        block_size: allocation_size,
                    });
                }
                return payload_start as *mut u8;
            }

            previous = current;
            current = unsafe { (*current).next };
        }

        null_mut()
    }

    /// Returns a previously allocated block to the free list.
    ///
    /// # Safety
    /// The supplied pointer must be a live allocation returned by this FreeList
    /// and must not have been deallocated already.
    pub unsafe fn deallocate(&mut self, pointer: *mut u8) {
        if pointer.is_null() {
            return;
        }
        let header = unsafe { pointer.sub(HEADER_SIZE).cast::<AllocationHeader>().read() };
        if header.block_size >= MIN_FREE_BLOCK {
            unsafe {
                self.insert_free_block(header.block_start as *mut u8, header.block_size);
            }
        }
    }

    /// Allocates from existing blocks, requesting a fresh region only on a miss.
    ///
    /// # Safety
    /// Existing regions must remain valid. The growth provider must return a
    /// fresh, exclusively owned, writable region of at least the requested size.
    pub unsafe fn allocate_with_growth<F>(&mut self, layout: Layout, mut grow: F) -> *mut u8
    where
        F: FnMut(usize) -> Option<(NonNull<u8>, usize)>,
    {
        let pointer = unsafe { self.allocate(layout) };
        if !pointer.is_null() {
            return pointer;
        }
        if layout.align() > MAX_ALIGNMENT {
            return null_mut();
        }

        let Some(required_bytes) = layout
            .size()
            .max(1)
            .checked_add(layout.align().saturating_sub(1))
            .and_then(|size| size.checked_add(HEADER_SIZE + MIN_FREE_BLOCK))
        else {
            return null_mut();
        };
        let Some(rounded_bytes) = required_bytes.checked_add(PAGE_SIZE - 1) else {
            return null_mut();
        };
        let pages = (rounded_bytes / PAGE_SIZE).max(MIN_GROWTH_PAGES);
        let Some((base, size)) = grow(pages) else {
            return null_mut();
        };
        let Some(minimum_size) = pages.checked_mul(PAGE_SIZE) else {
            return null_mut();
        };
        if size < minimum_size || !unsafe { self.add_region(base.as_ptr(), size) } {
            return null_mut();
        }
        unsafe { self.allocate(layout) }
    }
}

fn align_up(value: usize, alignment: usize) -> Option<usize> {
    debug_assert!(alignment.is_power_of_two());
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
}
