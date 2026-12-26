// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::io::IoSlice;
use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Instant;

use zerocopy::IntoBytes;

use super::TRACKING_ALLOCATIONS;

/// Record each allocation and free with its callstack to `allocations.dmp`.
pub(crate) const TRACK: u32 = 1;
/// One [`AllocationCounting`] held, added to [`TRACKING_ALLOCATIONS`] above its options.
#[lore_macro::test_pub]
pub(crate) const COUNTER: u32 = 4;
/// The bits of [`TRACKING_ALLOCATIONS`] that count the [`AllocationCounting`] guards held. While
/// any is held, each allocation is counted on the allocating thread, read through
/// [`thread_allocation_count`].
pub(crate) const COUNT: u32 = !(COUNTER - 1);

thread_local! {
    /// Prevent tracking internal bookkeeping allocations
    pub(crate) static IN_ALLOCATOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ALLOCATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A hold on allocation counting: every thread counts its allocations while any is held, so one
/// caller's guard ending never stops another's count.
#[must_use = "counting ends with the last guard dropped"]
pub struct AllocationCounting(());

impl Drop for AllocationCounting {
    fn drop(&mut self) {
        TRACKING_ALLOCATIONS.fetch_sub(COUNTER, Ordering::Relaxed);
    }
}

/// Keeps allocation counting on, on every thread, while the returned guard is held.
pub fn count_allocations() -> AllocationCounting {
    TRACKING_ALLOCATIONS.fetch_add(COUNTER, Ordering::Relaxed);
    AllocationCounting(())
}

/// Allocations made on the calling thread, through the global allocator or a private rpmalloc
/// heap, while an [`AllocationCounting`] was held. Taking a guard does not reset the count.
pub fn thread_allocation_count() -> u64 {
    ALLOCATIONS.with(std::cell::Cell::get)
}

/// How many frames of the allocating callstack a record carries.
///
/// An unoptimized build inlines none of the tracking plumbing, which spends six of them before the
/// code that asked for the memory, so charging an allocation to its source needs this raised.
const MAX_CALLSTACK_FRAMES: usize = 8;

type Callstack = [u64; MAX_CALLSTACK_FRAMES];

fn callstack() -> Callstack {
    let mut callstack = Callstack::default();
    let mut count = 0;
    let mut skip = 2;
    unsafe {
        backtrace::trace_unsynchronized(|frame| {
            if skip > 0 {
                skip -= 1;
                return true;
            }
            if frame.ip().is_null() {
                return false;
            }
            callstack[count] = frame.ip() as u64;
            count += 1;
            count < MAX_CALLSTACK_FRAMES
        });
    }
    callstack
}

fn timestamp() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

static FREE_TAG: u64 = u64::MAX;
static ALLOCATION_DUMP: OnceLock<std::sync::mpsc::Sender<(u64, u64, u64, Callstack)>> =
    OnceLock::new();

#[cfg(not(target_os = "linux"))]
fn base_address() -> Option<usize> {
    None
}

#[cfg(target_os = "linux")]
fn base_address() -> Option<usize> {
    let path = "/proc/self/maps";
    let contents = std::fs::read_to_string(path).ok()?;
    let first_line = contents.lines().next()?;
    let base_str = first_line.split('-').next()?;
    usize::from_str_radix(base_str, 16).ok()
}

fn allocation_dump() -> std::sync::mpsc::Sender<(u64, u64, u64, Callstack)> {
    IN_ALLOCATOR.with(|internal| {
        internal.replace(true);
        let sender = ALLOCATION_DUMP.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            spawn_allocation_file_dump(rx);
            tx
        });
        sender.clone()
    })
}

pub fn spawn_allocation_file_dump(receiver: std::sync::mpsc::Receiver<(u64, u64, u64, Callstack)>) {
    if (TRACKING_ALLOCATIONS.load(Ordering::Relaxed) & TRACK) == 0 {
        return;
    }

    IN_ALLOCATOR.with(|internal| {
        internal.set(true);

        thread::spawn(move || {
            IN_ALLOCATOR.with(|internal| {
                internal.set(true);

                let Ok(mut file) = std::fs::OpenOptions::new()
                    .write(true)
                    .read(false)
                    .truncate(true)
                    .create(true)
                    .open("allocations.dmp")
                else {
                    return;
                };

                let base_address = base_address().unwrap_or_default() as u64;

                while let Ok((timestamp, ptr, size, mut callstack)) = receiver.recv() {
                    let timestamp = timestamp.to_ne_bytes();
                    let ptr = ptr.to_ne_bytes();
                    let size = size.to_ne_bytes();
                    let count = (callstack.len() as u64).to_ne_bytes();
                    for addr in callstack.iter_mut() {
                        if *addr >= base_address {
                            *addr -= base_address;
                        }
                    }

                    let _ = file.write_vectored(&[
                        IoSlice::new(&timestamp),
                        IoSlice::new(&ptr),
                        IoSlice::new(&size),
                        IoSlice::new(&count),
                        IoSlice::new(callstack.as_bytes()),
                    ]);
                }
            });
        });

        internal.set(false);
    });
}

/// Runs `f` with allocation counting and tracking suspended on the calling thread, then restores
/// the previous state, also when `f` unwinds.
pub(crate) fn untracked<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            IN_ALLOCATOR.with(|internal| internal.set(self.0));
        }
    }
    let _restore = Restore(IN_ALLOCATOR.with(|internal| internal.replace(true)));
    f()
}

/// Count or record, as the `tracking` options select, the allocation of `size` bytes at `ptr`.
#[lore_macro::test_pub]
pub(crate) fn track_alloc(tracking: u32, ptr: *mut u8, size: usize) {
    IN_ALLOCATOR.with(|internal| {
        if !internal.replace(true) {
            if (tracking & COUNT) != 0 {
                ALLOCATIONS.with(|count| count.set(count.get() + 1));
            }
            if (tracking & TRACK) != 0 {
                let sender = allocation_dump();
                let _ = sender.send((timestamp(), ptr as u64, size as u64, callstack()));
            }
            internal.set(false);
        }
    });
}

pub(crate) fn track_dealloc(ptr: *mut u8) {
    IN_ALLOCATOR.with(|internal| {
        if !internal.replace(true) {
            {
                let sender = allocation_dump();
                let _ = sender.send((timestamp(), ptr as u64, FREE_TAG, callstack()));
            }
            internal.set(false);
        }
    });
}

/// Count or record, as the `tracking` options select, the reallocation of `old_ptr` to `new_ptr`.
pub(crate) fn track_realloc(tracking: u32, old_ptr: *mut u8, new_ptr: *mut u8, old_size: usize) {
    IN_ALLOCATOR.with(|internal| {
        if !internal.replace(true) {
            if (tracking & COUNT) != 0 && !new_ptr.is_null() {
                ALLOCATIONS.with(|count| count.set(count.get() + 1));
            }
            if (tracking & TRACK) != 0 {
                let callstack = callstack();
                let sender = allocation_dump();
                if !old_ptr.is_null() {
                    let _ = sender.send((timestamp(), old_ptr as u64, FREE_TAG, callstack));
                }
                if !new_ptr.is_null() {
                    let _ = sender.send((timestamp(), new_ptr as u64, old_size as u64, callstack));
                }
            }
            internal.set(false);
        }
    });
}
