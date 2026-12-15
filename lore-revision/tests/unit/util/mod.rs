// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

mod collect_stream;
mod config;
mod decimal;
mod encoding;
mod fan_out;
pub(crate) mod fs;
mod path;
mod request_tracker;
mod url;

/// What `f` returns and the allocations the calling thread made running it.
pub(crate) fn allocations_during<T>(f: impl FnOnce() -> T) -> (T, u64) {
    let _counting = lore_base::allocator::count_allocations();
    let before = lore_base::allocator::thread_allocation_count();
    let value = std::hint::black_box(f());
    (
        value,
        lore_base::allocator::thread_allocation_count() - before,
    )
}
