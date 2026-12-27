// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::sync::atomic::Ordering;

use super::TRACKING_ALLOCATIONS;
use super::tracking;

#[repr(C)]
#[derive(Default)]
pub struct RpmallocHeapStatistics {
    pub allocated_bytes: usize,
    pub committed_bytes: usize,
    pub mapped_bytes: usize,
}

#[repr(C)]
#[derive(Default)]
pub struct RpmallocGlobalStatistics {
    pub mapped: usize,
    pub mapped_peak: usize,
    pub committed: usize,
    pub decommitted: usize,
    pub active: usize,
    pub active_peak: usize,
    pub huge_alloc: usize,
    pub huge_alloc_peak: usize,
    pub heap_count: usize,
}

#[allow(unused)]
unsafe extern "C" {
    fn rpmalloc(size: usize) -> *mut std::ffi::c_void;
    fn rpzalloc(size: usize) -> *mut std::ffi::c_void;
    fn rpaligned_alloc(align: usize, size: usize) -> *mut std::ffi::c_void;
    fn rpaligned_zalloc(align: usize, size: usize) -> *mut std::ffi::c_void;
    fn rpaligned_realloc(
        ptr: *mut std::ffi::c_void,
        align: usize,
        new_size: usize,
        old_size: usize,
        flags: u32,
    ) -> *mut std::ffi::c_void;
    fn rpfree(ptr: *mut std::ffi::c_void);
    fn rpmalloc_heap_acquire() -> *mut std::ffi::c_void;
    fn rpmalloc_heap_release(heap: *mut std::ffi::c_void);
    fn rpmalloc_heap_aligned_alloc(
        heap: *mut std::ffi::c_void,
        align: usize,
        size: usize,
    ) -> *mut std::ffi::c_void;
    fn rpmalloc_heap_aligned_zalloc(
        heap: *mut std::ffi::c_void,
        align: usize,
        size: usize,
    ) -> *mut std::ffi::c_void;
    fn rpmalloc_heap_aligned_realloc(
        heap: *mut std::ffi::c_void,
        ptr: *mut std::ffi::c_void,
        align: usize,
        new_size: usize,
        flags: u32,
    ) -> *mut std::ffi::c_void;
    fn rpmalloc_heap_free(heap: *mut std::ffi::c_void, ptr: *mut std::ffi::c_void);
    pub(crate) fn rpmalloc_heap_statistics(heap: *mut std::ffi::c_void) -> RpmallocHeapStatistics;
    #[link_name = "rpmalloc_global_statistics"]
    pub(crate) fn rpmalloc_global_statistics_ffi(stats: *mut RpmallocGlobalStatistics);
    pub(super) fn rpmalloc_thread_idle_begin();
    pub(super) fn rpmalloc_thread_idle_end();
    pub(super) fn rpmalloc_reap_idle_heaps(min_idle_ms: u32, max_heaps: u32) -> usize;
}

#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe extern "C" {
    /// Initializes rpmalloc with `enable_thp` set if the binary invoked
    /// [`rpmalloc_enable_thp!`](crate::rpmalloc_enable_thp), and does nothing otherwise. Must run
    /// before rpmalloc's first use, which is the first allocation through the global allocator:
    /// the dedicated heaps are acquired only by code that runs after it.
    pub(super) fn lore_rpmalloc_initialize();
    /// Returns non-zero if the binary invoked [`rpmalloc_enable_thp!`](crate::rpmalloc_enable_thp).
    #[cfg(feature = "test-util")]
    pub(super) fn lore_rpmalloc_thp_requested() -> std::ffi::c_int;
    /// Returns the `enable_thp` of rpmalloc's configuration.
    #[cfg(feature = "test-util")]
    pub(super) fn lore_rpmalloc_thp_in_use() -> std::ffi::c_int;
}

pub(crate) struct RpmallocAllocator;

