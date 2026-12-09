// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A sync advances the local latest of a linked branch onto the pin it moved, where the latest is
//! on the pin's history, through nested links too, and leaves every other latest as it is.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::link::LinkFlags;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::sync::advance_link_latests;
use lore_revision::state::State;

use crate::helper::in_memory;

/// A revision of `repository` on `parent` adding `name`, with a link at each of `links`.
async fn revision(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    name: &str,
    links: &[(&str, RepositoryId, Hash)],
) -> Hash {
    let state = if parent.is_zero() {
        State::new()
    } else {
        in_memory::revision_state(repository, parent).await
    };
    in_memory::add(
        &state,
        repository.clone(),
        ROOT_NODE,
        in_memory::file(name),
        name,
    )
    .await;
    for (mount, linked, pin) in links {
        let node = in_memory::add(
            &state,
            repository.clone(),
            ROOT_NODE,
            in_memory::link_node(mount, *linked, *pin),
            mount,
        )
        .await;
        state
            .link_add(
                repository.clone(),
                *linked,
                BranchId::default(),
                *pin,
                node,
                LinkFlags::NoFlags,
            )
            .await
            .expect("registering the link");
    }
    in_memory::commit(repository, &state, parent, in_memory::branch_id()).await
}

#[tokio::test]
async fn a_sync_advances_the_latest_of_a_linked_branch_onto_the_pin_it_moved() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let parent = in_memory::repository(immutable, mutable);
            let branch = in_memory::branch_id();
            let [moved, nested, split, kept] =
                std::array::from_fn(|_| RepositoryId::from(uuid::Uuid::now_v7()));
            let linked = async |id| parent.to_link_context(id).await;
            let (moved_ctx, nested_ctx, split_ctx, kept_ctx) = (
                linked(moved).await,
                linked(nested).await,
                linked(split).await,
                linked(kept).await,
            );

            let nested_first = revision(&nested_ctx, Hash::default(), "n1", &[]).await;
            let nested_second = revision(&nested_ctx, nested_first, "n2", &[]).await;
            let moved_first = revision(&moved_ctx, Hash::default(), "m1", &[]).await;
            let moved_second = revision(
                &moved_ctx,
                moved_first,
                "m2",
                &[("nested", nested, nested_second)],
            )
            .await;
            let split_first = revision(&split_ctx, Hash::default(), "s1", &[]).await;
            let split_second = revision(&split_ctx, split_first, "s2", &[]).await;
            let split_other = revision(&split_ctx, split_first, "s3", &[]).await;
            let kept_first = revision(&kept_ctx, Hash::default(), "k1", &[]).await;
            let kept_second = revision(&kept_ctx, kept_first, "k2", &[]).await;

            for (context, latest) in [
                (&moved_ctx, moved_first),
                (&nested_ctx, nested_first),
                (&split_ctx, split_other),
                (&kept_ctx, kept_first),
            ] {
                branch::store_latest(
                    context.clone(),
                    branch,
                    Hash::default(),
                    latest,
                    BranchLatestStatus::Divergent,
                )
                .await
                .expect("storing the latest");
            }
            let synced_from = revision(
                &parent,
                Hash::default(),
                "p1",
                &[
                    ("a", moved, moved_first),
                    ("b", moved, moved_first),
                    ("split", split, split_first),
                    ("kept", kept, kept_second),
                ],
            )
            .await;
            let synced_to = revision(
                &parent,
                Hash::default(),
                "p2",
                &[
                    ("a", moved, moved_second),
                    ("b", moved, moved_second),
                    ("split", split, split_second),
                    ("kept", kept, kept_second),
                ],
            )
            .await;

            advance_link_latests(
                &parent,
                in_memory::revision_state(&parent, synced_from).await,
                in_memory::revision_state(&parent, synced_to).await,
                branch,
            )
            .await;

            let recorded = async |context: &Arc<RepositoryContext>| {
                (
                    branch::load_latest(context.clone(), branch)
                        .await
                        .expect("the latest"),
                    branch::load_latest_divergent(context.clone(), branch)
                        .await
                        .expect("the latest status"),
                    branch::load_stored_last_sync(context.clone(), branch).await,
                )
            };
            assert_eq!(
                [
                    recorded(&moved_ctx).await,
                    recorded(&nested_ctx).await,
                    recorded(&split_ctx).await,
                    recorded(&kept_ctx).await,
                ],
                [
                    (moved_second, false, moved_second),
                    (nested_second, false, nested_second),
                    (split_other, true, Hash::default()),
                    (kept_first, true, Hash::default()),
                ]
            );
        })
        .await;
}
