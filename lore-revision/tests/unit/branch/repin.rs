// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A staged state rebased onto the revision a branch create stores to repin links takes the hashes
//! that revision gives the directories above the moved links, so its next commit holds every
//! directory at the hash its children derive. A linked repository's staged states are rebased the
//! same way.

use std::sync::Arc;

use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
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
use crate::helper::in_memory;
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
    let (head, restaged) = lore_revision::branch::test_util::store_repinned_states(
        &instance.repository,
        &instance.write_token,
        branch,
        (&current, &[state_staged]),
        base.revision(),
    )
    .await
    .expect("the repin revision");

    lore_revision::instance::store_staged_anchor(
        &instance.repository,
        restaged[0].expect("the rebased staged state"),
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

/// A state of `holder` built on `base` by adding a file `name`, with `parents`.
async fn staged_on(
    holder: &Arc<RepositoryContext>,
    base: Hash,
    name: &str,
    parents: [Hash; 2],
) -> Arc<State> {
    let state = in_memory::revision_state(holder, base).await;
    let file = in_memory::file(name);
    in_memory::add(&state, holder.clone(), ROOT_NODE, file, name).await;
    state.set_revision_number(0);
    state.set_parent_self(parents[0]);
    state.set_parent_other(parents[1]);
    let staged = state
        .serialize(holder.clone(), &in_memory::token())
        .await
        .expect("storing the staged state");
    State::deserialize_staged(holder.clone(), staged, base)
        .await
        .expect("the staged state")
}

/// The node `state` holds at `deps`.
async fn deps_of(holder: &Arc<RepositoryContext>, state: &State) -> Node {
    let deps = state
        .find_node_link(holder.clone(), "deps")
        .await
        .expect("deps resolves");
    state
        .node(holder.clone(), deps.node)
        .await
        .expect("deps reads")
}

/// The repin of a revision's links rebases every state staged on it, a merge of another revision
/// and a merge of diverged history, which holds it as the second parent, among them: each takes the
/// repin revision as its first parent and keeps the revision it merges as its second, holds the
/// link on the new branch at the pin it moved to, and holds the directory above the link at the
/// hash the repin revision gives it, staging nothing there.
#[tokio::test]
async fn every_state_staged_on_a_repinned_revision_is_rebased_onto_it() {
    in_memory::run(async |holder| {
        let nested = RepositoryId::from([2; 16]);
        let (pin, moved) = (Hash::from_u64(7), Hash::from_u64(8));
        let link = [("deps/nested", in_memory::Linked::Link(nested, pin))];
        let base = in_memory::linked_revision_storing(&holder, holder.id, &link).await;
        let (none, merged) = (Hash::default(), Hash::from_u64(9));
        let staged = [
            staged_on(&holder, base, "first.txt", [base, none]).await,
            staged_on(&holder, base, "second.txt", [base, none]).await,
            staged_on(&holder, base, "merge.txt", [base, merged]).await,
            staged_on(&holder, base, "reconciling.txt", [merged, base]).await,
        ];

        let (head, restaged) = lore_revision::branch::test_util::repin_links_to(
            &holder,
            &in_memory::token(),
            BranchId::from([4; 16]),
            (&in_memory::revision_state(&holder, base).await, &staged),
            nested,
            (pin, moved),
        )
        .await
        .expect("the links are repinned");

        assert_ne!(head, base);
        let repinned = in_memory::revision_state(&holder, head).await;
        assert_eq!(repinned.parent_self(), base);
        let rehashed = deps_of(&holder, &repinned).await.address.hash;
        assert_eq!(restaged.len(), staged.len());
        for (restaged, other) in restaged.into_iter().zip([none, none, merged, merged]) {
            let restaged = restaged.expect("each staged state is rebased");
            let restaged = in_memory::revision_state(&holder, restaged).await;
            assert_eq!(restaged.parents(), [head, other]);
            let rows = restaged
                .link_list(holder.clone())
                .await
                .expect("the links are listed");
            assert_eq!(rows.len(), 1);
            assert!(rows[0].is_tracking());
            assert_eq!(rows[0].signature, moved);
            let deps = deps_of(&holder, &restaged).await;
            assert!(!deps.is_staged());
            assert_eq!(deps.address.hash, rehashed);
        }
    })
    .await;
}
