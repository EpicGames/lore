// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The fixtures the branch and scope races share, used by the unit tests and the exhaustive races
//! of `tests/race_orders`. The unit binary's other tests use [`null_repository`] too.
// Each binary that includes this uses a part of it the other doesn't.
#![allow(dead_code)]

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_revision::branch::BranchError;
use lore_revision::branch::create;
use lore_revision::branch::default_category;
use lore_revision::branch::load_name_to_id_local;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope::ScopeId;
use lore_revision::state::allow_all_repositories;

use crate::helper::in_memory;
use crate::helper::setup_test_execution;

/// The points of one order of a race: the option it took at each, by its index among those the
/// point offered, and how many the point offered.
pub(crate) struct Order {
    pub(crate) taken: Vec<usize>,
    pub(crate) options: Vec<usize>,
}

pub(crate) fn branch_id(byte: u8) -> BranchId {
    BranchId::from([byte; 16])
}

pub(crate) fn revision(byte: u8) -> Hash {
    Hash::from([byte; 32])
}

pub(crate) fn branch_point(branch: u8, revision_byte: u8) -> BranchPoint {
    BranchPoint {
        branch: branch_id(branch),
        revision: revision(revision_byte),
    }
}

/// The scope id made of `byte`.
pub(crate) fn scope_id(byte: u8) -> ScopeId {
    ScopeId::from([byte; 16])
}

/// Run a body with an execution context installed, which the revision store
/// reads through `execution_context()`.
pub(crate) async fn with_execution<F: Future>(body: F) -> F::Output {
    let execution = Arc::new(lore_revision::interface::ExecutionContext::new_client(
        lore_revision::interface::LoreGlobalArgs::default(),
        lore_revision::relay::EventDispatcher::no_dispatch(),
    ));
    LORE_CONTEXT.scope(execution, body).await
}

/// Runs `body` with the execution context a server request has.
pub(crate) async fn scoped<F: Future>(body: F) -> F::Output {
    Box::pin(LORE_CONTEXT.scope(setup_test_execution(), body)).await
}

/// A repository backed by in-memory stores and no remote, so every read has to
/// come from the revisions the test wrote.
pub(crate) async fn null_repository() -> Arc<RepositoryContext> {
    let immutable_store = lore_storage::local::immutable_store::create(
        None::<&str>,
        lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
        false,
        lore_storage::ImmutableStoreSettings::default(),
    )
    .await
    .expect("in-memory immutable store");
    let mutable_store = lore_storage::local::mutable_store::create(
        None::<&str>,
        lore_storage::MutableStoreSettings::default(),
        immutable_store.clone(),
    )
    .await
    .expect("in-memory mutable store");

    Arc::new(RepositoryContext::new_null_context(
        immutable_store,
        mutable_store,
        allow_all_repositories(),
    ))
}

/// The id the mapping of `name` holds in `repository`'s local store, `None` where it holds none.
pub(crate) async fn mapped(repository: &Arc<RepositoryContext>, name: &str) -> Option<BranchId> {
    match load_name_to_id_local(repository.clone(), name).await {
        Ok(id) => Some(id),
        Err(err) if err.is_branch_not_found() => None,
        Err(err) => panic!("reading the mapping of {name}: {err:?}"),
    }
}

/// Creates the branch `id` named `name`, with `stack` as its branch points, with [`create`], as a
/// file-system create does.
pub(crate) async fn create_on(
    repository: &Arc<RepositoryContext>,
    id: BranchId,
    name: &str,
    stack: Vec<BranchPoint>,
) -> Result<BranchId, BranchError> {
    create(
        repository.clone(),
        &in_memory::token(),
        id,
        name,
        default_category(),
        "creator",
        1,
        stack,
        false,
        false,
    )
    .await
}
