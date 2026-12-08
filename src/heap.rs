use core::{
    alloc::{GlobalAlloc, Layout},
    arch::asm,
    cell::UnsafeCell,
    hint::spin_loop,
    mem::{align_of, size_of},
    ptr::{null_mut, NonNull},
    sync::atomic::{AtomicBool, Ordering, compiler_fence},
};

use crate::memory::{self, PAGE_SIZE};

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

struct HeapState {
    free_head: *mut FreeBlock,
    free_bytes: usize,
    pages_allocated: usize,
    pages_reclaimed: usize,
    initialized: bool,
}

unsafe impl Send for HeapState {}

impl HeapState {
    const fn new() -> Self {
        Self {
            free_head: null_mut(),
            free_bytes: 0,
            pages_allocated: 0,
            pages_reclaimed: 0,
            initialized: false,
        }
    }

    fn grow_pages(&mut self, page_count: usize) -> bool {
        let Some(size) = page_count.checked_mul(PAGE_SIZE as usize) else {
            return false;
        };
        let Some(pages) = memory::allocate_zeroed_pages(page_count) else {
            return false;
        };

        // The physical allocator guarantees a page-aligned contiguous range.
        unsafe {
            self.insert_free_block(pages.as_ptr(), size);
        }
        self.pages_allocated = self.pages_allocated.saturating_add(page_count);
        true
    }

    fn grow_page(&mut self) -> bool {
        self.grow_pages(1)
    }

    /// Inserts a range in address order and merges adjacent free neighbours.
    /// The caller must hold the heap lock.
    unsafe fn insert_free_block(&mut self, start: *mut u8, size: usize) {
        if size < MIN_FREE_BLOCK
            || start as usize & (align_of::<FreeBlock>() - 1) != 0
            || size & (align_of::<FreeBlock>() - 1) != 0
        {
            return;
        }

        let address = start as usize;
        let mut previous: *mut FreeBlock = null_mut();
        let mut current = self.free_head;

        while !current.is_null() && (current as usize) < address {
            previous = current;
            current = unsafe { (*current).next };
        }

        let new_block = start.cast::<FreeBlock>();
        unsafe {
            new_block.write(FreeBlock { size, next: current });
            if previous.is_null() {
                self.free_head = new_block;
            } else {
                (*previous).next = new_block;
            }
        }

        self.free_bytes = self.free_bytes.saturating_add(size);

        let new_end = address.saturating_add(unsafe { (*new_block).size });
        if !current.is_null() && new_end == current as usize {
            unsafe {
                (*new_block).size = (*new_block).size.saturating_add((*current).size);
                (*new_block).next = (*current).next;
            }
        }

        if !previous.is_null() {
            let previous_end = (previous as usize).saturating_add(unsafe { (*previous).size });
            if previous_end == new_block as usize {
                unsafe {
                    (*previous).size = (*previous).size.saturating_add((*new_block).size);
                    (*previous).next = (*new_block).next;
                }
            }
        }
    }

    /// Returns completely free page-sized ranges to the physical allocator.
    ///
    /// Free-list fragments at the edges are retained. The caller must hold
    /// the heap lock, and no allocation may still refer to a reclaimed page.
    fn reclaim_empty_pages(&mut self) {
        let page_size = PAGE_SIZE as usize;
        let mut previous: *mut FreeBlock = null_mut();
        let mut current = self.free_head;

        while !current.is_null() {
            let block_start = current as usize;
            let block_size = unsafe { (*current).size };
            let Some(block_end) = block_start.checked_add(block_size) else {
                return;
            };
            let Some(reclaim_start) = align_up(block_start, page_size) else {
                return;
            };
            let reclaim_end = block_end & !(page_size - 1);

            if reclaim_start >= reclaim_end {
                previous = current;
                current = unsafe { (*current).next };
                continue;
            }

            let prefix_size = reclaim_start - block_start;
            let suffix_size = block_end - reclaim_end;

            // A fragment smaller than a FreeBlock header cannot be retained.
            // Keep the original range intact rather than silently losing it.
            if (prefix_size != 0 && prefix_size < MIN_FREE_BLOCK)
                || (suffix_size != 0 && suffix_size < MIN_FREE_BLOCK)
            {
                previous = current;
                current = unsafe { (*current).next };
                continue;
            }

            let next = unsafe { (*current).next };
            if previous.is_null() {
                self.free_head = next;
            } else {
                unsafe {
                    (*previous).next = next;
                }
            }
            self.free_bytes = self.free_bytes.saturating_sub(block_size);

            if prefix_size >= MIN_FREE_BLOCK {
                unsafe {
                    self.insert_free_block(block_start as *mut u8, prefix_size);
                }
            }
            if suffix_size >= MIN_FREE_BLOCK {
                unsafe {
                    self.insert_free_block(reclaim_end as *mut u8, suffix_size);
                }
            }

            let mut page_address = reclaim_start;
            while page_address < reclaim_end {
                let page_pointer = page_address as *mut u8;
                let Some(page) = NonNull::new(page_pointer) else {
                    return;
                };

                match unsafe { memory::free_page(page) } {
                    Ok(()) => {
                        self.pages_allocated = self.pages_allocated.saturating_sub(1);
                        self.pages_reclaimed = self.pages_reclaimed.saturating_add(1);
                    }
                    Err(memory::PageFreeError::AlreadyFree) => {
                        panic!("kernel heap attempted to release an already-free page");
                    }
                    Err(_) => unsafe {
                        // Retain a frame if the physical allocator rejects it.
                        self.insert_free_block(page_pointer, page_size);
                    },
                }

                page_address += page_size;
            }

            // Re-insertion of rejected frames may have merged list nodes, so
            // resume after the original address range rather than using stale
            // pointers into the free list.
            previous = null_mut();
            current = self.free_head;
            while !current.is_null() && (current as usize) < block_end {
                previous = current;
                current = unsafe { (*current).next };
            }
        }
    }

