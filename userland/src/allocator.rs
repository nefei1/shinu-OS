use core::{
    alloc::{GlobalAlloc, Layout},
    cell::UnsafeCell,
    hint::spin_loop,
    ops::{Deref, DerefMut},
    ptr::null_mut,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use super::{
    heap_extend,
    user_heap::{FreeList, PAGE_SIZE},
};

static GROWTH_CALLS: AtomicUsize = AtomicUsize::new(0);

pub fn growth_calls() -> usize {
    GROWTH_CALLS.load(Ordering::Acquire)
}

struct UserAllocator {
    locked: AtomicBool,
    heap: UnsafeCell<FreeList>,
}

// SAFETY: Access to the free list is serialized by the atomic lock.
unsafe impl Sync for UserAllocator {}

impl UserAllocator {
    const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
            heap: UnsafeCell::new(FreeList::new()),
        }
    }

    fn lock(&self) -> HeapGuard<'_> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
        HeapGuard { allocator: self }
    }
}

struct HeapGuard<'a> {
    allocator: &'a UserAllocator,
}

impl Deref for HeapGuard<'_> {
    type Target = FreeList;

    fn deref(&self) -> &Self::Target {
        unsafe { &*self.allocator.heap.get() }
    }
}

impl DerefMut for HeapGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.allocator.heap.get() }
    }
}

impl Drop for HeapGuard<'_> {
    fn drop(&mut self) {
        self.allocator.locked.store(false, Ordering::Release);
    }
}

#[global_allocator]
static USER_ALLOCATOR: UserAllocator = UserAllocator::new();

unsafe impl GlobalAlloc for UserAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == 0 || layout.align() > PAGE_SIZE {
            return null_mut();
        }

        let mut heap = self.lock();
        unsafe {
            heap.allocate_with_growth(layout, |pages| {
                GROWTH_CALLS.fetch_add(1, Ordering::Relaxed);
                let base = heap_extend(pages).ok()?;
                let size = pages.checked_mul(PAGE_SIZE)?;
                Some((base, size))
            })
        }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, _layout: Layout) {
        if pointer.is_null() {
            return;
        }
        let mut heap = self.lock();
        unsafe {
            heap.deallocate(pointer);
        }
    }
}
