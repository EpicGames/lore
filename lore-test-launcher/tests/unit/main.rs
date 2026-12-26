// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The crate's tests, as one integration-test binary that links the library as an ordinary
//! dependency.

mod args;
mod cargo;
mod files;
mod json;
mod launch;
mod libtest;
mod record;
mod schedule;
mod target;

/// The tests of the compiler wrapper, which builds alone with plain `rustc` from its one source
/// file. Its `main` is dead code here.
#[path = "../../../scripts/lore-crate-flags/lore-crate-flags.rs"]
#[allow(dead_code)]
mod lore_crate_flags;
