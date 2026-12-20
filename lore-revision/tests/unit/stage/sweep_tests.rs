// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The stage's call of the sweep of detached slots: a stage frees, before it saves, a slot
//! a dropped add left in flight, taken from its block's free list and never published, in the
//! staged State an earlier session saved. Without the call the slot stays taken. The fixtures
//! serve the commits' calls too.

use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_revision::lore::RepositoryId;
use lore_revision::state::State;

use crate::helper::stage_paths;
use crate::helper::test_file_write;
use crate::helper::test_repository_create;
use crate::helper::test_store_create;

/// The fixtures of this module that tests of other unit test binaries share, each binary using a
/// part of them.
#[allow(dead_code)]
mod fixture;
pub(crate) use fixture::*;

/// A stage of a change, over a staged State an earlier session saved with a slot in flight:
/// the stage saves its State with the slot freed.
#[tokio::test]
async fn a_stage_frees_a_slot_left_in_flight_before_it_saves() {
    let (immutable, mutable, execution) =
        test_store_create().await.expect("Failed to create stores");
    lore_spawn!(LORE_CONTEXT.scope(execution, async move {
        let instance =
            test_repository_create(immutable, mutable, RepositoryId::from(uuid::Uuid::now_v7()))
                .await;
        let (repository, token) = (&instance.repository, &instance.write_token);
        test_file_write(&instance.path.join("a.file"), &[0, 1, 2]);
        stage_paths(repository, &instance.path, &["."], true, false).await;
        let leaked = staged_with_a_leaked_slot(repository, token).await;

        test_file_write(&instance.path.join("b.file"), &[3, 4, 5]);
        stage_paths(repository, &instance.path, &["."], true, false).await;

        let staged = lore_revision::instance::load_staged_revision(repository)
            .await
            .expect("the staged anchor reads")
            .expect("something is staged");
        let state = State::deserialize(repository.clone(), staged)
            .await
            .expect("the staged State loads");
        assert!(
            freed(&state, repository, leaked).await,
            "the stage freed slot {leaked} before it saved"
        );
    }))
    .await
    .expect("Task failed");
}
