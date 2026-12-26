// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! rpmalloc's configuration in a process set up as the server binary is, by building the binary's
//! source into this test. A binary of its own: the binary's source sets rpmalloc's configuration
//! for every test in the binary it is built into.
#![cfg(any(target_os = "linux", target_os = "android"))]

use lore_base::allocator::test_util::rpmalloc_selected;
use lore_base::allocator::test_util::rpmalloc_thp_in_use;
use lore_base::allocator::test_util::transparent_huge_page_fits_rpmalloc_span;
use lore_base::allocator::test_util::transparent_huge_pages_madvise_mode;
use lore_base::allocator::test_util::transparent_huge_pages_requested;

#[allow(dead_code)]
#[path = "../src/bin/loreserver/main.rs"]
mod loreserver;

/// The server binary runs rpmalloc with `enable_thp` set. In mode "madvise" rpmalloc then reports
/// that its small page spans use transparent huge pages where a huge page fits in its span, and
/// that they don't where it doesn't.
#[test]
fn the_server_binary_sets_enable_thp() {
    assert!(transparent_huge_pages_requested());
    if rpmalloc_selected() && transparent_huge_pages_madvise_mode() {
        assert_eq!(
            rpmalloc_thp_in_use(),
            transparent_huge_page_fits_rpmalloc_span()
        );
    }
}
