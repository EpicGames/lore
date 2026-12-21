// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A storage handle's state over in-memory stores, and an execution context to call under.

use std::sync::Arc;

use lore::call::setup_execution_with;
use lore::interface::LoreGlobalArgs;
use lore::storage::store::BoundFlags;
use lore::storage::store::StoreInternal;
use lore::storage::store::in_memory_for_tests;
use lore_base::runtime::LORE_CONTEXT;
use lore_revision::protocol::RemoteEndpoint;
use lore_revision::relay::EventDispatcher;
use lore_storage::local::store_lock::StoreHold;

/// A storage handle's state over new in-memory stores, reaching `remote` and opened with `bound`.
pub(crate) async fn in_memory_store(
    remote: Option<Arc<RemoteEndpoint>>,
    bound: BoundFlags,
) -> StoreInternal {
    let bare = in_memory_for_tests("in-memory").await;
    StoreInternal::new(
        bare.identity.clone(),
        bare.immutable.clone(),
        bare.mutable.clone(),
        remote,
        bound,
        false,
        StoreHold::default(),
    )
}

/// Runs `body` under an execution context of its own with `globals`, which sends no events.
pub(crate) async fn under_globals<T>(globals: LoreGlobalArgs, body: impl Future<Output = T>) -> T {
    let execution = setup_execution_with(globals, EventDispatcher::no_dispatch());
    LORE_CONTEXT.scope(execution, body).await
}
