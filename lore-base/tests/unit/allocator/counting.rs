// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::alloc::GlobalAlloc;
use std::alloc::Layout;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use lore_base::allocator::COUNTER;
use lore_base::allocator::GrowVec;
use lore_base::allocator::MEASURE;
use lore_base::allocator::RpmallocHeapAllocator;
use lore_base::allocator::count_allocations;
use lore_base::allocator::on_next_heap_lock_wait;
use lore_base::allocator::thread_allocation_count;
use lore_base::allocator::track_alloc;

/// An allocation is counted only when the tracking word holds a counting guard, here beside
/// [`MEASURE`], with which a private heap calls `track_alloc` when no guard is held.
#[test]
fn track_alloc_counts_only_when_the_word_holds_a_guard() {
    let mut value = 7u8;
    let before = thread_allocation_count();
    track_alloc(MEASURE, &raw mut value, 1);
    assert_eq!(thread_allocation_count(), before);
    track_alloc(COUNTER | MEASURE, &raw mut value, 1);
    assert_eq!(thread_allocation_count() - before, 1);
}

/// Another caller's guards starting and ending never stop the count of a thread whose own guard
/// is held.
#[test]
fn another_callers_guard_ending_leaves_the_count_on() {
    const ROUNDS: usize = 100_000;
    let done = AtomicBool::new(false);
    let started = Barrier::new(2);
    thread::scope(|scope| {
        scope.spawn(|| {
            started.wait();
            while !done.load(Ordering::Relaxed) {
                drop(count_allocations());
            }
        });
        let _counting = count_allocations();
        started.wait();
        let mut missed = 0;
        for _ in 0..ROUNDS {
            let before = thread_allocation_count();
            let _ = std::hint::black_box(Box::new(7u64));
            missed += usize::from(thread_allocation_count() == before);
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(missed, 0, "allocations left uncounted of {ROUNDS}");
    });
}

#[test]
fn thread_count_increments_for_box_new_while_counting() {
    let _counting = count_allocations();
    let before = thread_allocation_count();
    let boxed = Box::new(7u64);
    let _ = std::hint::black_box(&boxed);
    assert!(
        thread_allocation_count() > before,
        "Box::new must be counted while counting"
    );
}

#[test]
fn realloc_is_counted_once() {
    let _counting = count_allocations();
    let mut values = Vec::<u64>::with_capacity(1);
    let before = thread_allocation_count();
    values.reserve_exact(64);
    let _ = std::hint::black_box(&values);
    assert_eq!(thread_allocation_count() - before, 1);
}

#[test]
fn private_heap_allocation_is_counted_once() {
    let _counting = count_allocations();
    let heap = RpmallocHeapAllocator::default();
    let layout = Layout::new::<u64>();
    let before = thread_allocation_count();
    unsafe {
        let ptr = heap.alloc(layout);
        assert!(!ptr.is_null());
        heap.dealloc(ptr, layout);
    }
    assert_eq!(thread_allocation_count() - before, 1);
}

#[test]
fn dealloc_is_not_counted() {
    let _counting = count_allocations();
    let before = thread_allocation_count();
    {
        let boxed = Box::new(7u64);
        let _ = std::hint::black_box(&boxed);
    }
    let after = thread_allocation_count();
    assert_eq!(
        after - before,
        1,
        "dropping the box must not add a second count for its dealloc"
    );
}

/// Removals from a `GrowVec`, shifting, swapping and down to empty, allocate nothing.
#[test]
fn growvec_removals_allocate_nothing() {
    let mut values: GrowVec<u32, 8> = GrowVec::new();
    for value in 0..40 {
        values.push(value);
    }
    let _counting = count_allocations();
    let before = thread_allocation_count();
    values.remove(0);
    values.remove(17);
    values.swap_remove(3);
    while !values.is_empty() {
        values.swap_remove(0);
    }
    let _ = std::hint::black_box(&values);
    assert_eq!(thread_allocation_count() - before, 0);
}

/// An allocation from a private heap that waits for the heap's lock is counted once. The callback
/// allocates inside the wait as parking the thread does, and the holder releases the lock only once
/// the callback has run, so the allocation always takes the waiting path.
#[test]
fn private_heap_allocation_that_waits_for_the_lock_is_counted_once() {
    let heap = RpmallocHeapAllocator::default();
    let layout = Layout::new::<u64>();
    let (locked_tx, locked_rx) = mpsc::channel();
    let (waiting_tx, waiting_rx) = mpsc::channel();
    let waited = Arc::new(AtomicBool::new(false));
    let shared = &heap;
    thread::scope(|scope| {
        scope.spawn(move || {
            let _heap = shared.heap.lock();
            locked_tx
                .send(())
                .expect("the measuring thread receives the locked signal");
            // Bounded, so a lock that skips the wait fails the assertion on `waited` rather than
            // hanging the binary.
            let _ = waiting_rx.recv_timeout(Duration::from_secs(30));
        });
        locked_rx.recv().expect("the holder takes the lock");
        let in_wait = waited.clone();
        on_next_heap_lock_wait(move || {
            let _ = std::hint::black_box(Box::new(7u64));
            in_wait.store(true, Ordering::Relaxed);
            let _ = waiting_tx.send(());
        });
        let _counting = count_allocations();
        let before = thread_allocation_count();
        let ptr = unsafe { heap.alloc(layout) };
        let counted = thread_allocation_count() - before;
        assert!(!ptr.is_null());
        unsafe { heap.dealloc(ptr, layout) };
        assert!(
            waited.load(Ordering::Relaxed),
            "the allocation waits for the lock"
        );
        assert_eq!(counted, 1);
    });
}
