// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod attribute_map;
pub mod client_identify;
#[cfg(all(feature = "oodle", not(feature = "test-util")))]
pub(crate) mod oodle_ingress;
#[cfg(all(feature = "oodle", feature = "test-util"))]
pub mod oodle_ingress;
pub mod replication_store;
pub mod storage;

/// Expands to the items it is given when this library is built with `oodle`, and to nothing
/// otherwise, so that code in another package follows the feature as this library has it, whichever
/// package turned it on.
#[cfg(all(feature = "oodle", feature = "test-util"))]
#[macro_export]
macro_rules! cfg_oodle {
    ($($item:item)*) => { $($item)* };
}

/// Expands to nothing, as this library is built without `oodle`: the definition above holds with it.
#[cfg(all(not(feature = "oodle"), feature = "test-util"))]
#[macro_export]
macro_rules! cfg_oodle {
    ($($item:item)*) => {};
}