    fn allocate_from_free_list(&mut self, layout: Layout) -> *mut u8 {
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

                // The original free block is removed in full. Any retained
                // prefix/suffix fragments are added back by insert_free_block.
                self.free_bytes = self.free_bytes.saturating_sub(block_size);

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

    fn allocate(&mut self, layout: Layout) -> *mut u8 {
        if !self.initialized {
            return null_mut();
        }

        if let Some(pointer) = self.try_allocate(layout) {
            return pointer;
        }

        let Some(required_bytes) = layout
            .size()
            .max(1)
            .checked_add(layout.align().saturating_sub(1))
            .and_then(|size| size.checked_add(HEADER_SIZE + MIN_FREE_BLOCK))
        else {
            return null_mut();
        };
        let Some(rounded_bytes) = required_bytes.checked_add(PAGE_SIZE as usize - 1) else {
            return null_mut();
        };
        let required_pages = rounded_bytes / PAGE_SIZE as usize;

        if !self.grow_pages(required_pages) {
            return null_mut();
        }

        self.try_allocate(layout).unwrap_or(null_mut())
    }

    fn try_allocate(&mut self, layout: Layout) -> Option<*mut u8> {
        let pointer = self.allocate_from_free_list(layout);
        (!pointer.is_null()).then_some(pointer)
    }

    unsafe fn deallocate(&mut self, pointer: *mut u8) {
        if pointer.is_null() {
            return;
        }

        let header = unsafe {
            pointer
                .sub(HEADER_SIZE)
                .cast::<AllocationHeader>()
                .read()
        };

        if header.block_start != 0 && header.block_size >= MIN_FREE_BLOCK {
            unsafe {
                self.insert_free_block(
                    header.block_start as *mut u8,
                    header.block_size,
                );
            }
            self.reclaim_empty_pages();
        }
    }
}

fn align_up(value: usize, alignment: usize) -> Option<usize> {
    debug_assert!(alignment.is_power_of_two());
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
}

struct SpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for SpinLock<T> {}
unsafe impl<T: Send> Send for SpinLock<T> {}

impl<T> SpinLock<T> {
    const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    fn lock_irqsave(&self) -> SpinLockGuard<'_, T> {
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

        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }

        compiler_fence(Ordering::Acquire);
        SpinLockGuard {
            lock: self,
            restore_interrupts: flags & (1 << 9) != 0,
        }
    }
}

struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
    restore_interrupts: bool,
}

impl<T> core::ops::Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> core::ops::DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        if self.restore_interrupts {
            unsafe {
                asm!("sti", options(nomem, nostack));
            }
        }
    }
}

pub struct KernelAllocator;

#[global_allocator]
pub static KERNEL_ALLOCATOR: KernelAllocator = KernelAllocator;

static HEAP: SpinLock<HeapState> = SpinLock::new(HeapState::new());

unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        HEAP.lock_irqsave().allocate(layout)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, _layout: Layout) {
        let mut heap = HEAP.lock_irqsave();
        unsafe {
            heap.deallocate(pointer);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeapError {
    AlreadyInitialized,
    OutOfMemory,
    AllocationFailed,
    AlignmentVerificationFailed,
    DataVerificationFailed,
    AccountingVerificationFailed,
    ReclamationVerificationFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeapSummary {
    pub pages_allocated: usize,
    pub pages_reclaimed: usize,
    pub free_bytes: usize,
    pub vector_capacity: usize,
}

/// Initializes the global heap and exercises the standard allocation types.
///
/// The early heap grows on demand from zero-filled physical pages. It is
/// protected against maskable interrupt re-entry; interrupt and NMI handlers
/// must not allocate memory.
pub fn initialize_and_test() -> Result<HeapSummary, HeapError> {
    let reclaimed_pages_before = memory::reclaimed_page_count();

    {
        let mut heap = HEAP.lock_irqsave();
        if heap.initialized {
            return Err(HeapError::AlreadyInitialized);
        }
        if !heap.grow_page() {
            return Err(HeapError::OutOfMemory);
        }
        heap.initialized = true;
    }

    use alloc::{
        alloc::{alloc, dealloc},
        boxed::Box,
        vec::Vec,
    };

    let boxed = Box::new(0x5348_494E_5550_4845u64);
    if *boxed != 0x5348_494E_5550_4845 {
        return Err(HeapError::DataVerificationFailed);
    }
    drop(boxed);

    let mut values = Vec::new();
    for index in 0..16_384u64 {
        values.push(index ^ 0xA55A_1234);
    }
    let vector_capacity = values.capacity();
    if values.len() != 16_384
        || values.iter().enumerate().any(|(index, value)| {
            *value != (index as u64 ^ 0xA55A_1234)
        })
    {
        return Err(HeapError::DataVerificationFailed);
    }
    drop(values);

    let layout = Layout::from_size_align(257, 4096)
        .map_err(|_| HeapError::AlignmentVerificationFailed)?;
    let first = unsafe { alloc(layout) };
    if first.is_null() {
        return Err(HeapError::AllocationFailed);
    }
    if first as usize & 4095 != 0 {
        unsafe {
            dealloc(first, layout);
        }
        return Err(HeapError::AlignmentVerificationFailed);
    }
    unsafe {
        first.write_volatile(0x5A);
        first.add(layout.size() - 1).write_volatile(0xA5);
    }
    let data_is_valid = unsafe {
        first.read_volatile() == 0x5A
            && first.add(layout.size() - 1).read_volatile() == 0xA5
    };
    unsafe {
        dealloc(first, layout);
    }
    if !data_is_valid {
        return Err(HeapError::DataVerificationFailed);
    }

    let second = unsafe { alloc(layout) };
    if second.is_null() {
        return Err(HeapError::AllocationFailed);
    }
    unsafe {
        dealloc(second, layout);
    }

    let reclaimed_before_roundtrip = {
        let heap = HEAP.lock_irqsave();
        let total_bytes = heap
            .pages_allocated
            .checked_mul(PAGE_SIZE as usize)
            .ok_or(HeapError::AccountingVerificationFailed)?;

        if heap.free_bytes != total_bytes {
            return Err(HeapError::AccountingVerificationFailed);
        }
        if heap.pages_allocated != 0
            || heap.free_bytes != 0
            || heap.pages_reclaimed == 0
            || memory::reclaimed_page_count() <= reclaimed_pages_before
        {
            return Err(HeapError::ReclamationVerificationFailed);
        }

        heap.pages_reclaimed
    };

    // Prove that the heap can grow again from reclaimed frames and return the
    // backing page after the allocation is released.
    let probe_layout =
        Layout::from_size_align(128, 16).map_err(|_| HeapError::AllocationFailed)?;
    let probe = unsafe { alloc(probe_layout) };
    if probe.is_null() {
        return Err(HeapError::AllocationFailed);
    }
    unsafe {
        probe.write_bytes(0xA5, probe_layout.size());
    }
    let probe_is_valid = unsafe {
        probe.read_volatile() == 0xA5
            && probe.add(probe_layout.size() - 1).read_volatile() == 0xA5
    };
    unsafe {
        dealloc(probe, probe_layout);
    }
    if !probe_is_valid {
        return Err(HeapError::DataVerificationFailed);
    }

    let heap = HEAP.lock_irqsave();
    let total_bytes = heap
        .pages_allocated
        .checked_mul(PAGE_SIZE as usize)
        .ok_or(HeapError::AccountingVerificationFailed)?;
    if heap.free_bytes != total_bytes {
        return Err(HeapError::AccountingVerificationFailed);
    }
    if heap.pages_allocated != 0
        || heap.free_bytes != 0
        || heap.pages_reclaimed <= reclaimed_before_roundtrip
        || memory::reclaimed_page_count() <= reclaimed_pages_before
    {
        return Err(HeapError::ReclamationVerificationFailed);
    }

    Ok(HeapSummary {
        pages_allocated: heap.pages_allocated,
        pages_reclaimed: heap.pages_reclaimed,
        free_bytes: heap.free_bytes,
        vector_capacity,
    })
}
