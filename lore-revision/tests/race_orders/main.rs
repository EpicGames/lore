// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The branch and scope races run through every order of their steps, or every one within a bound
//! on their preemptions. They run hundreds of thousands of orders, so they build only with the
//! `race-orders` feature, which keeps them out of a plain `cargo test`. Run them by hand, or from a
//! scheduled job, from the repository's root with:
//!
//! ```text
//! python3 scripts/lore-crate-flags/cargo.py test -p lore-revision --features race-orders --test race_orders
//! ```
//!
//! The unit tests keep the targeted races, which run one chosen order each.

mod branch;
/// The operations, model and racers of the branch races, shared with the unit tests.
#[path = "../support/branch_races.rs"]
mod branch_races;
/// The fixtures the crate's process-isolated tests include, shared with these.
#[path = "../support/helper.rs"]
mod helper;
mod orders;
/// The repositories and ids of the races, shared with the unit tests.
#[path = "../support/race_fixture.rs"]
mod race_fixture;
mod scope;
/// The operations, model and racers of the scope races, shared with the unit tests.
#[path = "../support/scope_races.rs"]
mod scope_races;
