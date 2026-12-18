// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Scenarios of hazards in the node module's list (`lore_revision::state::node`), each module named
//! after the hazard it covers. Other scenarios and unit tests that pin a hazard cite it by name; the
//! hazards a VFS provider closes, a settle by path and a flip through another node's inode, have no
//! module here.

mod clear_with_nothing_held;
mod dropped_attach;
mod edit_lost_to_save;
mod freeing_before_detaching;
mod mark_stopping_short;
mod move_in_no_chain;
mod partial_clean_copy;
mod search_missing_moved_node;
mod stale_directory_copy;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use lore_revision::state::node::hooks;
use lore_revision::state::node::hooks::Resource;

/// A flag one op sets and another reads, recorded for the scheduler as a resource of its own.
pub(crate) struct Flag(AtomicBool, &'static str);

impl Flag {
    pub(crate) const fn new(name: &'static str) -> Self {
        Self(AtomicBool::new(false), name)
    }

    pub(crate) fn set(&self) {
        hooks::touched(Resource::Named(self.1), true);
        self.0.store(true, Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> bool {
        hooks::touched(Resource::Named(self.1), false);
        self.0.load(Ordering::Relaxed)
    }
}
