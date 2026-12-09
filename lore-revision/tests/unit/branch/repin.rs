// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A staged state rebased onto the revision a branch create stores to repin links takes the hashes
//! that revision gives the directories above the moved links, so its next commit holds every
//! directory at the hash its children derive.

use std::sync::Arc;

use lore_base::types::Address;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::state::Content;
use lore_revision::state::Mark;
use lore_revision::state::Rewrite;
use lore_revision::state::State;

use crate::dirty_move_fixture::assert_addresses;
use crate::dirty_move_fixture::committed;
use crate::dirty_move_fixture::dirty_moved;
use crate::dirty_move_fixture::node_id_at;
use crate::dirty_move_fixture::node_of;
use crate::dirty_move_fixture::restaged;
use crate::dirty_move_fixture::stage_path;
use crate::dirty_move_fixture::staged_moved;
use crate::dirty_move_fixture::tree_paths;
use crate::dirty_move_fixture::with_instance;
use crate::dirty_move_fixture::written;
use crate::helper::TestRepository;
use crate::helper::test_commit;

/// What the working tree stages before the repin.
#[derive(Clone, Copy, Debug)]
enum Staged {
    /// A file added at the root, nothing below `deps`.
    Beside,
    /// A change to a file below `deps`.
    Below,
    /// A file added at the root, with `deps` moved to `moved` in the working tree alone.
    BesideDirtyMoved,
    /// The move of `deps` to `moved`.
    Moved,
}

impl Staged {
    /// Stages the case in the working tree, answering the staged state and the path of
    /// `deps/sub/a.txt` in it.
    async fn stage(self, instance: &TestRepository) -> (Arc<State>, &'static str) {
        match self {
            Staged::Beside => {
                written(instance, &["added.txt"]);
                (stage_path(instance, "added.txt").await, "deps/sub/a.txt")
            }
            Staged::Below => (restaged(instance, "deps/b.txt").await, "deps/sub/a.txt"),
            Staged::BesideDirtyMoved => {
                written(instance, &["added.txt"]);
                stage_path(instance, "added.txt").await;
                (
                    dirty_moved(instance, "deps", "moved").await,
                    "moved/sub/a.txt",
                )
            }
            Staged::Moved => (
                staged_moved(instance, "deps", "moved").await,
                "moved/sub/a.txt",
            ),
        }
    }
}

/// Gives `file` in `state` the content `content` holds, as a repin gives a link node another pin.
async fn repoint(instance: &TestRepository, state: &State, file: NodeID, content: &Node) {
    let content = Content {
        mode: content.mode,
        size: content.size,
        address: Address {
            hash: content.address.hash,
            ..Address::default()
        },
    };
    state
        .node_rewrite(&instance.repository, file, &content, Rewrite::Plain)
        .await
        .expect("the repoint");
}

/// Repins `deps/sub/a.txt` in a revision on top of the current one, with `staged` staged beside,
/// as a branch create does, and commits the rebased staged state, answering the commit.
async fn commit_after_repin(instance: &TestRepository, staged: Staged) -> Arc<State> {
    let base = committed(instance, &["deps/sub/a.txt", "deps/b.txt", "top.txt"]).await;
    let (state_staged, staged_path) = staged.stage(instance).await;
    let current = State::deserialize(instance.repository.clone(), base.revision())
        .await
        .expect("the current state");
    let (_, branch) = lore_revision::instance::load_current_anchor_boxed(&instance.repository)
        .await
        .expect("the current anchor");

    let source = node_id_at(instance, &current, "deps/b.txt").await;
    let content = node_of(instance, &current, source).await;
    let file = node_id_at(instance, &current, "deps/sub/a.txt").await;
    repoint(instance, &current, file, &content).await;
    current
        .node_mark(
            &instance.repository,
            file,
            Mark::staged(NodeFlags::Staged, true),
        )
        .await
        .expect("the mark");
    let staged_file = node_id_at(instance, &state_staged, staged_path).await;
    repoint(instance, &state_staged, staged_file, &content).await;
    let (head, staged_revision) = lore_revision::branch::test_util::store_repinned_states(
        &instance.repository,
        &instance.write_token,
        branch,
        (&current, Some(&state_staged)),
        base.revision(),
    )
    .await
    .expect("the repin revision");

    lore_revision::instance::store_staged_anchor(
        &instance.repository,
        staged_revision.expect("the rebased staged state"),
    )
    .await
    .expect("the staged anchor");
    lore_revision::branch::store_latest(
        instance.repository.clone(),
        branch,
        base.revision(),
        head,
        BranchLatestStatus::Divergent,
    )
    .await
    .expect("the branch latest");
    lore_revision::instance::store_current_anchor(&instance.repository, head)
        .await
        .expect("the current anchor");
    test_commit(instance, "Commit the staged state").await
}

#[tokio::test]
async fn the_commit_of_a_rebased_stage_holds_every_directory_at_its_derived_hash() {
    for staged in [
        Staged::Beside,
        Staged::Below,
        Staged::BesideDirtyMoved,
        Staged::Moved,
    ] {
        with_instance(|instance| async move {
            let commit = commit_after_repin(&instance, staged).await;
            let held = tree_paths(&instance, &commit).await;
            assert_addresses(&instance, &commit, &held).await;
        })
        .await;
    }
}
