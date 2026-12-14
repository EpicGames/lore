// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_revision::lock::LockStore;

pub mod causal;
pub mod store;
pub mod sweep;

/// The lock stores a server builds for its lock-store mode.
#[derive(Clone, Default)]
pub struct LockStores {
    /// The store of the original lock service.
    pub legacy: Option<Arc<dyn LockStore>>,
    /// The causal lock store.
    pub causal: Option<causal::CausalStore>,
}