unsafe impl GlobalAlloc for RpmallocAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            if layout.align() <= 16 {
                rpmalloc(layout.size()).cast::<u8>()
            } else {
                rpaligned_alloc(layout.align(), layout.size()).cast::<u8>()
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        unsafe {
            rpfree(ptr.cast::<std::ffi::c_void>());
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        unsafe {
            if layout.align() <= 16 {
                rpzalloc(layout.size()).cast::<u8>()
            } else {
                rpaligned_zalloc(layout.align(), layout.size()).cast::<u8>()
            }
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe {
            rpaligned_realloc(
                ptr.cast::<std::ffi::c_void>(),
                layout.align(),
                new_size,
                0,
                0,
            )
            .cast::<u8>()
        }
    }
}

pub(crate) static RPMALLOC_ALLOCATOR: RpmallocAllocator = RpmallocAllocator;

/// A callback [`on_next_heap_lock_wait`] arms, boxed again for [`HEAP_LOCK_WAIT`] to hold through a
/// thin pointer.
#[cfg(feature = "test-util")]
type HeapLockWait = Box<dyn FnOnce()>;

#[cfg(feature = "test-util")]
thread_local! {
    /// The callback armed on this thread, owned through the pointer. It has no destructor, so it
    /// takes one pointer of thread-local storage, is readable while the thread's thread-locals are
    /// destroyed, and leaks a callback still armed when its thread ends.
    static HEAP_LOCK_WAIT: std::cell::Cell<Option<std::ptr::NonNull<HeapLockWait>>> =
        const { std::cell::Cell::new(None) };
}

/// Runs `wait` the next time this thread waits for a private heap's lock, inside the wait, with
/// tracking suspended, before the thread blocks. Replaces, and drops, a callback armed before.
#[cfg(feature = "test-util")]
pub fn on_next_heap_lock_wait(wait: impl FnOnce() + 'static) {
    let armed = std::ptr::NonNull::from(Box::leak(Box::new(Box::new(wait) as HeapLockWait)));
    if let Some(earlier) = HEAP_LOCK_WAIT.replace(Some(armed)) {
        // SAFETY: the pointer came from `Box::leak`, and taking it from the cell made this its only
        // owner.
        drop(unsafe { Box::from_raw(earlier.as_ptr()) });
    }
}

/// Runs the callback [`on_next_heap_lock_wait`] armed on this thread, if any.
#[cfg(feature = "test-util")]
fn heap_lock_wait() {
    if let Some(wait) = HEAP_LOCK_WAIT.take() {
        // SAFETY: the pointer came from `Box::leak`, and taking it from the cell made this its only
        // owner.
        let wait = unsafe { Box::from_raw(wait.as_ptr()) };
        (*wait)();
    }
}

#[lore_macro::test_pub]
#[derive(Default)]
pub struct RpmallocHeapAllocator {
    pub(crate) heap: parking_lot::Mutex<*mut std::ffi::c_void>,
}

unsafe impl Send for RpmallocHeapAllocator {}
unsafe impl Sync for RpmallocHeapAllocator {}

impl Drop for RpmallocHeapAllocator {
    fn drop(&mut self) {
        let mut heap = self.heap.lock();
        if !heap.is_null() {
            unsafe {
                rpmalloc_heap_release(*heap);
            }
            *heap = std::ptr::null_mut();
        }
    }
}

impl RpmallocHeapAllocator {
    /// Locks the heap. Waiting for the lock parks the thread, and parking allocates `parking_lot`'s
    /// global wait table the first time any thread parks and when a thread's first park outgrows
    /// it. Those allocations are `parking_lot`'s own, so a wait runs untracked. An uncontended lock
    /// is taken without touching the tracking state.
    fn lock_heap(&self) -> parking_lot::MutexGuard<'_, *mut std::ffi::c_void> {
        if let Some(heap) = self.heap.try_lock() {
            return heap;
        }
        tracking::untracked(|| {
            #[cfg(feature = "test-util")]
            heap_lock_wait();
            self.heap.lock()
        })
    }
}

unsafe impl GlobalAlloc for RpmallocHeapAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe {
            let mut heap = self.lock_heap();
            if heap.is_null() {
                *heap = rpmalloc_heap_acquire();
                if heap.is_null() {
                    return std::ptr::null_mut();
                }
            }
            rpmalloc_heap_aligned_alloc(*heap, layout.align(), layout.size())
        };
        let tracking = TRACKING_ALLOCATIONS.load(Ordering::Relaxed);
        if tracking != 0 && !ptr.is_null() {
            tracking::track_alloc(tracking, ptr.cast(), layout.size());
        }
        ptr.cast()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        if (TRACKING_ALLOCATIONS.load(Ordering::Relaxed) & tracking::TRACK) != 0 && !ptr.is_null() {
            tracking::track_dealloc(ptr);
        }
        unsafe {
            let heap = self.lock_heap();
            if !heap.is_null() {
                rpmalloc_heap_free(*heap, ptr.cast::<std::ffi::c_void>());
            }
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe {
            let mut heap = self.lock_heap();
            if heap.is_null() {
                *heap = rpmalloc_heap_acquire();
                if heap.is_null() {
                    return std::ptr::null_mut();
                }
            }
            rpmalloc_heap_aligned_zalloc(*heap, layout.align(), layout.size())
        };
        let tracking = TRACKING_ALLOCATIONS.load(Ordering::Relaxed);
        if tracking != 0 && !ptr.is_null() {
            tracking::track_alloc(tracking, ptr.cast(), layout.size());
        }
        ptr.cast()
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe {
            let mut heap = self.lock_heap();
            if heap.is_null() {
                *heap = rpmalloc_heap_acquire();
                if heap.is_null() {
                    return std::ptr::null_mut();
                }
            }
            rpmalloc_heap_aligned_realloc(
                *heap,
                ptr.cast::<std::ffi::c_void>(),
                layout.align(),
                new_size,
                0,
            )
        };
        let tracking = TRACKING_ALLOCATIONS.load(Ordering::Relaxed);
        if tracking != 0 {
            tracking::track_realloc(tracking, ptr, new_ptr.cast(), layout.size());
        }
        new_ptr.cast()
    }
}
