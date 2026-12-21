// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Windows path helpers for direct Win32 calls: the wide form of a path, defined in lore-io, and
//! the length of a wide string a call returns.

#![cfg(target_family = "windows")]

pub use lore_io::win_path::to_extended_wide;

/// The length, in UTF-16 units, of the NUL-terminated wide string `string`, or 0 for null.
///
/// # Safety
///
/// `string` is null or points to a NUL-terminated wide string.
pub unsafe fn wcslen(string: *const u16) -> usize {
    if string.is_null() {
        return 0;
    }
    let mut length = 0;
    // SAFETY: the string is NUL-terminated, so every unit up to the NUL is readable.
    while unsafe { *string.add(length) } != 0 {
        length += 1;
    }
    length
}
