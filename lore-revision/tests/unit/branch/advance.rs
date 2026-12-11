// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A branch's local latest advances onto a revision that holds it on its history, recorded in sync
//! with the remote, and stays where the revision does not hold it.

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;

use super::commit_line;
use crate::helper::in_memory;

#[tokio::test]
async fn a_latest_advances_onto_a_revision_holding_it_and_stays_otherwise() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let branch = in_memory::branch_id();
            let line = commit_line(&repository, "line", Hash::default(), 3).await;
            let (first, last) = (line[0].0, line[2].0);
            let other = commit_line(&repository, "other", first, 1).await[0].0;
            let set_latest = async |latest, status| {
                let previous = branch::load_latest(repository.clone(), branch)
                    .await
                    .unwrap_or_default();
                branch::store_latest(repository.clone(), branch, previous, latest, status)
                    .await
                    .expect("storing the latest");
            };
            let advance = async |latest, revision| {
                let advanced = branch::advance_latest(&repository, branch, latest, revision)
                    .await
                    .expect("advancing the latest");
                let stored = branch::load_latest(repository.clone(), branch)
                    .await
                    .expect("the latest");
                (advanced, stored)
            };

            set_latest(first, BranchLatestStatus::Divergent).await;
            let behind = advance(first, last).await;
            let in_sync = (
                branch::load_latest_divergent(repository.clone(), branch)
                    .await
                    .expect("the latest status"),
                branch::load_stored_last_sync(repository.clone(), branch).await,
            );
            let ahead = advance(last, first).await;
            set_latest(other, BranchLatestStatus::Divergent).await;
            let diverged = advance(other, last).await;

            assert_eq!(
                (behind, in_sync, ahead, diverged),
                ((true, last), (false, last), (false, last), (false, other))
            );
        })
        .await;
}
