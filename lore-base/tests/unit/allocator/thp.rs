// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::allocator::test_util::rpmalloc_selected;
use lore_base::allocator::test_util::rpmalloc_thp_in_use;
use lore_base::allocator::test_util::transparent_huge_pages_madvise_mode;
use lore_base::allocator::test_util::transparent_huge_pages_requested;

/// A binary that doesn't invoke `rpmalloc_enable_thp!` runs rpmalloc with `enable_thp` unset. In
/// mode "madvise" rpmalloc then reports that its small page spans don't use transparent huge pages.
#[test]
fn a_binary_without_rpmalloc_enable_thp_leaves_enable_thp_unset() {
    assert!(!transparent_huge_pages_requested());
    if rpmalloc_selected() && transparent_huge_pages_madvise_mode() {
        assert!(!rpmalloc_thp_in_use());
    }
}
