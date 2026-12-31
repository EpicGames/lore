// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The caught-up check: the relation of a branch's history of a file to the file's chain latest,
//! and the hops the walk takes to find it, over linear history, merges on either side, a merge
//! whose tree was built from its other parent, a deleted file's tombstone, revisions the store no
//! longer holds, and a batch of entries. Also the walk of a history line that a tombstone's
//! deletion walk shares with a merge's.

use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::lock::causal::Kept;
use lore_revision::lock::causal::Latest;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFileMetadata;
use lore_revision::node::NodeFileMetadataBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::node::node_to_file_metadata;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::DEFAULT_HISTORY_WALK_CONCURRENCY;
use lore_revision::revision::caught_up::CONCLUSION_HOP_BUDGET;
use lore_revision::revision::caught_up::CaughtUpWalk;
use lore_revision::revision::caught_up::HELD_BLOCKS;
use lore_revision::revision::caught_up::HELD_STATES;
use lore_revision::revision::caught_up::HOP_BUDGET;
use lore_revision::revision::caught_up::Presence;
use lore_revision::revision::caught_up::Relation;
use lore_revision::revision::caught_up::WalkEntry;
use lore_revision::revision::caught_up::Walked;
use lore_revision::revision::caught_up::descending_producer;
use lore_revision::revision::caught_up::relation_without_walk;
use lore_revision::revision::deletions::Carried;
use lore_revision::revision::deletions::LOOKUPS;
use lore_revision::revision::deletions::LineWalks;
use lore_revision::revision::deletions::SoughtDeletion;
use lore_revision::revision::deletions::carried;
use lore_revision::revision::deletions::walk_line;
use lore_revision::revision::last_modified::ProducingRevision;
use lore_revision::revision::last_modified::producing_revision;
use lore_revision::runtime::Cancellation;
use lore_revision::state::NameChange;
use lore_revision::state::State;
use lore_storage::hash::hash_slice;

use super::fast_forward_merge::fast_forward_merge;
use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::first_parent_history;
use super::instance::merge_branch;
use super::instance::node_at;
use super::instance::node_id_at;
use super::instance::revision_state;
use super::instance::run;
use super::instance::start_merge;
use super::instance::switch_to;
use super::last_modified::carried_by;
use super::last_modified::merge_taking;
use super::last_modified::number_of;
use super::last_modified::produced_at;
use super::resolve::cancelled_by;
use crate::helper::in_memory;
use crate::helper::in_memory::add;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::commit as commit_in_memory;
use crate::helper::in_memory::directory;
use crate::helper::in_memory::file;
use crate::helper::in_memory::file as file_named;
use crate::helper::in_memory::history;
use crate::helper::in_memory::modify;
use crate::helper::in_memory::revision_state as state_of;
use crate::helper::in_memory::run as in_memory_run;
use crate::helper::in_memory::token;
use crate::helper::in_memory::with_history;
use crate::helper::in_place;
use crate::helper::test_store_create;
use crate::paged_remote::counted_stores_over;

/// The file whose chain the tests check.
const F: &str = "Art/f.bin";

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 3] = [F, "Dir/a.txt", "Top.txt"];

/// A chain latest produced by `revision` with `content`.
fn chain(revision: Hash, content: Hash) -> Latest {
    Latest {
        revision,
        content,
        deleted: None,
        off_protocol: None,
        kept: Kept::No,
    }
}

/// The chain latest of `path` concluded at `revision`, which produced its content there.
async fn chain_at(instance: &Instance, revision: Hash, path: &str) -> Latest {
    chain(
        revision,
        node_at(instance, revision, path).await.address.hash,
    )
}

/// A content no revision holds.
fn elsewhere() -> Hash {
    hash_slice(b"content no revision holds")
}

/// The file ID of `path` in `revision`.
async fn file_id(instance: &Instance, revision: Hash, path: &str) -> Context {
    node_at(instance, revision, path).await.address.context
}

/// Walks one entry with `walk`.
async fn walk_entry(mut walk: CaughtUpWalk, entry: WalkEntry) -> Relation {
    let mut results = Vec::new();
    walk.walk(&mut [entry], &mut results)
        .await
        .expect("Failed to walk");
    assert_eq!(results.len(), 1);
    results[0].relation
}

/// Walks one entry from `latest` with `budget`.
async fn walk_one(
    repository: &Arc<RepositoryContext>,
    latest: Arc<State>,
    entry: WalkEntry,
    budget: u32,
) -> Relation {
    walk_entry(
        CaughtUpWalk::new(repository.clone(), latest).with_budget(budget),
        entry,
    )
    .await
}

/// Walks one entry from `latest`, taking its delta for one too large to read.
async fn walk_one_oversized(
    repository: &Arc<RepositoryContext>,
    latest: Arc<State>,
    entry: WalkEntry,
) -> Relation {
    walk_entry(
        CaughtUpWalk::new(repository.clone(), latest).with_oversized_delta(),
        entry,
    )
    .await
}

/// The entry of the file `file`, at `path` in `latest` where that holds it, against `chain`.
async fn entry_at(
    instance: &Instance,
    latest: Hash,
    path: &str,
    file: Context,
    chain: Latest,
) -> WalkEntry {
    let state = revision_state(instance, latest).await;
    let presence = match node_id_at(instance, latest, path).await {
        Ok(node) => {
            let held = state
                .node(instance.repository.clone(), node)
                .await
                .expect("Failed to read the node");
            if held.address.context == file {
                Presence::Held {
                    node,
                    content: held.address.hash,
                }
            } else {
                Presence::Removed {
                    path: path.to_string(),
                }
            }
        }
        Err(_) => Presence::Removed {
            path: path.to_string(),
        },
    };
    WalkEntry {
        index: 7,
        file,
        presence,
        latest: chain,
    }
}

/// The relation of the file `file`, at `path` in `latest` where that holds it, to `chain`.
async fn relation_with(
    instance: &Instance,
    latest: Hash,
    path: &str,
    file: Context,
    chain: Latest,
    budget: u32,
) -> Relation {
    let entry = entry_at(instance, latest, path, file, chain).await;
    let state = revision_state(instance, latest).await;
    walk_one(&instance.repository, state, entry, budget).await
}

async fn relation(
    instance: &Instance,
    latest: Hash,
    path: &str,
    file: Context,
    chain: Latest,
) -> Relation {
    relation_with(instance, latest, path, file, chain, HOP_BUDGET).await
}

/// A line of edits of [`F`] on the main branch, and beside each revision of it, a revision of a
/// branch made there that edits [`F`] too.
struct Edits {
    /// The revision before the edits, and each edit.
    revisions: Vec<Hash>,
    /// For each of `revisions` but the last, the edit of a branch made on it, numbered as the
    /// next of `revisions` is and outside the main branch's history.
    sides: Vec<Hash>,
}

/// An edit of [`F`] on a new branch made at the current revision, answering it; the instance
/// returns to the main branch. Boxed, so that a test's future doesn't nest the branch commands'.
fn side_edit<'a>(instance: &'a Instance, name: &'a str) -> BoxFuture<'a, Hash> {
    async move {
        create_branch(instance, name).await;
        let side = commit_edits(instance, &[Edit::Write(F, "side")], "Side").await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        side
    }
    .boxed()
}

/// Commits `count` edits of [`F`] on the main branch, with a [side edit](side_edit) before each.
/// Boxed, as [`side_edit`] is.
fn edits_of_f(instance: &Instance, count: usize) -> BoxFuture<'_, Edits> {
    async move { edits_of_f_unboxed(instance, count).await }.boxed()
}

async fn edits_of_f_unboxed(instance: &Instance, count: usize) -> Edits {
    let mut edits = Edits {
        revisions: vec![current(instance).await],
        sides: Vec::with_capacity(count),
    };
    for edit in 0..count {
        edits
            .sides
            .push(side_edit(instance, &format!("side{edit}")).await);
        let content: &'static str = Box::leak(format!("edit {edit}").into_boxed_str());
        edits
            .revisions
            .push(commit_edits(instance, &[Edit::Write(F, content)], "Edit").await);
    }
    edits
}

/// On a branch without merges, a chain `d` edits back is caught up at 0 and ahead `d` hops, and a
/// chain numbered as that edit is, produced on another branch, is behind at `d` hops: the line
/// ends, without comparing it, at the first revision it reaches numbered below the chain revision.
#[tokio::test(flavor = "multi_thread")]
async fn every_depth_answers_the_relation_and_denies_at_its_depth() {
    run("caught_up_every_depth", &TREE, |instance| async move {
        let Edits { revisions, sides } = edits_of_f(&instance, 6).await;
        let file = file_id(&instance, revisions[0], F).await;
        for latest in 1..revisions.len() {
            for depth in 0..latest {
                let produced = revisions[latest - depth];
                let at = chain_at(&instance, produced, F).await;
                let expected = if depth == 0 {
                    Relation::CaughtUp
                } else {
                    Relation::Ahead { hops: depth as u32 }
                };
                assert_eq!(
                    relation(&instance, revisions[latest], F, file, at).await,
                    expected,
                    "latest {latest}, depth {depth}"
                );
                assert_eq!(
                    relation(
                        &instance,
                        revisions[latest],
                        F,
                        file,
                        chain_at(&instance, sides[latest - depth - 1], F).await
                    )
                    .await,
                    Relation::Behind { hops: depth as u32 },
                    "latest {latest}, depth {depth}"
                );
            }
        }
    })
    .await;
}

/// A latest revision that left the file alone holds the content of the revision that last
/// modified it, which the walk passes without counting a hop.
#[tokio::test(flavor = "multi_thread")]
async fn a_latest_revision_that_left_the_file_alone_counts_no_hop_for_it() {
    run("caught_up_left_alone", &TREE, |instance| async move {
        let Edits { revisions, sides } = edits_of_f(&instance, 3).await;
        let file = file_id(&instance, revisions[0], F).await;
        let latest = commit_edits(&instance, &[Edit::Write("Top.txt", "other")], "Other").await;
        assert_eq!(
            relation(
                &instance,
                latest,
                F,
                file,
                chain_at(&instance, revisions[3], F).await
            )
            .await,
            Relation::CaughtUp
        );
        assert_eq!(
            relation(
                &instance,
                latest,
                F,
                file,
                chain_at(&instance, revisions[1], F).await
            )
            .await,
            Relation::Ahead { hops: 2 }
        );
        assert_eq!(
            relation(
                &instance,
                latest,
                F,
                file,
                chain_at(&instance, sides[1], F).await
            )
            .await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// A walk takes at most its budget of hops: a chain within it is found, one past it is
/// indeterminate, and a branch whose line ends within it, below a chain produced on another
/// branch, is behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_past_its_budget_is_indeterminate() {
    run("caught_up_budget", &TREE, |instance| async move {
        let Edits { revisions, sides } = edits_of_f(&instance, 6).await;
        let file = file_id(&instance, revisions[0], F).await;
        let latest = revisions[6];
        assert_eq!(
            relation_with(
                &instance,
                latest,
                F,
                file,
                chain_at(&instance, revisions[3], F).await,
                3
            )
            .await,
            Relation::Ahead { hops: 3 }
        );
        assert_eq!(
            relation_with(
                &instance,
                latest,
                F,
                file,
                chain_at(&instance, revisions[2], F).await,
                3
            )
            .await,
            Relation::Indeterminate { hops: 3 }
        );
        assert_eq!(
            relation_with(
                &instance,
                latest,
                F,
                file,
                chain_at(&instance, sides[2], F).await,
                3
            )
            .await,
            Relation::Behind { hops: 3 }
        );
    })
    .await;
}

/// `revision` stored again with `parents` as its parents.
async fn with_parents(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    [first, other]: [Hash; 2],
) -> Hash {
    rewired(repository, revision, |state| {
        state.set_parent_self(first);
        state.set_parent_other(other);
    })
    .await
}

/// The address of `content` under the file ID of `like`.
pub(super) fn holding(like: lore_revision::node::Node, content: &str) -> Address {
    Address {
        hash: hash_slice(content.as_bytes()),
        context: like.address.context,
    }
}

/// Three revisions of a file on one branch in memory, each with its own content: the file node
/// and the revisions.
pub(super) async fn three_edits(
    repository: &Arc<RepositoryContext>,
) -> (NodeID, [Hash; 3], Context) {
    let branch = branch_id();
    let state = State::new();
    let f = file("f.bin");
    let node = add(&state, repository.clone(), ROOT_NODE, f, "f.bin").await;
    let first = commit_in_memory(repository, &state, Hash::default(), branch).await;
    let state = state_of(repository, first).await;
    modify(
        &state,
        repository,
        node,
        holding(f, "second"),
        NodeFlags::StagedModify,
    )
    .await;
    let second = commit_in_memory(repository, &state, first, branch).await;
    let state = state_of(repository, second).await;
    modify(
        &state,
        repository,
        node,
        holding(f, "third"),
        NodeFlags::StagedModify,
    )
    .await;
    let third = commit_in_memory(repository, &state, second, branch).await;
    (node, [first, second, third], f.address.context)
}

/// The held entry of `node` at `latest`.
async fn held_entry(
    repository: &Arc<RepositoryContext>,
    latest: &State,
    node: NodeID,
    file: Context,
    chain: Latest,
) -> WalkEntry {
    let content = latest
        .node(repository.clone(), node)
        .await
        .expect("Failed to read the node")
        .address
        .hash;
    WalkEntry {
        index: 0,
        file,
        presence: Presence::Held { node, content },
        latest: chain,
    }
}

/// A history entry that records the file added without a merge ends its line there, though the
/// node's history goes on: the walk compares that revision and reads no history before it. A
/// latest revision that added the file without a merge is behind with no hop, whatever the node's
/// history there records of a file that had its ID before, whether the walk reads its delta or
/// takes it for one too large to read.
#[tokio::test]
async fn a_line_ends_at_the_revision_that_added_the_file_without_a_merge() {
    in_memory_run(|repository| async move {
        let (node, [first, second, third], file) = three_edits(&repository).await;
        let latest = with_history(&repository, third, node, |history| {
            history.action[0] = FileAction::Add as u16;
            history.flags[0] = 0;
        })
        .await;
        assert_eq!(history(&repository, second, node).await.revision[0], first);
        let state = state_of(&repository, latest).await;
        let first_content = state_of(&repository, first)
            .await
            .node(repository.clone(), node)
            .await
            .expect("Failed to read the node")
            .address
            .hash;
        let entry = held_entry(&repository, &state, node, file, chain(first, first_content)).await;
        assert_eq!(
            walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
            Relation::Behind { hops: 1 }
        );

        let unmarked = state_of(&repository, third).await;
        let entry = held_entry(
            &repository,
            &unmarked,
            node,
            file,
            chain(first, first_content),
        )
        .await;
        assert_eq!(
            walk_one(&repository, unmarked, entry, HOP_BUDGET).await,
            Relation::Ahead { hops: 2 }
        );

        let added = with_history(&repository, first, node, |history| {
            history.revision[0] = hash_slice(b"a pruned revision");
            history.node[0] = node;
        })
        .await;
        let state = state_of(&repository, added).await;
        let entry = held_entry(
            &repository,
            &state,
            node,
            file,
            chain(hash_slice(b"another pruned revision"), elsewhere()),
        )
        .await;
        assert_eq!(
            walk_one(&repository, state.clone(), entry.clone(), HOP_BUDGET).await,
            Relation::Behind { hops: 0 }
        );
        assert_eq!(
            walk_one_oversized(&repository, state, entry).await,
            Relation::Behind { hops: 0 }
        );

        let parent = state_of(&repository, third).await;
        let like = file_named("g.bin");
        let added_node = add(&parent, repository.clone(), ROOT_NODE, like, "g.bin").await;
        let fourth = commit_in_memory(&repository, &parent, third, branch_id()).await;
        let added = with_history(&repository, fourth, added_node, |history| {
            history.revision[0] = hash_slice(b"a pruned revision");
            history.node[0] = added_node;
        })
        .await;
        let state = state_of(&repository, added).await;
        let entry = held_entry(
            &repository,
            &state,
            added_node,
            like.address.context,
            chain(hash_slice(b"another pruned revision"), elsewhere()),
        )
        .await;
        assert_eq!(
            walk_one(&repository, state.clone(), entry.clone(), HOP_BUDGET).await,
            Relation::Behind { hops: 0 }
        );
        assert_eq!(
            walk_one_oversized(&repository, state, entry).await,
            Relation::Behind { hops: 0 }
        );
    })
    .await;
}

/// A line ends at the first revision it reaches numbered below the chain revision's number
/// without comparing it, so that revision holding the chain's content counts for nothing: the
/// branch is behind. The chain's file goes X, Y and back to X, so the chain revision is the third
/// with content X; a branch made at the first changes another file twice, edits the file to Y in a
/// revision numbered above the third, and changes the other file again, so its walk meets X at
/// the first, numbered below the third, under a revision at or above the bound that holds Y.
/// Where the store no longer holds the chain revision, no number bounds the walk, which goes down
/// to the first revision, where X counts for nothing either, as a copy of the chain's bytes counts
/// nowhere: behind.
#[tokio::test]
async fn a_line_ends_below_the_chain_revision_though_it_holds_the_chain_content() {
    in_memory_run(|repository| async move {
        let like = file("f.bin");
        let other = file("g.bin");
        let state = State::new();
        let node = add(&state, repository.clone(), ROOT_NODE, like, "f.bin").await;
        let other_node = add(&state, repository.clone(), ROOT_NODE, other, "g.bin").await;
        let x = commit_in_memory(&repository, &state, Hash::default(), branch_id()).await;
        let chained = branch_id();
        let y = commit_editing(&repository, x, (node, like), "y", chained).await;
        let back = state_of(&repository, y).await;
        modify(
            &back,
            &repository,
            node,
            like.address,
            NodeFlags::StagedModify,
        )
        .await;
        let x_again = commit_in_memory(&repository, &back, y, chained).await;
        let forked = branch_id();
        let mut parent = x;
        for content in ["g once", "g twice"] {
            parent =
                commit_editing(&repository, parent, (other_node, other), content, forked).await;
        }
        let holding_y = commit_editing(&repository, parent, (node, like), "y", forked).await;
        let latest = commit_editing(
            &repository,
            holding_y,
            (other_node, other),
            "g again",
            forked,
        )
        .await;
        let number = async |revision| state_of(&repository, revision).await.revision_number();
        assert!(number(x).await < number(x_again).await);
        assert!(number(holding_y).await > number(x_again).await);
        let x_content = content_at(&repository, x_again, node).await;
        assert_eq!(content_at(&repository, x, node).await, x_content);
        assert_eq!(
            content_at(&repository, holding_y, node).await,
            content_at(&repository, y, node).await
        );
        let latest = state_of(&repository, latest).await;
        let entry = held_entry(
            &repository,
            &latest,
            node,
            like.address.context,
            chain(x_again, x_content),
        )
        .await;
        assert_eq!(
            walk_one(&repository, latest.clone(), entry, HOP_BUDGET).await,
            Relation::Behind { hops: 0 }
        );
        let pruned = hash_slice(b"a pruned revision");
        let entry = held_entry(
            &repository,
            &latest,
            node,
            like.address.context,
            chain(pruned, x_content),
        )
        .await;
        assert_eq!(
            walk_one(&repository, latest, entry, HOP_BUDGET).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// Where [`F`] sits once a branch renamed it.
const RENAMED: &str = "Art/renamed.bin";

/// The content from before a revert carried above the chain revision by a revision that only
/// carried it: the main branch edits [`F`] to X, then to Y, and a revert brings back X, which the
/// chain names. A branch made at X changes another file and then makes the revision `carry`
/// commits, numbered as the revert is, after which F is at `path`; a branch made at Y merges it.
/// Answers the merge, F's file ID and the chain. Boxed, as [`side_edit`] is.
fn undone_under_a_carry<'a>(
    instance: &'a Instance,
    carry: for<'b> fn(&'b Instance) -> BoxFuture<'b, Hash>,
    path: &'static str,
) -> BoxFuture<'a, (Hash, Context, Latest)> {
    async move {
        let x = commit_edits(instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(instance, x, F).await;
        create_branch(instance, "carrier").await;
        commit_edits(instance, &[Edit::Write("Top.txt", "carrier")], "Other").await;
        let carried = carry(instance).await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        let y = commit_edits(instance, &[Edit::Write(F, "y")], "Y").await;
        create_branch(instance, "undone").await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        let reverted = commit_edits(instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(instance, "undone").await;
        assert!(
            merge_branch(instance, "carrier").await,
            "the merge committed"
        );
        let merged = current(instance).await;
        let number = async |revision| revision_state(instance, revision).await.revision_number();
        assert!(number(carried).await >= number(reverted).await);
        let at = chain_at(instance, reverted, F).await;
        assert_eq!(at.content, node_at(instance, x, F).await.address.hash);
        assert_eq!(
            node_at(instance, carried, path).await.address.hash,
            at.content
        );
        assert_eq!(
            node_at(instance, merged, path).await.address.hash,
            node_at(instance, y, F).await.address.hash
        );
        (merged, file, at)
    }
    .boxed()
}

/// Renames [`F`] to [`RENAMED`] in a revision of its own.
fn rename_f(instance: &Instance) -> BoxFuture<'_, Hash> {
    commit_edits(instance, &[Edit::Move(F, RENAMED)], "Rename").boxed()
}

/// Merges into the current branch a branch made at its branch point that renames [`F`] to
/// [`RENAMED`], so that the merge keeps its first side's content for the file.
fn merge_a_rename(instance: &Instance) -> BoxFuture<'_, Hash> {
    async move {
        let at = current(instance).await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        let made = current(instance).await;
        create_branch(instance, "renamer").await;
        rename_f(instance).await;
        switch_to(instance, "carrier").await;
        assert_eq!(made, revision_state(instance, at).await.parents()[0]);
        assert!(
            merge_branch(instance, "renamer").await,
            "the merge committed"
        );
        current(instance).await
    }
    .boxed()
}

/// A rename numbered at or above the chain revision carries content from before a revert, and the
/// walk goes past it to the edit that produced that content, below the bound: the branch that
/// merged the rename into the edit the revert undid is behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_above_the_bound_lifts_no_content_from_before_a_revert() {
    run("caught_up_carried_rename", &TREE, |instance| async move {
        let (merged, file, at) = undone_under_a_carry(&instance, rename_f, RENAMED).await;
        assert_eq!(
            relation(&instance, merged, RENAMED, file, at).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// Gives [`F`] the executable bit in a revision of its own.
#[cfg(unix)]
fn chmod_f(instance: &Instance) -> BoxFuture<'_, Hash> {
    commit_edits(instance, &[Edit::Chmod(F, true)], "Mode").boxed()
}

/// A mode change numbered at or above the chain revision carries content from before a revert, as
/// a rename does: the branch that merged it into the edit the revert undid is behind.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_mode_change_above_the_bound_lifts_no_content_from_before_a_revert() {
    run("caught_up_carried_mode", &TREE, |instance| async move {
        let (merged, file, at) = undone_under_a_carry(&instance, chmod_f, F).await;
        assert_eq!(
            relation(&instance, merged, F, file, at).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// A merge numbered at or above the chain revision that kept its first side's content, content
/// from before a revert, only carried it: the walk goes past it, and both its lines end below the
/// bound, so the branch that merged it into the edit the revert undid is behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_kept_its_first_side_lifts_no_content_from_before_a_revert() {
    run("caught_up_carried_merge", &TREE, |instance| async move {
        let (merged, file, at) = undone_under_a_carry(&instance, merge_a_rename, RENAMED).await;
        assert_eq!(
            relation(&instance, merged, RENAMED, file, at).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// A rename on top of the chain's content, which an edit at the bound produced, only carried it:
/// the walk goes past the rename and finds the edit one hop later, ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_over_the_chain_content_is_ahead_at_the_edit_under_it() {
    run("caught_up_rename_ahead", &TREE, |instance| async move {
        let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(&instance, x, F).await;
        create_branch(&instance, "renamer").await;
        rename_f(&instance).await;
        let latest = commit_edits(&instance, &[Edit::Write(RENAMED, "z")], "Z").await;
        assert_eq!(
            relation(
                &instance,
                latest,
                RENAMED,
                file,
                chain_at(&instance, x, F).await
            )
            .await,
            Relation::Ahead { hops: 2 }
        );
    })
    .await;
}

/// A merge that brought the file in, adding it with the chain's content, settles nothing by that
/// content: the line on the merge's other side reaches the chain's revision, one hop further back,
/// and the branch is ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_added_the_file_holding_the_chain_content_is_ahead() {
    const G: &str = "Art/g.bin";
    run(
        "caught_up_merge_added_ahead",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let added = commit_edits(&instance, &[Edit::Write(G, "concluded")], "Add").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
            assert!(
                merge_branch(&instance, "feature").await,
                "the merge committed"
            );
            let latest = commit_edits(&instance, &[Edit::Write(G, "later")], "Edit").await;
            let file = file_id(&instance, added, G).await;
            assert_eq!(
                relation(
                    &instance,
                    latest,
                    G,
                    file,
                    chain_at(&instance, added, G).await
                )
                .await,
                Relation::Ahead { hops: 2 }
            );
        },
    )
    .await;
}

/// A hop holding the chain's content whose history's first slot names a node block the store no
/// longer holds isn't proven to have changed the content: the line goes on to that slot, which
/// compares revision identity, and finds the chain's revision there a hop later.
#[tokio::test]
async fn a_hop_holding_the_chain_content_over_a_lost_first_slot_block_goes_on_by_identity() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let at = chain(first, content_at(&writer, second, node).await);
        let lost = node_block(&writer, first, NodeBlock::index(node)).await;
        counting.lose_reads_of([lost]);
        let state = state_of(&repository, third).await;
        let entry = held_entry(&repository, &state, node, file, at).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Ahead { hops: 2 }
        );
    })
    .await;
}

/// A hop holding the chain's content settles nothing by it: the line goes on to the chain's
/// revision beneath it, and is ahead. Where the hop's history's first slot names a revision the
/// store no longer holds instead, the line compares that revision by identity and ends with its
/// history unknown, so the walk is indeterminate.
#[tokio::test]
async fn a_line_that_reaches_a_lost_revision_instead_of_the_chain_s_is_indeterminate() {
    in_memory_run(|repository| async move {
        let (node, [first, second, third], file) = three_edits(&repository).await;
        let second_content = content_at(&repository, second, node).await;
        let at = chain(first, second_content);
        let state = state_of(&repository, third).await;
        let entry = held_entry(&repository, &state, node, file, at).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Ahead { hops: 2 }
        );

        let pruned = hash_slice(b"a pruned revision");
        let second = with_history(&repository, second, node, |history| {
            history.revision[0] = pruned;
        })
        .await;
        let latest = with_history(&repository, third, node, |history| {
            history.revision[0] = second;
        })
        .await;
        let state = state_of(&repository, latest).await;
        let entry = held_entry(&repository, &state, node, file, at).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Indeterminate { hops: 2 }
        );
    })
    .await;
}

/// A hop holding the chain's content over a revision whose node block the store no longer holds
/// settles nothing, and the line goes on past that revision by its identity: behind where the line
/// ends at the revision that added the file without a merge, and where it ends at a revision
/// numbered below the chain revision's number. Another line that reaches the chain's revision
/// still answers ahead.
#[tokio::test]
async fn a_hop_holding_the_chain_content_over_a_lost_first_slot_block_is_behind() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let second_content = content_at(&writer, second, node).await;
        let state = state_of(&writer, first).await;
        let like = state
            .node(writer.clone(), node)
            .await
            .expect("Failed to read the node");
        modify(
            &state,
            &writer,
            node,
            holding(like, "aside"),
            NodeFlags::StagedModify,
        )
        .await;
        let aside = commit_in_memory(&writer, &state, first, branch_id()).await;
        assert_eq!(
            state_of(&writer, aside).await.revision_number(),
            state_of(&writer, second).await.revision_number()
        );
        let merge = with_history(&writer, third, node, |history| {
            history.revision[1] = aside;
            history.node[1] = node;
        })
        .await;
        counting.lose_reads_of([node_block(&writer, first, NodeBlock::index(node)).await]);

        let state = state_of(&repository, third).await;
        let pruned = hash_slice(b"a pruned revision");
        for (at, hops) in [(pruned, 2), (aside, 1)] {
            let entry =
                held_entry(&repository, &state, node, file, chain(at, second_content)).await;
            assert_eq!(
                walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
                Relation::Behind { hops },
                "{at}"
            );
        }
        let state = state_of(&repository, merge).await;
        let entry = held_entry(
            &repository,
            &state,
            node,
            file,
            chain(aside, second_content),
        )
        .await;
        assert!(matches!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Ahead { .. }
        ));
    })
    .await;
}

/// A hop whose revision the store no longer holds is compared by identity: the chain's revision
/// itself is ahead, and another ends the line there with its history unknown, so the walk is
/// indeterminate rather than behind.
#[tokio::test]
async fn a_hop_the_store_no_longer_holds_compares_revision_identity() {
    in_memory_run(|repository| async move {
        let (node, [first, _, third], file) = three_edits(&repository).await;
        let pruned = hash_slice(b"a pruned revision");
        let latest = with_history(&repository, third, node, |history| {
            history.revision[0] = pruned;
        })
        .await;
        let state = state_of(&repository, latest).await;
        let entry = held_entry(&repository, &state, node, file, chain(pruned, elsewhere())).await;
        assert_eq!(
            walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
            Relation::Ahead { hops: 1 }
        );
        let entry = held_entry(&repository, &state, node, file, chain(first, elsewhere())).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Indeterminate { hops: 1 }
        );
    })
    .await;
}

/// A walk for a cancelled call fails as cancelled, and answers no entry.
#[tokio::test]
async fn a_cancelled_walk_fails_as_cancelled() {
    in_memory_run(|repository| async move {
        let (node, [first, _, third], file) = three_edits(&repository).await;
        let state = state_of(&repository, third).await;
        let entry = held_entry(&repository, &state, node, file, chain(first, elsewhere())).await;
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        let err = LORE_CONTEXT
            .scope(
                cancelled_by(cancellation),
                walk.walk(&mut [entry], &mut results),
            )
            .await
            .expect_err("a cancelled walk answers nothing");
        assert!(err.is_cancelled(), "{err:?}");
        assert!(results.is_empty());
    })
    .await;
}

/// A walk of removed entries cancelled while its reads of their tombstones' concluding revisions
/// fill the reads it keeps in flight fails as cancelled, and starts no further read.
#[tokio::test]
async fn a_walk_of_removed_entries_cancelled_part_way_reads_no_further_revision() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, _, third], file) = three_edits(&writer).await;
        let mut revisions = Vec::with_capacity(DEFAULT_HISTORY_WALK_CONCURRENCY + 2);
        let mut parent = third;
        for at in 0..DEFAULT_HISTORY_WALK_CONCURRENCY + 2 {
            let state = state_of(&writer, parent).await;
            let address = Address {
                hash: hash_slice(format!("edit {at}").as_bytes()),
                context: file,
            };
            modify(&state, &writer, node, address, NodeFlags::StagedModify).await;
            parent = commit_in_memory(&writer, &state, parent, branch_id()).await;
            revisions.push(parent);
        }
        let latest = revisions.pop().expect("The latest revision");
        let state = state_of(&repository, latest).await;
        let mut entries: Vec<WalkEntry> = (0u32..)
            .zip(&revisions)
            .map(|(index, &deleted)| WalkEntry {
                index,
                file,
                presence: Presence::Removed {
                    path: "gone.bin".into(),
                },
                latest: Latest {
                    deleted: Some(deleted),
                    ..chain(first, elsewhere())
                },
            })
            .collect();
        for &revision in &revisions {
            counting.count_reads_of(revision);
        }
        counting.hold_reads_of(revisions.iter().copied());
        let cancellation = Cancellation::new();
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        let canceller = release_once_held(
            &counting,
            DEFAULT_HISTORY_WALK_CONCURRENCY,
            Some(cancellation.clone()),
        );
        let walked = LORE_CONTEXT
            .scope(
                cancelled_by(cancellation),
                walk.walk(&mut entries, &mut results),
            )
            .await;
        assert_eq!(
            canceller.await.expect("The canceller failed"),
            DEFAULT_HISTORY_WALK_CONCURRENCY
        );
        let err = walked.expect_err("a cancelled walk answers nothing");
        assert!(err.is_cancelled(), "{err:?}");
        let reads: usize = revisions
            .iter()
            .map(|&revision| counting.reads_of(revision))
            .sum();
        assert_eq!(reads, DEFAULT_HISTORY_WALK_CONCURRENCY);
    })
    .await;
}

/// A walk reads the numbers of the distinct chain revisions its entries name together, not one
/// after the other: both reads are in flight at once before either answers.
#[tokio::test]
async fn a_walk_reads_its_chain_revision_numbers_together() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let state = state_of(&repository, third).await;
        let mut entries = Vec::new();
        for (index, revision) in [first, second].into_iter().enumerate() {
            let mut entry = held_entry(
                &repository,
                &state,
                node,
                file,
                chain(revision, elsewhere()),
            )
            .await;
            entry.index = index as u32;
            entries.push(entry);
        }
        counting.hold_reads_of([first, second]);
        let releaser = release_once_held(&counting, 2, None);
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        walk.walk(&mut entries, &mut results)
            .await
            .expect("Failed to walk");
        assert_eq!(releaser.await.expect("The releaser failed"), 2);
        assert_eq!(results.len(), 2);
    })
    .await;
}

/// On a context that reports a failed local read, a read that fails while the store still holds
/// what it reads fails the walk, rather than ending the line as a revision the store no longer
/// holds, and answers no entry.
#[tokio::test]
async fn a_failed_read_fails_the_walk() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let state = state_of(&repository, third).await;
        let entry = held_entry(&repository, &state, node, file, chain(first, elsewhere())).await;
        counting.fail_reads_of([second]);
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        let err = walk
            .walk(&mut [entry], &mut results)
            .await
            .expect_err("a failed read answers nothing");
        assert!(err.is_disconnected(), "{err:?}");
        assert!(results.is_empty());
    })
    .await;
}

/// A walk whose read of a chain revision's number fails, while the store still holds the revision,
/// fails as the read did and answers no entry.
#[tokio::test]
async fn a_failed_read_of_a_chain_revision_number_fails_the_walk() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, _, third], file) = three_edits(&writer).await;
        let state = state_of(&repository, third).await;
        let entry = held_entry(&repository, &state, node, file, chain(first, elsewhere())).await;
        counting.fail_reads_of([first]);
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        let err = walk
            .walk(&mut [entry], &mut results)
            .await
            .expect_err("a failed read answers nothing");
        assert!(err.is_disconnected(), "{err:?}");
        assert!(results.is_empty());
    })
    .await;
}

/// A revision whose history of a file edited three times names the first and second edits as
/// its two slots, as a merge's does, read through `repository`: its state, the file's entry against
/// content no revision holds at the third edit, and the edits.
async fn merge_hop(
    writer: &Arc<RepositoryContext>,
    repository: &Arc<RepositoryContext>,
) -> (Arc<State>, WalkEntry, [Hash; 3]) {
    let (node, edits, file) = three_edits(writer).await;
    let merge = with_history(writer, edits[2], node, |history| {
        history.revision[1] = edits[0];
        history.node[1] = node;
    })
    .await;
    assert_eq!(history(writer, merge, node).await.revision[0], edits[1]);
    let state = state_of(repository, merge).await;
    let entry = held_entry(repository, &state, node, file, chain(edits[2], elsewhere())).await;
    (state, entry, edits)
}

/// A merge hop whose two slot revisions the walk holds neither of reads both at once, and answers
/// as reading them in turn does.
#[tokio::test]
async fn a_merge_hop_reads_its_two_slot_revisions_together() {
    with_lost_reads(|writer, repository, counting| async move {
        let (state, entry, [first, second, _]) = merge_hop(&writer, &repository).await;
        counting.hold_reads_of([first, second]);
        let releaser = release_once_held(&counting, 2, None);
        let relation = walk_one(&repository, state, entry, HOP_BUDGET).await;
        assert_eq!(releaser.await.expect("The releaser failed"), 2);
        assert_eq!(relation, Relation::Behind { hops: 0 });
    })
    .await;
}

/// A merge hop of a later entry of the node block reads neither slot revision again.
#[tokio::test]
async fn a_merge_hop_reads_each_slot_revision_once_for_its_node_block() {
    with_lost_reads(|writer, repository, counting| async move {
        let (state, entry, [first, second, _]) = merge_hop(&writer, &repository).await;
        counting.count_reads_of(first);
        counting.count_reads_of(second);
        let mut again = entry.clone();
        again.index = 1;
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        walk.walk(&mut [entry, again], &mut results)
            .await
            .expect("Failed to walk");
        assert_eq!(
            results
                .iter()
                .map(|walked| walked.relation)
                .collect::<Vec<_>>(),
            [Relation::Behind { hops: 0 }; 2]
        );
        assert_eq!(
            [counting.reads_of(first), counting.reads_of(second)],
            [1, 1]
        );
    })
    .await;
}

/// A merge hop whose slot revision the store no longer holds compares it by identity, whichever
/// slot it is.
#[tokio::test]
async fn a_merge_hop_compares_a_slot_revision_the_store_no_longer_holds_by_identity() {
    for slot in [0, 1] {
        with_lost_reads(move |writer, repository, counting| async move {
            let (state, entry, edits) = merge_hop(&writer, &repository).await;
            counting.lose_reads_of([edits[slot]]);
            assert_eq!(
                walk_one(&repository, state, entry, HOP_BUDGET).await,
                Relation::Indeterminate { hops: 1 },
                "edit {slot} lost"
            );
        })
        .await;
    }
}

/// A failed read of either slot revision of a merge hop fails the walk, which answers no entry.
#[tokio::test]
async fn a_failed_read_of_either_slot_revision_of_a_merge_hop_fails_the_walk() {
    for failed in [&[0, 1][..], &[0], &[1]] {
        with_lost_reads(move |writer, repository, counting| async move {
            let (state, entry, edits) = merge_hop(&writer, &repository).await;
            counting.fail_reads_of(failed.iter().map(|&slot| edits[slot]));
            let mut walk = CaughtUpWalk::new(repository.clone(), state);
            let mut results = Vec::new();
            let err = walk
                .walk(&mut [entry], &mut results)
                .await
                .expect_err("a failed read fails the walk");
            assert!(err.is_disconnected(), "{failed:?} failed: {err:?}");
            assert!(results.is_empty());
        })
        .await;
    }
}

/// A branch that merged the holder branch's later work holds the chain's content on the merge's
/// other side, and walks ahead, counting the hops above the chain on either line.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_that_merged_later_work_of_the_holder_walks_ahead() {
    run(
        "caught_up_merged_later_work",
        &TREE,
        |instance| async move {
            let base = current(&instance).await;
            let file = file_id(&instance, base, F).await;
            let side = side_edit(&instance, "side").await;
            create_branch(&instance, "holder").await;
            let concluded = commit_edits(&instance, &[Edit::Write(F, "concluded")], "Edit").await;
            commit_edits(&instance, &[Edit::Write(F, "later")], "Edit").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
            assert!(
                merge_branch(&instance, "holder").await,
                "the merge committed"
            );
            let merged = current(&instance).await;

            assert_eq!(
                relation(
                    &instance,
                    merged,
                    F,
                    file,
                    chain_at(&instance, concluded, F).await
                )
                .await,
                Relation::Ahead { hops: 2 }
            );
            assert_eq!(
                relation(
                    &instance,
                    merged,
                    F,
                    file,
                    chain_at(&instance, side, F).await
                )
                .await,
                Relation::Behind { hops: 2 }
            );
        },
    )
    .await;
}

/// A file a merge added from its other side is followed on that side, where the chain was
/// concluded.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_merge_added_is_followed_on_the_side_it_came_from() {
    const G: &str = "Art/g.bin";
    run("caught_up_merge_added", &TREE, |instance| async move {
        create_branch(&instance, "feature").await;
        let concluded = commit_edits(&instance, &[Edit::Write(G, "concluded")], "Add").await;
        commit_edits(&instance, &[Edit::Write(G, "later")], "Edit").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        assert!(
            merge_branch(&instance, "feature").await,
            "the merge committed"
        );
        let merged = current(&instance).await;
        let file = file_id(&instance, concluded, G).await;

        assert_eq!(
            relation(
                &instance,
                merged,
                G,
                file,
                chain_at(&instance, concluded, G).await
            )
            .await,
            Relation::Ahead { hops: 2 }
        );
    })
    .await;
}

/// Stages the merge a diverged sync makes of `fetched`, the main branch's latest a sync fetched,
/// into `local`, the revision the instance stands on.
pub(super) async fn start_diverged_sync(instance: &Instance, local: Hash, fetched: Hash) {
    branch::store_latest(
        instance.repository.clone(),
        instance.main,
        local,
        fetched,
        branch::BranchLatestStatus::Convergent,
    )
    .await
    .expect("Failed to store the fetched latest");
    start_merge(instance, branch::DEFAULT_DEFAULT_NAME, true)
        .await
        .expect("Failed to merge");
    branch::store_latest(
        instance.repository.clone(),
        instance.main,
        fetched,
        local,
        branch::BranchLatestStatus::Divergent,
    )
    .await
    .expect("Failed to store the local latest");
}

/// Commits the merge a diverged sync makes of `fetched` into `local` ([`start_diverged_sync`]),
/// answering it.
pub(super) async fn commit_diverged_sync(instance: &Instance, local: Hash, fetched: Hash) -> Hash {
    start_diverged_sync(instance, local, fetched).await;
    commit(instance, "Merge")
        .await
        .expect("Failed to commit the merge")
}

/// A merge a diverged sync commits builds its tree from its other parent, the local revision, and
/// gives the file the remote line added again another node ID than that line does. The walk reads
/// each revision of the remote line at the node ID its history records, and finds the chain there,
/// without looking any path up.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_built_from_its_other_parent_is_walked_by_the_recorded_node_ids() {
    run("caught_up_rebased_tree", &TREE, |instance| async move {
        create_branch(&instance, "upstream").await;
        commit_edits(&instance, &[Edit::Delete(F)], "Delete").await;
        commit_edits(&instance, &[Edit::Write("Art/extra.txt", "extra")], "Extra").await;
        create_branch(&instance, "side").await;
        let side = commit_edits(&instance, &[Edit::Write(F, "side")], "Side").await;
        switch_to(&instance, "upstream").await;
        let added = commit_edits(&instance, &[Edit::Write(F, "added")], "Add again").await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "edited")], "Edit").await;
        let fetched = commit_edits(&instance, &[Edit::Write(F, "fetched")], "Edit").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let local = commit_edits(&instance, &[Edit::Write("Top.txt", "local")], "Local").await;
        let merged = commit_diverged_sync(&instance, local, fetched).await;
        assert_eq!(
            revision_state(&instance, merged).await.parents(),
            [fetched, local]
        );
        let in_merge = node_id_at(&instance, merged, F)
            .await
            .expect("The merge holds the file");
        let in_fetched = node_id_at(&instance, fetched, F)
            .await
            .expect("The line holds the file");
        assert_ne!(
            in_merge, in_fetched,
            "the file has another node ID in the first parent"
        );
        let file = file_id(&instance, fetched, F).await;

        assert_eq!(
            relation(
                &instance,
                merged,
                F,
                file,
                chain_at(&instance, fetched, F).await
            )
            .await,
            Relation::CaughtUp
        );
        assert_eq!(
            relation(
                &instance,
                merged,
                F,
                file,
                chain_at(&instance, edited, F).await
            )
            .await,
            Relation::Ahead { hops: 1 }
        );
        assert_eq!(
            relation(
                &instance,
                merged,
                F,
                file,
                chain_at(&instance, added, F).await
            )
            .await,
            Relation::Ahead { hops: 2 }
        );
        assert_eq!(
            relation(
                &instance,
                merged,
                F,
                file,
                chain_at(&instance, side, F).await
            )
            .await,
            Relation::Behind { hops: 2 }
        );
    })
    .await;
}

/// A chain latest naming a merge that kept the holder's edit: the main branch edits [`F`] to X,
/// then to Y, and a revert brings back X. A holder branch made at X edits F to Z, numbered below
/// the revert, merges the main branch, keeping Z, and edits F again. Answers the holder's latest
/// edit, F's file ID, and the chain latest naming the merge with Z, marked as `kept` says.
/// Boxed, as [`side_edit`] is.
fn kept_by_a_merge(instance: &Instance, kept: Kept) -> BoxFuture<'_, (Hash, Context, Latest)> {
    async move {
        let x = commit_edits(instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(instance, x, F).await;
        create_branch(instance, "holder").await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(instance, &[Edit::Write(F, "y")], "Y").await;
        let reverted = commit_edits(instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(instance, "holder").await;
        let edited = commit_edits(instance, &[Edit::Write(F, "z")], "Z").await;
        assert!(number_of(instance, edited).await < number_of(instance, reverted).await);
        assert!(
            merge_branch(instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let merged = current(instance).await;
        let z = node_at(instance, edited, F).await.address.hash;
        assert_eq!(node_at(instance, merged, F).await.address.hash, z);
        let later = commit_edits(instance, &[Edit::Write(F, "w")], "W").await;
        (
            later,
            file,
            Latest {
                kept,
                ..chain(merged, z)
            },
        )
    }
    .boxed()
}

/// Against a chain latest naming a merge that kept the holder's edit, marked `kept`, the holder's
/// next edit is ahead: the walk counts the holder's edit, which the file's history at the merge
/// points back to, by its hash, though it is numbered below the merge.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_chain_counts_the_holders_edit_beneath_it() {
    run("caught_up_kept", &TREE, |instance| async move {
        let (later, file, at) = kept_by_a_merge(&instance, Kept::Yes).await;
        let relation = relation(&instance, later, F, file, at).await;
        assert!(matches!(relation, Relation::Ahead { .. }), "{relation:?}");
    })
    .await;
}

/// The same chain latest without the `kept` mark leaves the holder's edit below the bound, as any
/// chain does: the holder's next edit is behind.
#[tokio::test(flavor = "multi_thread")]
async fn an_unmarked_chain_leaves_the_holders_edit_beneath_it_below_the_bound() {
    run("caught_up_unmarked", &TREE, |instance| async move {
        let (later, file, at) = kept_by_a_merge(&instance, Kept::No).await;
        let relation = relation(&instance, later, F, file, at).await;
        assert!(matches!(relation, Relation::Behind { .. }), "{relation:?}");
    })
    .await;
}

/// A branch made from the holder branch at the holder's edit, before the merge that kept it, whose
/// own edit of [`F`] is numbered below the kept chain revision, is behind: its walk ends at that
/// edit, below the bound, and finds the holder's edit only from a hop at or above it.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_chain_leaves_a_branch_from_the_holders_edit_below_the_bound_behind() {
    run("caught_up_kept_below", &TREE, |instance| async move {
        let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(&instance, x, F).await;
        create_branch(&instance, "holder").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        commit_edits(&instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(&instance, "holder").await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        create_branch(&instance, "from-holder").await;
        let later = commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
        switch_to(&instance, "holder").await;
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let merged = current(&instance).await;
        assert!(number_of(&instance, later).await < number_of(&instance, merged).await);
        let z = node_at(&instance, edited, F).await.address.hash;
        let at = Latest {
            kept: Kept::Yes,
            ..chain(merged, z)
        };
        assert_eq!(
            relation(&instance, later, F, file, at).await,
            Relation::Behind { hops: 0 }
        );
    })
    .await;
}

/// The revisions of a merge that kept the holder's edit with a change that only carried the content
/// between them.
struct KeptOverACarry {
    /// The revert, the chain latest the merge's conclusion replaces.
    reverted: Hash,
    edited: Hash,
    carried: Hash,
    merged: Hash,
    /// The latest revision of a branch made at the holder's edit, before the carry, whose own edit
    /// of [`F`] is numbered above the merge.
    early: Hash,
    /// The latest revision of a branch made at the carry, whose own edit of the file is numbered
    /// at or above the merge.
    late: Hash,
    file: Context,
    content: Hash,
}

/// The main branch edits [`F`] to X, then to Y, and a revert brings back X. A holder branch made at
/// X edits F to Z, numbered below the revert; a branch made there changes another file three times
/// and then edits F, above the merge that follows; the holder branch makes the revision `carry`
/// commits, which only carries Z, after which F is at `path`; a branch made there edits the file;
/// and the holder branch merges the main branch, keeping Z. Boxed, as [`side_edit`] is.
fn kept_over_a_carry<'a>(
    instance: &'a Instance,
    carry: for<'b> fn(&'b Instance) -> BoxFuture<'b, Hash>,
    path: &'static str,
) -> BoxFuture<'a, KeptOverACarry> {
    async move {
        let x = commit_edits(instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(instance, x, F).await;
        create_branch(instance, "holder").await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(instance, &[Edit::Write(F, "y")], "Y").await;
        let reverted = commit_edits(instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(instance, "holder").await;
        let edited = commit_edits(instance, &[Edit::Write(F, "z")], "Z").await;
        create_branch(instance, "early").await;
        for round in ["one", "two", "three"] {
            commit_edits(instance, &[Edit::Write("Top.txt", round)], "Other").await;
        }
        let early = commit_edits(instance, &[Edit::Write(F, "w")], "W").await;
        switch_to(instance, "holder").await;
        let carried = carry(instance).await;
        create_branch(instance, "late").await;
        let late = commit_edits(instance, &[Edit::Write(path, "v")], "V").await;
        switch_to(instance, "holder").await;
        assert!(
            merge_branch(instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let merged = current(instance).await;
        let content = node_at(instance, edited, F).await.address.hash;
        assert_eq!(node_at(instance, carried, path).await.address.hash, content);
        assert_eq!(node_at(instance, merged, path).await.address.hash, content);
        assert!(number_of(instance, edited).await < number_of(instance, reverted).await);
        assert!(number_of(instance, early).await > number_of(instance, merged).await);
        assert!(number_of(instance, late).await >= number_of(instance, merged).await);
        KeptOverACarry {
            reverted,
            edited,
            carried,
            merged,
            early,
            late,
            file,
            content,
        }
    }
    .boxed()
}

/// The relation of the file `file`, at `path` in `latest`, to `chain`, and how many times the walk
/// resolved the revisions from `K_c` back to the holder's edit.
async fn relation_resolving(
    instance: &Instance,
    latest: Hash,
    path: &str,
    file: Context,
    chain: Latest,
) -> (Relation, u64) {
    let entry = entry_at(instance, latest, path, file, chain).await;
    let mut walk = CaughtUpWalk::new(
        instance.repository.clone(),
        revision_state(instance, latest).await,
    );
    let mut results = Vec::new();
    walk.walk(&mut [entry], &mut results)
        .await
        .expect("Failed to walk");
    (results[0].relation, walk.edit_resolutions())
}

/// The producing revision of a merge that kept the holder's edit over a mode change: the lookup
/// steps past the mode change to the edit, which doesn't descend from the chain latest the
/// conclusion replaces, and no merge candidate, so a conclusion names the merge, which holds the
/// content as its first parent does, and, as the lookup stepped past `K_c`, marks it
/// [`Kept::RenamedSinceEdit`].
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_kept_over_a_mode_change_is_marked_renamed_since_the_edit() {
    run("caught_up_kept_mode_lookup", &TREE, |instance| async move {
        let kept = kept_over_a_carry(&instance, chmod_f, F).await;
        let produced = produced_at(&instance, kept.merged, F).await;
        assert_eq!(
            (
                produced.revision,
                produced.merge,
                produced.stepped_past_first
            ),
            (kept.edited, None, true)
        );
        let replaced = chain_at(&instance, kept.reverted, F).await;
        assert_eq!(descending(&instance, kept.merged, F, replaced).await, None);
    })
    .await;
}

/// A branch made at the holder's edit, before a mode change the merge carried, whose own edit is
/// numbered above the chain revision, is ahead of a chain marked [`Kept::RenamedSinceEdit`]: at
/// its hop below the bound, the walk resolves the revisions from `K_c` back to the holder's edit
/// once, and finds the edit among them.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_renamed_since_the_edit_finds_the_edit_past_a_mode_change() {
    run("caught_up_kept_mode", &TREE, |instance| async move {
        let kept = kept_over_a_carry(&instance, chmod_f, F).await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(kept.merged, kept.content)
        };
        let (relation, resolutions) =
            relation_resolving(&instance, kept.early, F, kept.file, at).await;
        assert!(matches!(relation, Relation::Ahead { .. }), "{relation:?}");
        assert_eq!(resolutions, 1);
    })
    .await;
}

/// As past a mode change, a chain marked [`Kept::RenamedSinceEdit`] finds the holder's edit past a
/// rename the merge carried.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_renamed_since_the_edit_finds_the_edit_past_a_rename() {
    run("caught_up_kept_rename", &TREE, |instance| async move {
        let kept = kept_over_a_carry(&instance, rename_f, RENAMED).await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(kept.merged, kept.content)
        };
        let (relation, resolutions) =
            relation_resolving(&instance, kept.early, F, kept.file, at).await;
        assert!(matches!(relation, Relation::Ahead { .. }), "{relation:?}");
        assert_eq!(resolutions, 1);
    })
    .await;
}

/// The same branch against a chain marked only [`Kept::Yes`]: `K_c` is the rename, the line ends at
/// the holder's edit below the bound, behind, and the walk resolves nothing beyond `K_c`.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_marked_only_kept_reads_nothing_beyond_its_first_slot() {
    run("caught_up_kept_only", &TREE, |instance| async move {
        let kept = kept_over_a_carry(&instance, rename_f, RENAMED).await;
        let at = Latest {
            kept: Kept::Yes,
            ..chain(kept.merged, kept.content)
        };
        let (relation, resolutions) =
            relation_resolving(&instance, kept.early, F, kept.file, at).await;
        assert!(matches!(relation, Relation::Behind { .. }), "{relation:?}");
        assert_eq!(resolutions, 0);
        assert_ne!(kept.carried, kept.edited);
    })
    .await;
}

/// The producing revision of a merge that kept the holder's edit directly over it, and of a
/// revision that only renamed the file after the holder's next edit, each looked up from that
/// revision: the lookup doesn't step past `K_c`, the edit, so a conclusion marks either
/// [`Kept::Yes`].
#[tokio::test(flavor = "multi_thread")]
async fn a_revision_kept_directly_over_the_edit_is_marked_kept() {
    run("caught_up_kept_lookup", &TREE, |instance| async move {
        let (later, _, at) = kept_by_a_merge(&instance, Kept::Yes).await;
        let produced = produced_at(&instance, at.revision, F).await;
        assert_eq!((produced.merge, produced.stepped_past_first), (None, false));
        create_branch(&instance, "renamer").await;
        let renamed = rename_f(&instance).await;
        let produced = produced_at(&instance, renamed, RENAMED).await;
        assert_eq!(
            (
                produced.revision,
                produced.merge,
                produced.stepped_past_first
            ),
            (later, None, false)
        );
    })
    .await;
}

/// The resolution of the revisions from `K_c` back to the holder's edit counts against the hop
/// budget and answers once it reaches the hop that started it: the edit is the second revision it
/// reads, `K_c` the first, so with a budget of two the walk is ahead at two hops, and with a budget
/// of one indeterminate.
#[tokio::test(flavor = "multi_thread")]
async fn a_resolution_counts_against_the_budget_and_answers_at_its_hop() {
    run("caught_up_kept_budget", &TREE, |instance| async move {
        let kept = kept_over_a_carry(&instance, rename_f, RENAMED).await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(kept.merged, kept.content)
        };
        assert_eq!(
            relation_with(&instance, kept.early, F, kept.file, at, 1).await,
            Relation::Indeterminate { hops: 1 }
        );
        assert_eq!(
            relation_with(&instance, kept.early, F, kept.file, at, 2).await,
            Relation::Ahead { hops: 2 }
        );
    })
    .await;
}

/// A branch made at the carry, whose own edit of the file is numbered at or above the chain
/// revision, reaches `K_c` from a hop at or above the bound: ahead, with nothing resolved.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_that_meets_its_first_slot_at_the_bound_resolves_nothing() {
    run("caught_up_kept_late", &TREE, |instance| async move {
        let kept = kept_over_a_carry(&instance, rename_f, RENAMED).await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(kept.merged, kept.content)
        };
        let (relation, resolutions) =
            relation_resolving(&instance, kept.late, RENAMED, kept.file, at).await;
        assert!(matches!(relation, Relation::Ahead { .. }), "{relation:?}");
        assert_eq!(resolutions, 0);
    })
    .await;
}

/// A walk that reaches two hops below the bound on a chain marked [`Kept::RenamedSinceEdit`]
/// resolves the revisions from `K_c` back to the holder's edit once: a merge of the main branch
/// into the branch made at the holder's edit reaches the revert and the edit, both below the bound,
/// and is ahead at the edit, having counted each revision once: the branch's edit above the bound,
/// then, in the resolution, the carry that is `K_c`, the holder's edit and X, where the list ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_resolves_the_revisions_back_to_the_edit_once() {
    run("caught_up_kept_once", &TREE, |instance| async move {
        let kept = kept_over_a_carry(&instance, rename_f, RENAMED).await;
        switch_to(&instance, "early").await;
        let merged_main = merge_taking(&instance, branch::DEFAULT_DEFAULT_NAME, F, "m").await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(kept.merged, kept.content)
        };
        let (relation, resolutions) =
            relation_resolving(&instance, merged_main, F, kept.file, at).await;
        assert_eq!(relation, Relation::Ahead { hops: 4 });
        assert_eq!(resolutions, 1);
    })
    .await;
}

/// On the main branch, at its Y: makes a branch there that changes another file three times and
/// then edits [`F`], and answers that edit; then reverts F to X on the main branch.
async fn edit_from_main_at_y(instance: &Instance) -> Hash {
    create_branch(instance, "from-main").await;
    for round in ["one", "two", "three"] {
        commit_edits(instance, &[Edit::Write("Top.txt", round)], "Other").await;
    }
    let edited = commit_edits(instance, &[Edit::Write(F, "w")], "W").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    commit_edits(instance, &[Edit::Write(F, "x")], "Revert").await;
    edited
}

/// A restore kept by a merge over a rename, marked [`Kept::RenamedSinceEdit`]: a branch made from
/// the main branch at its Y, whose own edit of [`F`] is numbered above the merge, is behind: its
/// line reaches the main branch's Y, at the holder's edit's number with another hash, below the
/// bound, and not among the revisions from `K_c` back to the holder's edit.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_renamed_since_the_edit_counts_no_other_revision_numbered_as_the_edit() {
    run("caught_up_renamed_restore", &TREE, |instance| async move {
        let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(&instance, x, F).await;
        create_branch(&instance, "holder").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let y = commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        let edited_there = edit_from_main_at_y(&instance).await;
        switch_to(&instance, "holder").await;
        let restored = commit_edits(&instance, &[Edit::Write(F, "y")], "Restore").await;
        assert_eq!(
            number_of(&instance, restored).await,
            number_of(&instance, y).await
        );
        rename_f(&instance).await;
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let merged = current(&instance).await;
        assert!(number_of(&instance, edited_there).await > number_of(&instance, merged).await);
        let content = node_at(&instance, y, F).await.address.hash;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(merged, content)
        };
        let relation = relation(&instance, edited_there, F, file, at).await;
        assert!(matches!(relation, Relation::Behind { .. }), "{relation:?}");
    })
    .await;
}

/// A restore kept by a merge: the main branch edits [`F`] to X, then to Y, and a revert brings back
/// X. A holder branch made at X restores Y, numbered as the main branch's Y is, and merges the main
/// branch, keeping its Y, which the chain names, marked `kept`. A branch made from the main branch
/// at its Y, whose own edit of F is numbered above the merge, is behind: its line reaches the main
/// branch's Y, at the holder's edit's number with another hash, below the bound.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_chain_counts_no_other_revision_numbered_as_the_holders_edit() {
    run("caught_up_kept_restore", &TREE, |instance| async move {
        let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(&instance, x, F).await;
        create_branch(&instance, "holder").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let y = commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        let edited_there = edit_from_main_at_y(&instance).await;
        switch_to(&instance, "holder").await;
        let restored = commit_edits(&instance, &[Edit::Write(F, "y")], "Restore").await;
        assert_eq!(
            number_of(&instance, restored).await,
            number_of(&instance, y).await
        );
        let content = node_at(&instance, y, F).await.address.hash;
        assert_eq!(node_at(&instance, restored, F).await.address.hash, content);
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let merged = current(&instance).await;
        assert_eq!(node_at(&instance, merged, F).await.address.hash, content);
        assert!(number_of(&instance, edited_there).await > number_of(&instance, merged).await);
        let at = Latest {
            kept: Kept::Yes,
            ..chain(merged, content)
        };
        let relation = relation(&instance, edited_there, F, file, at).await;
        assert!(matches!(relation, Relation::Behind { .. }), "{relation:?}");
    })
    .await;
}

/// A chain latest naming a merge a diverged sync built from its other parent, marked `kept`, where
/// the file has another node ID than on the line the merge took it from: the walk finds the file
/// in the merge by its path, and the line's next edit is ahead at the edit the file's history at
/// the merge points back to.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_chain_finds_the_file_by_its_path_where_its_node_id_differs() {
    run("caught_up_kept_rebased", &TREE, |instance| async move {
        create_branch(&instance, "upstream").await;
        commit_edits(&instance, &[Edit::Delete(F)], "Delete").await;
        commit_edits(&instance, &[Edit::Write("Art/extra.txt", "extra")], "Extra").await;
        commit_edits(&instance, &[Edit::Write(F, "added")], "Add again").await;
        let fetched = commit_edits(&instance, &[Edit::Write(F, "fetched")], "Edit").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let local = commit_edits(&instance, &[Edit::Write("Top.txt", "local")], "Local").await;
        let merged = commit_diverged_sync(&instance, local, fetched).await;
        switch_to(&instance, "upstream").await;
        let later = commit_edits(&instance, &[Edit::Write(F, "later")], "Later").await;
        let file = file_id(&instance, fetched, F).await;
        assert_ne!(
            node_id_at(&instance, merged, F)
                .await
                .expect("The merge holds the file"),
            node_id_at(&instance, later, F)
                .await
                .expect("The line holds the file"),
            "the file has another node ID in the merge"
        );
        assert!(number_of(&instance, fetched).await < number_of(&instance, merged).await);
        let at = Latest {
            kept: Kept::Yes,
            ..chain_at(&instance, merged, F).await
        };
        assert_eq!(
            relation(&instance, later, F, file, at).await,
            Relation::Ahead { hops: 1 }
        );
    })
    .await;
}

/// The same chain latest, where the line's next edit also renames the file: neither the latest
/// revision's node ID nor its path finds the file in the merge, so the walk finds it by its path at
/// the hop below the bound, the edit the merge's history points back to, and is ahead there.
#[tokio::test(flavor = "multi_thread")]
async fn a_kept_chain_finds_the_file_by_its_path_at_the_hop_where_a_later_rename_moved_it() {
    const G: &str = "Art/renamed_later.bin";
    run(
        "caught_up_kept_rebased_renamed",
        &TREE,
        |instance| async move {
            create_branch(&instance, "upstream").await;
            commit_edits(&instance, &[Edit::Delete(F)], "Delete").await;
            commit_edits(&instance, &[Edit::Write("Art/extra.txt", "extra")], "Extra").await;
            commit_edits(&instance, &[Edit::Write(F, "added")], "Add again").await;
            let fetched = commit_edits(&instance, &[Edit::Write(F, "fetched")], "Edit").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let local = commit_edits(&instance, &[Edit::Write("Top.txt", "local")], "Local").await;
            let merged = commit_diverged_sync(&instance, local, fetched).await;
            switch_to(&instance, "upstream").await;
            let later = commit_edits(
                &instance,
                &[Edit::Move(F, G), Edit::Write(G, "later")],
                "Rename and edit",
            )
            .await;
            let file = file_id(&instance, fetched, F).await;
            assert_eq!(first_parent_history(&instance, later, G).await.0, fetched);
            let at = Latest {
                kept: Kept::Yes,
                ..chain_at(&instance, merged, F).await
            };
            assert_eq!(
                relation(&instance, later, G, file, at).await,
                Relation::Ahead { hops: 1 }
            );
        },
    )
    .await;
}

/// The revisions of the deleted file's fixture: the delete and the revision before it on the
/// holding branch, and the latest of each branch judged against its tombstone.
struct Deleted {
    concluded: Hash,
    deleted: Hash,
    after: Hash,
    later: Hash,
    main: Hash,
    merged: Hash,
    fast_forward: Hash,
    stale_merged: Hash,
    editor: Hash,
    editor_merged: Hash,
    ahead: Hash,
    own: Hash,
}

/// Concludes an edit of [`F`] on a holding branch, which deletes it and then changes another file;
/// and around it: a branch ahead of the concluded edit, a branch that edits the file ahead and then
/// takes the delete, the main branch the holder was made from, a fast-forward merge of the holder
/// into it and a merge of it, a stale branch made before the delete that merges it later, a branch
/// that deletes the file on its own, and a later revision of the holder.
async fn deleted_fixture(instance: &Instance) -> Deleted {
    create_branch(instance, "holder").await;
    let concluded = commit_edits(instance, &[Edit::Write(F, "concluded")], "Edit").await;
    create_branch(instance, "ahead").await;
    let ahead = commit_edits(instance, &[Edit::Write(F, "ahead")], "Edit").await;
    switch_to(instance, "holder").await;
    create_branch(instance, "editor").await;
    let editor = commit_edits(instance, &[Edit::Write(F, "edited")], "Edit").await;
    switch_to(instance, "holder").await;
    let deleted = commit_edits(instance, &[Edit::Delete(F)], "Delete").await;
    let after = commit_edits(instance, &[Edit::Write("Dir/b.txt", "after")], "After").await;

    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let base = commit_edits(instance, &[Edit::Write("Top.txt", "main")], "Main").await;
    create_branch(instance, "stale").await;
    commit_edits(instance, &[Edit::Write("Dir/a.txt", "stale")], "Stale").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    create_branch(instance, "own").await;
    let own = commit_edits(instance, &[Edit::Delete(F)], "Delete").await;

    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let first = revision_state(instance, base).await.parent_self();
    let fast_forward = fast_forward_merge(instance, first, after, base, &[]).await;
    assert!(
        merge_branch(instance, "holder").await,
        "the merge committed"
    );
    let merged = current(instance).await;

    switch_to(instance, "stale").await;
    assert!(
        merge_branch(instance, "holder").await,
        "the merge committed"
    );
    let stale_merged = current(instance).await;

    switch_to(instance, "editor").await;
    start_merge(instance, "holder", false)
        .await
        .expect("Failed to merge");
    let path = instance.path.join(F);
    branch::merge::merge_resolve_theirs(
        instance.repository.clone(),
        &instance.write_token,
        LoreArray::from_vec(vec![LoreString::from(path.as_path())]),
    )
    .await
    .expect("Failed to take the delete");
    let editor_merged = commit(instance, "Merge")
        .await
        .expect("Failed to commit the merge");
    assert!(
        node_id_at(instance, editor_merged, F).await.is_err(),
        "the delete was taken"
    );
    switch_to(instance, "holder").await;
    let later = commit_edits(instance, &[Edit::Write("Dir/c.txt", "later")], "Later").await;

    Deleted {
        concluded,
        deleted,
        after,
        later,
        main: base,
        merged,
        fast_forward,
        stale_merged,
        editor,
        editor_merged,
        ahead,
        own,
    }
}

/// A tombstone judges a branch that still has the file against its last concluded content, a
/// branch that carries its delete as caught up, by its own revision, a merge, a fast-forward merge,
/// a merge into a stale branch, and a merge into a branch that edited the file ahead first, and a
/// branch that deleted the file on its own as not holding it. The delete is carried whether the
/// tombstone records the revision that removed the file or a later one that concluded the delete.
#[tokio::test(flavor = "multi_thread")]
async fn a_tombstone_judges_each_branch_by_its_content_or_the_delete_it_carries() {
    run("caught_up_tombstone", &TREE, |instance| async move {
        let fixture = deleted_fixture(&instance).await;
        let file = file_id(&instance, fixture.concluded, F).await;
        let tombstone = Latest {
            deleted: Some(fixture.deleted),
            ..chain_at(&instance, fixture.concluded, F).await
        };
        let judged = async |latest: Hash| relation(&instance, latest, F, file, tombstone).await;

        assert_eq!(judged(fixture.concluded).await, Relation::CaughtUp);
        assert_eq!(judged(fixture.ahead).await, Relation::Ahead { hops: 1 });
        assert_eq!(judged(fixture.editor).await, Relation::Ahead { hops: 1 });
        assert_eq!(judged(fixture.main).await, Relation::Behind { hops: 0 });
        for carrying in [
            fixture.deleted,
            fixture.later,
            fixture.merged,
            fixture.fast_forward,
            fixture.stale_merged,
            fixture.editor_merged,
        ] {
            assert_eq!(
                judged(carrying).await,
                Relation::CarriesDelete,
                "{carrying}"
            );
        }
        assert_eq!(judged(fixture.own).await, Relation::NotInBranch);
        let concluded_after = Latest {
            deleted: Some(fixture.after),
            ..tombstone
        };
        for carrying in [
            fixture.after,
            fixture.later,
            fixture.merged,
            fixture.fast_forward,
            fixture.stale_merged,
            fixture.editor_merged,
        ] {
            assert_eq!(
                relation(&instance, carrying, F, file, concluded_after).await,
                Relation::CarriesDelete,
                "{carrying}"
            );
        }
        assert_eq!(
            relation(&instance, fixture.own, F, file, concluded_after).await,
            Relation::NotInBranch
        );
        assert_eq!(
            relation_with(&instance, fixture.deleted, F, file, tombstone, 1).await,
            Relation::CarriesDelete
        );
        assert_eq!(
            relation_with(&instance, fixture.merged, F, file, tombstone, 1).await,
            Relation::Indeterminate { hops: 1 },
            "the delete is on a second line"
        );
        assert_eq!(
            relation(
                &instance,
                fixture.merged,
                F,
                file,
                Latest {
                    deleted: None,
                    ..tombstone
                }
            )
            .await,
            Relation::NotInBranch
        );
    })
    .await;
}

/// Without a walk: the chain's content is caught up, and a branch lacking a file with no
/// tombstone holds nothing to walk.
#[test]
fn an_entry_is_answered_without_a_walk_where_no_history_decides_it() {
    let content = hash_slice(b"content");
    let at = chain(hash_slice(b"revision"), content);
    assert_eq!(
        relation_without_walk(Some(content), &at),
        Some(Relation::CaughtUp)
    );
    assert_eq!(relation_without_walk(Some(elsewhere()), &at), None);
    assert_eq!(
        relation_without_walk(None, &at),
        Some(Relation::NotInBranch)
    );
    let tombstone = Latest {
        deleted: Some(hash_slice(b"delete")),
        ..at
    };
    assert_eq!(relation_without_walk(None, &tombstone), None);
}

/// A tree of `files` files, edited `edits` times, each revision editing every file: the files'
/// nodes and the revisions.
async fn edited_tree(
    repository: &Arc<RepositoryContext>,
    files: usize,
    edits: usize,
) -> (Vec<(NodeID, Context)>, Vec<Hash>) {
    let branch = branch_id();
    let state = State::new();
    let mut nodes = Vec::with_capacity(files);
    for index in 0..files {
        let name = format!("f{index:05}.bin");
        let f = file(&name);
        nodes.push((
            add(&state, repository.clone(), ROOT_NODE, f, &name).await,
            f.address.context,
        ));
    }
    let mut revisions = vec![commit_in_memory(repository, &state, Hash::default(), branch).await];
    for edit in 0..edits {
        let state = state_of(repository, *revisions.last().expect("a revision")).await;
        for &(node, context) in &nodes {
            let address = Address {
                hash: hash_slice(format!("{node} {edit}").as_bytes()),
                context,
            };
            modify(&state, repository, node, address, NodeFlags::StagedModify).await;
        }
        let previous = *revisions.last().expect("a revision");
        revisions.push(commit_in_memory(repository, &state, previous, branch).await);
    }
    (nodes, revisions)
}

/// Walks the first `count` files of `nodes` at the latest of `revisions`, in reverse order and in
/// calls of `group` entries to one walk, as a stream gives its groups, each against a chain
/// produced on another branch, numbered as the edit `depth` edits back is. Answers the walk's peak
/// of held blocks and its block loads.
async fn walk_denied(
    repository: &Arc<RepositoryContext>,
    nodes: &[(NodeID, Context)],
    revisions: &[Hash],
    (count, group): (usize, usize),
    depth: usize,
) -> (usize, u64) {
    let latest = state_of(repository, *revisions.last().expect("a revision")).await;
    let before = revisions[revisions.len() - 2 - depth];
    let side = state_of(repository, before).await;
    let (node, file) = nodes[0];
    let address = Address {
        hash: hash_slice(b"side"),
        context: file,
    };
    modify(&side, repository, node, address, NodeFlags::StagedModify).await;
    let produced = commit_in_memory(repository, &side, before, branch_id()).await;
    let mut entries = Vec::with_capacity(count);
    for (index, &(node, file)) in nodes[..count].iter().enumerate().rev() {
        let mut entry = held_entry(
            repository,
            &latest,
            node,
            file,
            chain(produced, elsewhere()),
        )
        .await;
        entry.index = index as u32;
        entries.push(entry);
    }
    let mut walk = CaughtUpWalk::new(repository.clone(), latest);
    let mut results: Vec<Walked> = Vec::new();
    for entries in entries.chunks_mut(group) {
        walk.walk(entries, &mut results)
            .await
            .expect("Failed to walk");
    }
    results.sort_unstable_by_key(|walked| walked.index);
    assert_eq!(results.len(), count);
    for (index, walked) in results.iter().enumerate() {
        assert_eq!(
            *walked,
            Walked {
                index: index as u32,
                relation: Relation::Behind { hops: depth as u32 }
            }
        );
    }
    (walk.peak_held_blocks(), walk.block_loads())
}

/// A batch holds the blocks of one node block's entries at a time: walking 2,000 denied files
/// holds no more blocks at once than walking 250, and reads each block once per node block; and a
/// stream that walks 2,000 in groups of 250 holds no more than one group does.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_walk_holds_the_same_blocks_whatever_its_size() {
    in_memory_run(|repository| async move {
        let (nodes, revisions) = edited_tree(&repository, 2_000, 8).await;
        let (few_peak, few_loads) =
            walk_denied(&repository, &nodes, &revisions, (250, 250), 4).await;
        let (many_peak, many_loads) =
            walk_denied(&repository, &nodes, &revisions, (2_000, 2_000), 4).await;
        assert_eq!(many_peak, few_peak, "the blocks held at once");
        let (stream_peak, _) = walk_denied(&repository, &nodes, &revisions, (2_000, 250), 4).await;
        assert_eq!(stream_peak, few_peak, "the blocks a stream holds at once");
        let node_blocks = |count: usize| {
            nodes[..count]
                .iter()
                .map(|(node, _)| lore_revision::node::NodeBlock::index(*node))
                .collect::<std::collections::BTreeSet<_>>()
                .len() as u64
        };
        assert_eq!(
            many_loads * node_blocks(250),
            few_loads * node_blocks(2_000),
            "the blocks read per node block"
        );
    })
    .await;
}

/// The content `node` holds at `revision`.
async fn content_at(repository: &Arc<RepositoryContext>, revision: Hash, node: NodeID) -> Hash {
    state_of(repository, revision)
        .await
        .node(repository.clone(), node)
        .await
        .expect("Failed to read the node")
        .address
        .hash
}

/// `revision` stored again with `rewire` applied to its state, as a merge or a revision whose
/// parent the store no longer holds records it.
async fn rewired(
    repository: &Arc<RepositoryContext>,
    revision: Hash,
    rewire: impl FnOnce(&State),
) -> Hash {
    let state = state_of(repository, revision).await;
    rewire(&state);
    state.mark_dirty();
    state
        .serialize(repository.clone(), &token())
        .await
        .expect("Failed to store the revision")
}

/// Commits the deletion of `node` on top of `parent`.
async fn commit_deleting(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    node: NodeID,
    branch: lore_base::types::BranchId,
) -> Hash {
    let state = state_of(repository, parent).await;
    state
        .node_delete(repository.clone(), node)
        .await
        .expect("Failed to delete the file");
    commit_in_memory(repository, &state, parent, branch).await
}

/// Commits `node`, the file `like`, holding `content`, on top of `parent`.
async fn commit_editing(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    (node, like): (NodeID, Node),
    content: &str,
    branch: lore_base::types::BranchId,
) -> Hash {
    let state = state_of(repository, parent).await;
    modify(
        &state,
        repository,
        node,
        holding(like, content),
        NodeFlags::StagedModify,
    )
    .await;
    commit_in_memory(repository, &state, parent, branch).await
}

/// A line of a deletion walk that meets a revision the store no longer holds leaves its own
/// deletions indeterminate, and a line walked after it is walked whole: its deletion is carried.
/// A merge that removed the path, whose other parent the store no longer holds, leaves its
/// deletion indeterminate too.
#[tokio::test]
async fn a_deletion_line_the_store_no_longer_holds_leaves_the_other_lines_walked() {
    in_memory_run(|repository| async move {
        let state = State::new();
        let mut files = Vec::new();
        for name in ["a.bin", "b.bin", "c.bin"] {
            let like = file(name);
            files.push((
                add(&state, repository.clone(), ROOT_NODE, like, name).await,
                like,
            ));
        }
        let [a, b, c] = [files[0], files[1], files[2]];
        let base = commit_in_memory(&repository, &state, Hash::default(), branch_id()).await;
        let b_deleted = commit_deleting(&repository, base, b.0, branch_id()).await;
        let b_line = commit_editing(&repository, b_deleted, c, "b line", branch_id()).await;
        let a_deleted = commit_deleting(&repository, base, a.0, branch_id()).await;
        let a_edited = commit_editing(&repository, a_deleted, c, "a line", branch_id()).await;
        let a_top = commit_editing(&repository, a_edited, c, "a top", branch_id()).await;
        let a_line = rewired(&repository, a_top, |state| {
            state.set_parent_self(hash_slice(b"a pruned revision"));
        })
        .await;
        let edited = commit_editing(&repository, base, c, "main", branch_id()).await;
        let removed_b = commit_deleting(&repository, edited, b.0, branch_id()).await;
        let merged_b = rewired(&repository, removed_b, |state| {
            state.set_parent_other(b_line);
        })
        .await;
        let removed_a = commit_deleting(&repository, merged_b, a.0, branch_id()).await;
        let latest = rewired(&repository, removed_a, |state| {
            state.set_parent_other(a_line);
        })
        .await;
        let number = async |revision| state_of(&repository, revision).await.revision_number();
        assert!(
            number(a_line).await > number(b_line).await,
            "the line that meets the revision the store no longer holds is walked first"
        );
        let sought = [
            SoughtDeletion {
                path: "a.bin",
                deleted: a_deleted,
                deleted_number: number(a_deleted).await,
            },
            SoughtDeletion {
                path: "b.bin",
                deleted: b_deleted,
                deleted_number: number(b_deleted).await,
            },
        ];
        let walked = carried(
            repository.clone(),
            state_of(&repository, latest).await,
            &sought,
            HOP_BUDGET,
            4,
        )
        .await
        .expect("Failed to walk");
        assert_eq!(walked, [Carried::Indeterminate, Carried::Carries]);

        let other_gone = rewired(&repository, removed_a, |state| {
            state.set_parent_other(hash_slice(b"another pruned revision"));
        })
        .await;
        let walked = carried(
            repository.clone(),
            state_of(&repository, other_gone).await,
            &sought[..1],
            HOP_BUDGET,
            4,
        )
        .await
        .expect("Failed to walk");
        assert_eq!(walked, [Carried::Indeterminate]);
    })
    .await;
}

/// A deletion walk cancelled while it reads the other parent of the first of two merges that
/// removed its paths on one line fails as cancelled, and reads no other parent of the second.
#[tokio::test]
async fn a_deletion_walk_cancelled_while_it_steps_to_other_parents_reads_no_further_merge() {
    with_lost_reads(|writer, repository, counting| async move {
        let state = State::new();
        let mut files = Vec::new();
        for name in ["a.bin", "b.bin", "c.bin"] {
            let like = file(name);
            files.push((
                add(&state, writer.clone(), ROOT_NODE, like, name).await,
                like,
            ));
        }
        let [a, b, c] = [files[0], files[1], files[2]];
        let base = commit_in_memory(&writer, &state, Hash::default(), branch_id()).await;
        let b_deleted = commit_deleting(&writer, base, b.0, branch_id()).await;
        let b_line = commit_editing(&writer, b_deleted, c, "b line", branch_id()).await;
        let a_deleted = commit_deleting(&writer, base, a.0, branch_id()).await;
        let a_line = commit_editing(&writer, a_deleted, c, "a line", branch_id()).await;
        let edited = commit_editing(&writer, base, c, "main", branch_id()).await;
        let removed_b = commit_deleting(&writer, edited, b.0, branch_id()).await;
        let merged_b = rewired(&writer, removed_b, |state| {
            state.set_parent_other(b_line);
        })
        .await;
        let removed_a = commit_deleting(&writer, merged_b, a.0, branch_id()).await;
        let latest = rewired(&writer, removed_a, |state| {
            state.set_parent_other(a_line);
        })
        .await;
        let number = async |revision| state_of(&writer, revision).await.revision_number();
        let sought = [
            SoughtDeletion {
                path: "a.bin",
                deleted: a_deleted,
                deleted_number: number(a_deleted).await,
            },
            SoughtDeletion {
                path: "b.bin",
                deleted: b_deleted,
                deleted_number: number(b_deleted).await,
            },
        ];
        let start = state_of(&repository, latest).await;
        let other_parents = [a_line, b_line];
        for revision in other_parents {
            counting.count_reads_of(revision);
        }
        counting.hold_reads_of(other_parents);
        let cancellation = Cancellation::new();
        let canceller = release_once_held(&counting, 1, Some(cancellation.clone()));
        let walked = LORE_CONTEXT
            .scope(
                cancelled_by(cancellation),
                carried(repository.clone(), start, &sought, HOP_BUDGET, 4),
            )
            .await;
        assert_eq!(canceller.await.expect("The canceller failed"), 1);
        let err = walked.expect_err("a cancelled walk answers nothing");
        assert!(err.is_cancelled(), "{err:?}");
        let reads: usize = other_parents
            .iter()
            .map(|&revision| counting.reads_of(revision))
            .sum();
        assert_eq!(reads, 1);
    })
    .await;
}

/// A deletion walk cancelled while it reads the last revision that removed its path, which is no
/// merge and so starts no line, fails as cancelled.
#[tokio::test]
async fn a_deletion_walk_cancelled_at_its_last_removing_revision_fails_as_cancelled() {
    with_lost_reads(|writer, repository, counting| async move {
        let state = State::new();
        let p = add(&state, writer.clone(), ROOT_NODE, file("p.bin"), "p.bin").await;
        let like = file("c.bin");
        let c = (
            add(&state, writer.clone(), ROOT_NODE, like, "c.bin").await,
            like,
        );
        let base = commit_in_memory(&writer, &state, Hash::default(), branch_id()).await;
        let p_deleted = commit_deleting(&writer, base, p, branch_id()).await;
        let edited = commit_editing(&writer, base, c, "main", branch_id()).await;
        let edited = commit_editing(&writer, edited, c, "main again", branch_id()).await;
        let removed = commit_deleting(&writer, edited, p, branch_id()).await;
        let sought = [SoughtDeletion {
            path: "p.bin",
            deleted: p_deleted,
            deleted_number: state_of(&writer, p_deleted).await.revision_number(),
        }];
        let start = state_of(&repository, removed).await;
        let walked = carried(repository.clone(), start.clone(), &sought, HOP_BUDGET, 4)
            .await
            .expect("Failed to walk");
        assert_eq!(walked, [Carried::Absent]);
        counting.hold_reads_of([removed]);
        let cancellation = Cancellation::new();
        let canceller = release_once_held(&counting, 1, Some(cancellation.clone()));
        let walked = LORE_CONTEXT
            .scope(
                cancelled_by(cancellation),
                carried(repository.clone(), start, &sought, HOP_BUDGET, 4),
            )
            .await;
        assert_eq!(canceller.await.expect("The canceller failed"), 1);
        let err = walked.expect_err("a cancelled walk answers nothing");
        assert!(err.is_cancelled(), "{err:?}");
    })
    .await;
}

/// Where the store no longer holds the revision that produced the chain's content, the walk has
/// no bound: each line goes down to where the file's history starts, and a hop holding the chain's
/// content settles nothing on the way, so the branch is behind, whatever its hops hold.
#[tokio::test]
async fn a_chain_whose_producing_revision_is_gone_walks_without_a_bound() {
    in_memory_run(|repository| async move {
        let (node, [first, second, third], file) = three_edits(&repository).await;
        let state = state_of(&repository, third).await;
        let pruned = hash_slice(b"a pruned revision");
        let first_content = content_at(&repository, first, node).await;
        let entry = held_entry(
            &repository,
            &state,
            node,
            file,
            chain(pruned, first_content),
        )
        .await;
        assert_eq!(
            walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
            Relation::Behind { hops: 2 }
        );
        let second_content = content_at(&repository, second, node).await;
        let entry = held_entry(
            &repository,
            &state,
            node,
            file,
            chain(pruned, second_content),
        )
        .await;
        assert_eq!(
            walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
            Relation::Behind { hops: 2 }
        );
        for kept in [Kept::No, Kept::Yes, Kept::RenamedSinceEdit] {
            let at = Latest {
                kept,
                ..chain(pruned, elsewhere())
            };
            let entry = held_entry(&repository, &state, node, file, at).await;
            assert_eq!(
                walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
                Relation::Behind { hops: 2 },
                "{kept:?}"
            );
        }
    })
    .await;
}

/// A branch made from the revision that authored content a merge took back from before the chain
/// latest it replaces, and that then edited the file, is behind a chain naming the merge, where the
/// store no longer holds the node block of the merge's first slot: the lookup steps past the merge
/// to the authoring revision, with no merge candidate, and the authoring revision doesn't descend
/// from the chain latest the conclusion replaces, so the conclusion names the revision it lands,
/// the merge, whose number bounds the walk above the branch. The merge holds other content than its
/// first parent, so the chain isn't marked `kept`.
#[tokio::test]
async fn a_branch_made_below_a_merge_whose_first_slot_block_is_gone_is_behind_the_landed_merge() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let merge = carried_by(
            &writer,
            third,
            node,
            "second",
            [(first, node), (second, node)],
        )
        .await;
        let like = state_of(&writer, second)
            .await
            .node(writer.clone(), node)
            .await
            .expect("Failed to read the node");
        let forked = commit_editing(&writer, second, (node, like), "forked", branch_id()).await;
        counting.lose_reads_of([node_block(&writer, first, NodeBlock::index(node)).await]);
        let producer = producing_revision(
            &repository,
            &state_of(&repository, merge).await,
            node,
            HOP_BUDGET,
        )
        .await
        .expect("Failed to find the producing revision");
        assert_eq!((producer.revision, producer.merge), (second, None));
        let replaced = chain(third, content_at(&writer, third, node).await);
        let content = content_at(&writer, second, node).await;
        assert_eq!(
            descending_producer(&repository, &producer, file, content, &replaced)
                .await
                .expect("Failed to walk"),
            None
        );
        let state = state_of(&repository, forked).await;
        let latest = chain(merge, content_at(&writer, second, node).await);
        let entry = held_entry(&repository, &state, node, file, latest).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Behind { hops: 0 }
        );
    })
    .await;
}

/// A chain revision marked [`Kept::RenamedSinceEdit`] over a revision that only carried the content
/// of `second`, the holder's edit, and a latest revision above it whose history points back to that
/// edit: the carry, the chain revision and the latest revision, in `writer`'s store.
async fn renamed_since_the_edit(
    writer: &Arc<RepositoryContext>,
    node: NodeID,
    second: Hash,
) -> (Hash, Hash, Hash) {
    let carried = carried_by(
        writer,
        second,
        node,
        "second",
        [(second, node), (Hash::default(), 0)],
    )
    .await;
    let chained = carried_by(
        writer,
        carried,
        node,
        "second",
        [(carried, node), (Hash::default(), 0)],
    )
    .await;
    let latest = carried_by(
        writer,
        chained,
        node,
        "latest",
        [(second, node), (Hash::default(), 0)],
    )
    .await;
    (carried, chained, latest)
}

/// On a chain marked [`Kept::RenamedSinceEdit`], a file history the store no longer holds inside
/// the revisions from `K_c` back to the holder's edit ends the list and leaves the entry
/// indeterminate where it would otherwise be ahead.
#[tokio::test]
async fn a_resolution_meeting_a_lost_history_is_indeterminate() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [_, second, _], file) = three_edits(&writer).await;
        let (carried, chained, latest) = renamed_since_the_edit(&writer, node, second).await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(chained, content_at(&writer, second, node).await)
        };
        let state = state_of(&repository, latest).await;
        let entry = held_entry(&repository, &state, node, file, at).await;
        assert!(matches!(
            walk_one(&repository, state.clone(), entry.clone(), HOP_BUDGET).await,
            Relation::Ahead { .. }
        ));
        let lost = state_of(&writer, carried)
            .await
            .tree(writer.clone())
            .await
            .expect("Failed to read the tree")
            .hash_file_metadata;
        counting.lose_reads_of([lost]);
        let state = state_of(&repository, latest).await;
        assert!(matches!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Indeterminate { .. }
        ));
    })
    .await;
}

/// On a chain marked [`Kept::RenamedSinceEdit`], a revision the store no longer holds inside the
/// revisions from `K_c` back to the holder's edit, here `K_c` itself, ends the list and leaves the
/// entry indeterminate where it would otherwise be ahead.
#[tokio::test]
async fn a_resolution_meeting_a_lost_revision_is_indeterminate() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [_, second, _], file) = three_edits(&writer).await;
        let (carried, chained, latest) = renamed_since_the_edit(&writer, node, second).await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(chained, content_at(&writer, second, node).await)
        };
        let state = state_of(&repository, latest).await;
        let entry = held_entry(&repository, &state, node, file, at).await;
        assert!(matches!(
            walk_one(&repository, state, entry.clone(), HOP_BUDGET).await,
            Relation::Ahead { .. }
        ));
        counting.lose_reads_of([carried]);
        let state = state_of(&repository, latest).await;
        assert!(matches!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Indeterminate { .. }
        ));
    })
    .await;
}

/// On a chain marked [`Kept::RenamedSinceEdit`], the revisions from `K_c` back to the holder's edit
/// end at a revision that added the file without a merge, `K_c` included: an older revision with
/// the same content, which that revision's retained history still names, isn't among them, so a
/// branch whose line reaches it below the bound is behind, where without the add it is ahead.
#[tokio::test]
async fn a_resolution_ends_at_a_revision_that_added_the_file() {
    in_memory_run(|writer| async move {
        let (node, [_, second, third], file) = three_edits(&writer).await;
        let re_added = carried_by(
            &writer,
            third,
            node,
            "second",
            [(second, node), (Hash::default(), 0)],
        )
        .await;
        let content = content_at(&writer, second, node).await;
        for (add_after, add_at_k_c, expected) in [
            (false, false, true),
            (true, false, false),
            (false, true, false),
        ] {
            let carried = carried_by(
                &writer,
                re_added,
                node,
                "second",
                [(re_added, node), (Hash::default(), 0)],
            )
            .await;
            let carried = with_history(&writer, carried, node, |history| {
                if add_after {
                    history.action[0] = FileAction::Add as u16;
                    history.flags[0] = 0;
                }
            })
            .await;
            let chained = carried_by(
                &writer,
                carried,
                node,
                "second",
                [(carried, node), (Hash::default(), 0)],
            )
            .await;
            let chained = with_history(&writer, chained, node, |history| {
                if add_at_k_c {
                    history.action[0] = FileAction::Add as u16;
                    history.flags[0] = 0;
                }
            })
            .await;
            let latest = carried_by(
                &writer,
                chained,
                node,
                "latest",
                [(second, node), (Hash::default(), 0)],
            )
            .await;
            let at = Latest {
                kept: Kept::RenamedSinceEdit,
                ..chain(chained, content)
            };
            let state = state_of(&writer, latest).await;
            let entry = held_entry(&writer, &state, node, file, at).await;
            let relation = walk_one(&writer, state, entry, HOP_BUDGET).await;
            assert_eq!(
                matches!(relation, Relation::Ahead { .. }),
                expected,
                "add after {add_after}, at K_c {add_at_k_c}: {relation:?}"
            );
        }
    })
    .await;
}

/// A chain marked kept whose `K_c` can't be read, as the store no longer holds the chain
/// revision's file history, is indeterminate, where an unmarked chain is behind.
#[tokio::test]
async fn a_kept_chain_whose_first_slot_is_lost_is_indeterminate() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [_, second, _], file) = three_edits(&writer).await;
        let (_, chained, latest) = renamed_since_the_edit(&writer, node, second).await;
        let lost = state_of(&writer, chained)
            .await
            .tree(writer.clone())
            .await
            .expect("Failed to read the tree")
            .hash_file_metadata;
        counting.lose_reads_of([lost]);
        let content = content_at(&writer, second, node).await;
        let state = state_of(&repository, latest).await;
        for (kept, expected) in [
            (Kept::No, Relation::Behind { hops: 0 }),
            (Kept::Yes, Relation::Indeterminate { hops: 0 }),
            (Kept::RenamedSinceEdit, Relation::Indeterminate { hops: 0 }),
        ] {
            let at = Latest {
                kept,
                ..chain(chained, content)
            };
            let entry = held_entry(&repository, &state, node, file, at).await;
            assert_eq!(
                walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
                expected,
                "{kept:?}"
            );
        }
    })
    .await;
}

/// A chain marked kept whose `K_c` can't be read answers what its walk finds where no line reaches
/// a hop below the bound: a branch above the chain revision whose history ends at a revision above
/// it, holding other content, is behind, as for an unmarked chain, and reads nothing for the mark.
#[tokio::test]
async fn a_kept_chain_whose_first_slot_is_lost_answers_its_walk_above_the_bound() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [_, second, _], file) = three_edits(&writer).await;
        let (_, chained, _) = renamed_since_the_edit(&writer, node, second).await;
        let restarted = carried_by(
            &writer,
            chained,
            node,
            "other",
            [(Hash::default(), 0), (Hash::default(), 0)],
        )
        .await;
        let latest = carried_by(
            &writer,
            restarted,
            node,
            "latest",
            [(restarted, node), (Hash::default(), 0)],
        )
        .await;
        let lost = state_of(&writer, chained)
            .await
            .tree(writer.clone())
            .await
            .expect("Failed to read the tree")
            .hash_file_metadata;
        counting.lose_reads_of([lost]);
        let content = content_at(&writer, second, node).await;
        let state = state_of(&repository, latest).await;
        for kept in [Kept::No, Kept::Yes, Kept::RenamedSinceEdit] {
            let at = Latest {
                kept,
                ..chain(chained, content)
            };
            let entry = held_entry(&repository, &state, node, file, at).await;
            assert_eq!(
                walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
                Relation::Behind { hops: 1 },
                "{kept:?}"
            );
        }
    })
    .await;
}

/// A line of a chain marked kept that reaches `K_c` where the store no longer holds that revision
/// compares it by identity, its number unknown, and is ahead at it, as with the revision held.
#[tokio::test]
async fn a_kept_chain_whose_k_c_is_lost_is_ahead_at_it() {
    for kept in [Kept::Yes, Kept::RenamedSinceEdit] {
        with_lost_reads(move |writer, repository, counting| async move {
            let (node, [_, second, _], file) = three_edits(&writer).await;
            let (carried, chained, _) = renamed_since_the_edit(&writer, node, second).await;
            let latest = carried_by(
                &writer,
                chained,
                node,
                "latest",
                [(carried, node), (Hash::default(), 0)],
            )
            .await;
            let at = Latest {
                kept,
                ..chain(chained, content_at(&writer, second, node).await)
            };
            let state = state_of(&repository, latest).await;
            let entry = held_entry(&repository, &state, node, file, at).await;
            let relation = walk_one(&repository, state, entry.clone(), HOP_BUDGET).await;
            assert!(matches!(relation, Relation::Ahead { .. }), "{kept:?}");
            counting.lose_reads_of([carried]);
            let state = state_of(&repository, latest).await;
            let relation = walk_one(&repository, state, entry, HOP_BUDGET).await;
            assert!(matches!(relation, Relation::Ahead { .. }), "{kept:?}");
        })
        .await;
    }
}

/// A line of a chain marked kept that reaches a revision the store no longer holds, other than
/// `K_c`, leaves the entry indeterminate, where with the revision held the line ends below the
/// bound and the entry is behind.
#[tokio::test]
async fn a_kept_chain_whose_line_meets_a_lost_revision_other_than_its_k_c_is_indeterminate() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [_, second, _], file) = three_edits(&writer).await;
        let (_, chained, latest) = renamed_since_the_edit(&writer, node, second).await;
        let at = Latest {
            kept: Kept::Yes,
            ..chain(chained, content_at(&writer, second, node).await)
        };
        let state = state_of(&repository, latest).await;
        let entry = held_entry(&repository, &state, node, file, at).await;
        assert!(matches!(
            walk_one(&repository, state, entry.clone(), HOP_BUDGET).await,
            Relation::Behind { .. }
        ));
        counting.lose_reads_of([second]);
        let state = state_of(&repository, latest).await;
        assert!(matches!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Indeterminate { .. }
        ));
    })
    .await;
}

/// Runs `test` with a writer and a strict reader over in-memory stores made for it, both reading
/// through the counting store it also passes, under the execution context [`test_store_create`]
/// gives with the stores.
pub(super) async fn with_lost_reads<T, Fut>(test: T)
where
    T: FnOnce(
        Arc<RepositoryContext>,
        Arc<RepositoryContext>,
        Arc<crate::paged_remote::CountingStore>,
    ) -> Fut,
    Fut: Future<Output = ()>,
{
    let (immutable, mutable, execution) = test_store_create()
        .await
        .expect("Failed to create the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let (stores, counting) = counted_stores_over(immutable, mutable);
        let writer = in_memory::repository(stores.immutable.clone(), stores.mutable.clone());
        test(writer, stores.strict_reader(), counting).await;
    }))
    .await;
}

/// Once `counting` has held `reads` payload reads at once, or after ten seconds, cancels
/// `cancellation` where given and lets the held reads go on; answers the most reads held at once.
fn release_once_held(
    counting: &Arc<crate::paged_remote::CountingStore>,
    reads: usize,
    cancellation: Option<Cancellation>,
) -> tokio::task::JoinHandle<usize> {
    let counting = counting.clone();
    lore_spawn!(async move {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while counting.most_held() < reads && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let held = counting.most_held();
        if let Some(cancellation) = cancellation {
            cancellation.cancel();
        }
        counting.release_reads();
        held
    })
}

/// A hop whose node block the store no longer holds compares revision identity from there on its
/// line: the hop that is the chain's revision is ahead, and so is the chain's revision a hop
/// further back.
#[tokio::test]
async fn a_hop_whose_node_block_is_gone_compares_revision_identity() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let lost = node_block(&writer, second, NodeBlock::index(node)).await;
        counting.lose_reads_of([lost]);
        let state = state_of(&repository, third).await;
        for (at, hops) in [(second, 1), (first, 2)] {
            let entry = held_entry(&repository, &state, node, file, chain(at, elsewhere())).await;
            assert_eq!(
                walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
                Relation::Ahead { hops },
                "{at}"
            );
        }
    })
    .await;
}

/// A hop that holds the chain's content settles nothing by it, whether its node block reads or
/// the store no longer holds it, which switches the line to revision identity: the line ends below
/// the bound without meeting the chain's revision, and the branch is behind. The chain's revision
/// is a sibling of the hop, numbered as it is, so the hop's own parent is below the bound.
#[tokio::test]
async fn a_hop_whose_node_block_is_gone_is_behind_where_nothing_proves_ahead() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let like = state_of(&writer, first)
            .await
            .node(writer.clone(), node)
            .await
            .expect("The node");
        let sibling = commit_editing(&writer, first, (node, like), "elsewhere", branch_id()).await;
        assert_eq!(
            state_of(&writer, sibling).await.revision_number(),
            state_of(&writer, second).await.revision_number()
        );
        let content = content_at(&writer, second, node).await;
        let state = state_of(&repository, third).await;
        let entry = held_entry(&repository, &state, node, file, chain(sibling, content)).await;
        assert_eq!(
            walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
            Relation::Behind { hops: 1 }
        );
        let lost = node_block(&writer, second, NodeBlock::index(node)).await;
        counting.lose_reads_of([lost]);
        let entry = held_entry(&repository, &state, node, file, chain(sibling, content)).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// Where one line of a merge loses a node block and compares revision identity from there, a
/// revision that line and a readable line both reach is read at the node and with the add the
/// readable line's history records. The latest revision's two slots are `newer` and `older`, edits
/// of the file from `shared`; `newer` is numbered above `older`, so its line reaches `shared`
/// first, and it loses its node block. The identity line's history records, in one case, an add
/// at `shared`, which would end the line there, and in another a node past `shared`'s tree, whose
/// history would end it there too: the line goes on to `first` either way, a hop further back.
/// The chain's revision is on no line and numbered as `first` is, so it bounds the walk without
/// ending a line above `first`, and the content `shared` or `first` holds, the chain's, settles
/// nothing: behind, after four hops.
#[tokio::test]
async fn a_revision_a_readable_line_reaches_is_read_as_that_line_records_it() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, shared, _], file) = three_edits(&writer).await;
        let like = state_of(&writer, shared)
            .await
            .node(writer.clone(), node)
            .await
            .expect("The node");
        let older = commit_editing(&writer, shared, (node, like), "b", branch_id()).await;
        let state = state_of(&writer, shared).await;
        add(
            &state,
            writer.clone(),
            ROOT_NODE,
            file_named("g.bin"),
            "g.bin",
        )
        .await;
        let elsewhere_edit = commit_in_memory(&writer, &state, shared, branch_id()).await;
        let newer = commit_editing(&writer, elsewhere_edit, (node, like), "a", branch_id()).await;
        assert_eq!(history(&writer, newer, node).await.revision[0], shared);
        assert_eq!(history(&writer, older, node).await.revision[0], shared);
        assert!(
            state_of(&writer, newer).await.revision_number()
                > state_of(&writer, older).await.revision_number()
        );
        let merged = commit_editing(&writer, newer, (node, like), "merged", branch_id()).await;
        let chain_revision =
            commit_in_memory(&writer, &State::new(), Hash::default(), branch_id()).await;
        assert_eq!(
            state_of(&writer, chain_revision).await.revision_number(),
            state_of(&writer, first).await.revision_number()
        );
        let lost = node_block(&writer, newer, NodeBlock::index(node)).await;
        counting.lose_reads_of([lost]);
        let past_tree = ((NodeBlock::index(node) + 64) * BLOCK_NODE_COUNT) as NodeID;
        type Rewrite = fn(&mut NodeFileMetadata, NodeID);
        let cases: [(Rewrite, Hash, Relation); 3] = [
            (|_, _| {}, shared, Relation::Behind { hops: 4 }),
            (
                |history, past_tree| history.node[0] = past_tree,
                shared,
                Relation::Behind { hops: 4 },
            ),
            (
                |history, _| {
                    history.action[0] = FileAction::Add as u16;
                    history.flags[0] = 0;
                },
                first,
                Relation::Behind { hops: 4 },
            ),
        ];
        for (rewrite, holding_chain, expected) in cases {
            let identity_line =
                with_history(&writer, newer, node, |history| rewrite(history, past_tree)).await;
            let latest = with_history(&writer, merged, node, |history| {
                history.revision = [identity_line, older];
                history.node = [node, node];
            })
            .await;
            let content = content_at(&writer, holding_chain, node).await;
            let state = state_of(&repository, latest).await;
            let entry = held_entry(
                &repository,
                &state,
                node,
                file,
                chain(chain_revision, content),
            )
            .await;
            assert_eq!(
                walk_one(&repository, state, entry, HOP_BUDGET).await,
                expected,
                "{holding_chain}"
            );
        }
    })
    .await;
}

/// A walk of one node block's entries, each reaching a revision of its own whose file histories
/// the store no longer holds, holds at most [`HELD_STATES`] revisions and one entry's: a revision
/// it holds counts toward a release before its next entry as a block does, though it brought no
/// block. Each entry is indeterminate with no hop.
#[tokio::test]
async fn a_walk_whose_revisions_lost_their_blocks_holds_no_more_revisions_than_its_bound() {
    with_lost_reads(|writer, repository, counting| async move {
        let state = State::new();
        let mut files = Vec::with_capacity(2 * HELD_STATES);
        for at in 0..2 * HELD_STATES {
            let name = format!("f{at}.bin");
            let like = file_named(&name);
            files.push((
                add(&state, writer.clone(), ROOT_NODE, like, &name).await,
                like,
            ));
        }
        assert_eq!(
            NodeBlock::index(files[files.len() - 1].0),
            NodeBlock::index(files[0].0)
        );
        let mut latest = commit_in_memory(&writer, &state, Hash::default(), branch_id()).await;
        let mut lost = Vec::with_capacity(files.len());
        for &file in &files {
            latest = commit_editing(&writer, latest, file, "edited", branch_id()).await;
            let edit = state_of(&writer, latest).await;
            lost.push(
                edit.tree(writer.clone())
                    .await
                    .expect("Failed to read the tree")
                    .hash_file_metadata,
            );
        }
        let latest = commit_editing(&writer, latest, files[0], "again", branch_id()).await;
        counting.lose_reads_of(lost);
        let state = state_of(&repository, latest).await;
        let mut entries = Vec::with_capacity(files.len());
        for &(node, like) in &files[1..] {
            let mut entry = held_entry(
                &repository,
                &state,
                node,
                like.address.context,
                chain(
                    hash_slice(b"a revision the store no longer holds"),
                    elsewhere(),
                ),
            )
            .await;
            entry.index = entries.len() as u32;
            entries.push(entry);
        }
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        walk.walk(&mut entries, &mut results)
            .await
            .expect("Failed to walk");
        assert_eq!(results.len(), files.len() - 1);
        assert!(
            results
                .iter()
                .all(|walked| walked.relation == Relation::Indeterminate { hops: 0 }),
            "{results:?}"
        );
        assert!(
            walk.peak_held_states() <= HELD_STATES + 1,
            "{} revisions held",
            walk.peak_held_states()
        );
    })
    .await;
}

/// A hop whose file history the store no longer holds ends its line with its history unknown, so
/// the walk is indeterminate rather than behind, and so it is where the hop holds the chain's
/// content, which isn't proven to have changed there.
#[tokio::test]
async fn a_hop_whose_file_history_is_gone_is_indeterminate() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let lost = state_of(&writer, second)
            .await
            .tree(writer.clone())
            .await
            .expect("Failed to read the tree")
            .hash_file_metadata;
        counting.lose_reads_of([lost]);
        let state = state_of(&repository, third).await;
        let held = chain(first, content_at(&writer, second, node).await);
        for at in [chain(first, elsewhere()), held] {
            let entry = held_entry(&repository, &state, node, file, at).await;
            assert_eq!(
                walk_one(&repository, state.clone(), entry, HOP_BUDGET).await,
                Relation::Indeterminate { hops: 1 },
                "{at:?}"
            );
        }
    })
    .await;
}

/// Two files added at the first of three revisions and edited at each of the next two, `f.bin`
/// with its history in the first file history block and `g.bin` in the second: the two nodes and
/// the revisions.
async fn two_blocks_of_edits(writer: &Arc<RepositoryContext>) -> ([(NodeID, Node); 2], [Hash; 3]) {
    let state = State::new();
    let like = file("f.bin");
    let f = (
        add(&state, writer.clone(), ROOT_NODE, like, "f.bin").await,
        like,
    );
    fill_node_block(writer, &state, ROOT_NODE, "fill").await;
    let like = file("g.bin");
    let g = (
        add(&state, writer.clone(), ROOT_NODE, like, "g.bin").await,
        like,
    );
    assert_eq!(
        NodeFileMetadataBlock::index(node_to_file_metadata(g.0)),
        1,
        "g.bin's history is in the second block"
    );
    let first = commit_in_memory(writer, &state, Hash::default(), branch_id()).await;
    let mut revisions = [first; 3];
    for at in 1..3 {
        let state = state_of(writer, revisions[at - 1]).await;
        for (node, like) in [f, g] {
            modify(
                &state,
                writer,
                node,
                holding(like, &format!("edit {at}")),
                NodeFlags::StagedModify,
            )
            .await;
        }
        revisions[at] = commit_in_memory(writer, &state, revisions[at - 1], branch_id()).await;
    }
    ([f, g], revisions)
}

/// The hash of file history block `index` of `revision`, written through `writer`.
async fn file_history_block(writer: &Arc<RepositoryContext>, revision: Hash, index: usize) -> Hash {
    let tree = state_of(writer, revision)
        .await
        .tree(writer.clone())
        .await
        .expect("Failed to read the tree");
    let list = lore_revision::immutable::read(
        writer.clone(),
        Address::zero_context_hash(tree.hash_file_metadata),
        None,
        lore_revision::immutable::read_options_from_repository(writer),
    )
    .await
    .expect("Failed to read the file history block list");
    let at = index * size_of::<Hash>();
    let bytes: [u8; 32] = list[at..at + size_of::<Hash>()]
        .try_into()
        .expect("A block hash");
    Hash::from(bytes)
}

/// An entry whose history at the latest revision the store no longer holds is indeterminate with
/// no hop, and a file whose history is in another block of the same walk is answered as walking it
/// alone answers it. Where the store no longer holds the latest revision's delta, every entry that
/// walks is indeterminate with no hop, and one caught up is answered.
#[tokio::test]
async fn an_entry_whose_latest_history_is_gone_leaves_the_other_entries_answered() {
    with_lost_reads(|writer, repository, counting| async move {
        let ([f, g], [first, _, third]) = two_blocks_of_edits(&writer).await;
        counting.lose_reads_of([file_history_block(&writer, third, 0).await]);
        let state = state_of(&repository, third).await;
        let mut entries = Vec::new();
        for (index, (node, like)) in [f, g].into_iter().enumerate() {
            let content = content_at(&repository, first, node).await;
            let mut entry = held_entry(
                &repository,
                &state,
                node,
                like.address.context,
                chain(first, content),
            )
            .await;
            entry.index = index as u32;
            entries.push(entry);
        }
        assert_walks_as_alone(
            &repository,
            &state,
            entries,
            &[
                Relation::Indeterminate { hops: 0 },
                Relation::Ahead { hops: 2 },
            ],
        )
        .await;
    })
    .await;
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, _, third], file) = three_edits(&writer).await;
        let tree = state_of(&writer, third)
            .await
            .tree(writer.clone())
            .await
            .expect("Failed to read the tree");
        counting.lose_reads_of([tree.hash_delta]);
        let state = state_of(&repository, third).await;
        let walking = held_entry(&repository, &state, node, file, chain(first, elsewhere())).await;
        let content = content_at(&repository, third, node).await;
        let mut caught_up =
            held_entry(&repository, &state, node, file, chain(first, content)).await;
        caught_up.index = 1;
        assert_walks_as_alone(
            &repository,
            &state,
            vec![walking, caught_up],
            &[Relation::Indeterminate { hops: 0 }, Relation::CaughtUp],
        )
        .await;
    })
    .await;
}

/// Checks that each of `entries`, indexed from zero, walked alone answers its relation in
/// `expected`, and that one walk of them all answers the same.
async fn assert_walks_as_alone(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    mut entries: Vec<WalkEntry>,
    expected: &[Relation],
) {
    for entry in &entries {
        assert_eq!(
            walk_one(repository, state.clone(), entry.clone(), HOP_BUDGET).await,
            expected[entry.index as usize],
            "entry {} alone",
            entry.index
        );
    }
    let mut walk = CaughtUpWalk::new(repository.clone(), state.clone());
    let mut results = Vec::new();
    walk.walk(&mut entries, &mut results)
        .await
        .expect("Failed to walk");
    results.sort_unstable_by_key(|walked| walked.index);
    assert_eq!(
        results
            .iter()
            .map(|walked| walked.relation)
            .collect::<Vec<_>>(),
        expected
    );
}

/// A branch that lacks the file, against a tombstone whose concluding revision the store no longer
/// holds, is indeterminate with no hop.
#[tokio::test]
async fn a_tombstone_whose_delete_is_gone_is_indeterminate() {
    in_memory_run(|repository| async move {
        let (node, [first, _, third], file) = three_edits(&repository).await;
        let entry = WalkEntry {
            index: 0,
            file,
            presence: Presence::Removed {
                path: "f.bin".into(),
            },
            latest: Latest {
                deleted: Some(hash_slice(b"a pruned revision")),
                ..chain(first, content_at(&repository, first, node).await)
            },
        };
        assert_eq!(
            walk_one(
                &repository,
                state_of(&repository, third).await,
                entry,
                HOP_BUDGET
            )
            .await,
            Relation::Indeterminate { hops: 0 }
        );
    })
    .await;
}

/// A walk reads the state data of a chain revision its entries name once, for its number: two held
/// files of two node blocks whose chain another branch produced, and two removed files whose
/// tombstone that revision concluded.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_reads_each_chain_revision_once_however_many_entries_name_it() {
    with_lost_reads(|writer, repository, counting| async move {
        let (nodes, revisions) = edited_tree(&writer, 600, 2).await;
        let (first, last) = (nodes[0], nodes[nodes.len() - 1]);
        assert_ne!(NodeBlock::index(first.0), NodeBlock::index(last.0));
        let before = revisions[0];
        let side = state_of(&writer, before).await;
        let address = Address {
            hash: hash_slice(b"side"),
            context: first.1,
        };
        modify(&side, &writer, first.0, address, NodeFlags::StagedModify).await;
        let produced = commit_in_memory(&writer, &side, before, branch_id()).await;
        let latest = state_of(&repository, *revisions.last().expect("a revision")).await;
        let mut entries = Vec::new();
        for (node, file) in [first, last] {
            entries.push(
                held_entry(
                    &repository,
                    &latest,
                    node,
                    file,
                    chain(produced, elsewhere()),
                )
                .await,
            );
        }
        for path in ["gone-a.bin", "gone-b.bin"] {
            entries.push(WalkEntry {
                index: 0,
                file: file_named(path).address.context,
                presence: Presence::Removed { path: path.into() },
                latest: Latest {
                    deleted: Some(produced),
                    ..chain(produced, elsewhere())
                },
            });
        }
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.index = index as u32;
        }
        counting.count_reads_of(produced);
        let mut walk = CaughtUpWalk::new(repository.clone(), latest);
        let mut results = Vec::new();
        walk.walk(&mut entries, &mut results)
            .await
            .expect("Failed to walk");
        assert_eq!(results.len(), 4);
        assert_eq!(counting.reads_of(produced), 1);
    })
    .await;
}

/// A walk releases what it holds before an entry once it holds more blocks than two per hop of a
/// walk that spends its whole budget, among the entries of one node block too: 200 files of one
/// node block, each edited in a revision of its own, hold no more than that and one entry's reads.
#[tokio::test]
async fn a_walk_within_one_node_block_holds_no_more_blocks_than_its_bound() {
    in_memory_run(|repository| async move {
        let branch = branch_id();
        let state = State::new();
        let mut files = Vec::with_capacity(200);
        for index in 0..200 {
            let name = format!("f{index:03}.bin");
            let like = file(&name);
            files.push((
                add(&state, repository.clone(), ROOT_NODE, like, &name).await,
                like,
            ));
        }
        assert!(
            files
                .iter()
                .all(|(node, _)| NodeBlock::index(*node) == NodeBlock::index(files[0].0)),
            "the files share a node block"
        );
        let base = commit_in_memory(&repository, &state, Hash::default(), branch).await;
        let side = commit_editing(&repository, base, files[0], "side", branch_id()).await;
        let mut latest = base;
        for &edited in &files {
            latest = commit_editing(&repository, latest, edited, "edited", branch).await;
        }
        let state = state_of(&repository, latest).await;
        let mut entries = Vec::with_capacity(files.len());
        for (index, &(node, like)) in files.iter().enumerate() {
            let mut entry = held_entry(
                &repository,
                &state,
                node,
                like.address.context,
                chain(side, elsewhere()),
            )
            .await;
            entry.index = index as u32;
            entries.push(entry);
        }
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut results = Vec::new();
        walk.walk(&mut entries, &mut results)
            .await
            .expect("Failed to walk");
        assert_eq!(results.len(), files.len());
        assert!(
            results
                .iter()
                .all(|walked| matches!(walked.relation, Relation::Behind { .. })),
            "{results:?}"
        );
        let one_entry = 2 * 2;
        assert!(
            walk.peak_held_blocks() <= 2 * (HOP_BUDGET as usize + 1) + one_entry,
            "{} blocks held",
            walk.peak_held_blocks()
        );
    })
    .await;
}

/// A kept chain whose file the latest revision holds at another node and path than the chain
/// revision does, so neither first lookup of `K_c` finds it there, built in memory: `K_c` carries
/// the holder's edit at the same node and path, and the chain revision carries `K_c`. Below the
/// chain revision, `moved` holds the file at the latest revision's path, which the chain revision
/// lacks, numbered above the holder's edit, with `other`, another file, at the file's old path.
struct MovedFromKept {
    file: Context,
    content: Hash,
    edit: (Hash, NodeID),
    k_c: (Hash, NodeID),
    chain: Hash,
    moved: (Hash, NodeID),
    other: NodeID,
    /// A revision above the chain revision holding the file at its new node and path.
    moved_latest: (Hash, NodeID),
}

/// The revision on `parent` that moves `node`, the file `like`, to `g.bin` at a new node holding
/// `content`, and adds a file named `replace` at the root where given: the revision, the file's
/// new node, and the other file's node, `0` where none.
async fn moving(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    (node, like): (NodeID, Node),
    content: &str,
    replace: Option<&str>,
) -> (Hash, NodeID, NodeID) {
    let state = state_of(repository, parent).await;
    let moved = Node {
        address: holding(like, content),
        ..file("g.bin")
    };
    let moved = add(&state, repository.clone(), ROOT_NODE, moved, "g.bin").await;
    state
        .node_delete(repository.clone(), node)
        .await
        .expect("Failed to delete the file");
    let other = match replace {
        Some(name) => add(&state, repository.clone(), ROOT_NODE, file(name), name).await,
        None => 0,
    };
    let revision = commit_in_memory(repository, &state, parent, branch_id()).await;
    (revision, moved, other)
}

async fn moved_from_kept(repository: &Arc<RepositoryContext>) -> MovedFromKept {
    let branch = branch_id();
    let state = State::new();
    let f = file("f.bin");
    let node = add(&state, repository.clone(), ROOT_NODE, f, "f.bin").await;
    let base = commit_in_memory(repository, &state, Hash::default(), branch).await;
    let edit = commit_editing(repository, base, (node, f), "edit", branch).await;
    let k_c = carried_by(
        repository,
        edit,
        node,
        "edit",
        [(edit, node), (Hash::default(), 0)],
    )
    .await;
    let between = carried_by(
        repository,
        k_c,
        node,
        "edit",
        [(k_c, node), (Hash::default(), 0)],
    )
    .await;
    let chain = carried_by(
        repository,
        between,
        node,
        "edit",
        [(k_c, node), (Hash::default(), 0)],
    )
    .await;
    let (moved, moved_node, other) =
        moving(repository, k_c, (node, f), "edit", Some("f.bin")).await;
    let (moved_latest, latest_node, _) = moving(repository, chain, (node, f), "edit", None).await;
    MovedFromKept {
        file: f.address.context,
        content: content_at(repository, edit, node).await,
        edit: (edit, node),
        k_c: (k_c, node),
        chain,
        moved: (moved, moved_node),
        other,
        moved_latest: (moved_latest, latest_node),
    }
}

/// The relation, against `fixture`'s chain marked `kept`, of the latest revision on its
/// `moved_latest` whose file history names `slots`, which `writer` commits and `repository` walks.
async fn moved_relation(
    (writer, repository): (&Arc<RepositoryContext>, &Arc<RepositoryContext>),
    fixture: &MovedFromKept,
    kept: Kept,
    slots: [(Hash, NodeID); 2],
) -> Relation {
    let (parent, node) = fixture.moved_latest;
    let latest = carried_by(writer, parent, node, "latest", slots).await;
    let state = state_of(repository, latest).await;
    let at = Latest {
        kept,
        ..chain(fixture.chain, fixture.content)
    };
    let entry = held_entry(repository, &state, node, fixture.file, at).await;
    walk_one(repository, state, entry, HOP_BUDGET).await
}

/// Where the kept lookup meets a block of the chain revision the store no longer holds, and what
/// settles the entry after it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LostAt {
    /// The latest revision's path; a later lookup at `K_c`, by its own path, settles ahead.
    LatestPath,
    /// A hop's path, the latest revision's missing cleanly; a later line at `K_c` settles ahead.
    HopPath,
    /// The latest revision's node ID, where its path finds the file at once, which alone settles
    /// ahead, as the line reaches `K_c` only as a revision the store no longer holds.
    LatestNodeThenPath,
    /// The latest revision's node ID, where its path misses cleanly: a later hop's path finds
    /// `K_c`, which that hop isn't, and the read left short answers indeterminate, not behind.
    LatestNodeMissed,
}

impl LostAt {
    const ALL: [Self; 4] = [
        Self::LatestPath,
        Self::HopPath,
        Self::LatestNodeThenPath,
        Self::LatestNodeMissed,
    ];

    fn expected(self) -> Relation {
        match self {
            Self::LatestNodeMissed => Relation::Indeterminate { hops: 0 },
            Self::LatestPath | Self::HopPath | Self::LatestNodeThenPath => {
                Relation::Ahead { hops: 1 }
            }
        }
    }
}

/// A chain marked kept, `K_c` carrying the holder's edit of `f.bin`, whose path lies in node block
/// 0; the store loses the chain revision's node block 2, which holds `fill/new`, past 1,030 files
/// in `fill`. The latest revision holds the file as `lost` says: at `fill/new/g.bin` or `h.bin` at
/// a node past the chain revision's tree, or at `h.bin` or `f.bin` at a node in block 2. Answers
/// the relation.
async fn lost_kept_lookup(
    writer: &Arc<RepositoryContext>,
    repository: &Arc<RepositoryContext>,
    counting: &Arc<crate::paged_remote::CountingStore>,
    lost: LostAt,
) -> Relation {
    let branch = branch_id();
    let state = State::new();
    let f = file("f.bin");
    let node = add(&state, writer.clone(), ROOT_NODE, f, "f.bin").await;
    let fill = add(&state, writer.clone(), ROOT_NODE, directory("fill"), "fill").await;
    for index in 0..1_030 {
        let name = format!("x{index:04}");
        add(&state, writer.clone(), fill, file(&name), &name).await;
    }
    let new = add(&state, writer.clone(), fill, directory("new"), "new").await;
    assert_eq!(NodeBlock::index(node), 0);
    assert_eq!(NodeBlock::index(fill), 0);
    assert_eq!(NodeBlock::index(new), 2);
    let base = commit_in_memory(writer, &state, Hash::default(), branch).await;
    let edit = commit_editing(writer, base, (node, f), "edit", branch).await;
    let k_c = carried_by(
        writer,
        edit,
        node,
        "edit",
        [(edit, node), (Hash::default(), 0)],
    )
    .await;
    let between = carried_by(
        writer,
        k_c,
        node,
        "edit",
        [(k_c, node), (Hash::default(), 0)],
    )
    .await;
    let chain_revision = carried_by(
        writer,
        between,
        node,
        "edit",
        [(k_c, node), (Hash::default(), 0)],
    )
    .await;
    let moved_to = async |parent: Hash, past_chain: bool, (under, name): (NodeID, &str)| {
        let state = state_of(writer, parent).await;
        if past_chain {
            let more = add(&state, writer.clone(), ROOT_NODE, directory("more"), "more").await;
            for index in 0..520 {
                let name = format!("y{index:04}");
                add(&state, writer.clone(), more, file(&name), &name).await;
            }
        }
        state
            .node_delete(writer.clone(), node)
            .await
            .expect("Failed to delete the file");
        let moved = Node {
            address: holding(f, "edit"),
            ..file(name)
        };
        let moved = add(&state, writer.clone(), under, moved, name).await;
        let revision = commit_in_memory(writer, &state, parent, branch_id()).await;
        (revision, moved)
    };
    let (past_chain, at) = match lost {
        LostAt::LatestPath => (true, (new, "g.bin")),
        LostAt::HopPath => (true, (ROOT_NODE, "h.bin")),
        LostAt::LatestNodeThenPath => (false, (ROOT_NODE, "f.bin")),
        LostAt::LatestNodeMissed => (false, (ROOT_NODE, "h.bin")),
    };
    let (latest_parent, latest_node) = moved_to(chain_revision, past_chain, at).await;
    assert_eq!(
        NodeBlock::index(latest_node),
        if past_chain { 3 } else { 2 },
        "{lost:?}"
    );
    let none = (Hash::default(), 0);
    let slots = match lost {
        LostAt::HopPath => [moved_to(k_c, false, (new, "g.bin")).await, (k_c, node)],
        LostAt::LatestPath | LostAt::LatestNodeThenPath => [(k_c, node), none],
        LostAt::LatestNodeMissed => [(edit, node), none],
    };
    let latest = carried_by(writer, latest_parent, latest_node, "latest", slots).await;
    counting.lose_reads_of([node_block(writer, chain_revision, 2).await]);
    if lost == LostAt::LatestNodeThenPath {
        counting.lose_reads_of([k_c]);
    }
    let state = state_of(repository, latest).await;
    let at = Latest {
        kept: Kept::Yes,
        ..chain(chain_revision, content_at(writer, edit, node).await)
    };
    let entry = held_entry(repository, &state, latest_node, f.address.context, at).await;
    walk_one(repository, state, entry, HOP_BUDGET).await
}

/// A read the kept lookup makes of a block the store no longer holds, along a probed path in the
/// chain revision, from the latest revision or from a hop, or at the latest revision's node ID
/// there, leaves the lookup open, with the read left short: a later lookup that finds `K_c` settles
/// the entry, and a node ID lost goes on to the latest revision's path at once.
#[tokio::test]
async fn a_lost_block_in_one_kept_lookup_leaves_the_next_lookup_open() {
    let mut relations = Vec::with_capacity(LostAt::ALL.len());
    for lost in LostAt::ALL {
        let relation = Arc::new(std::sync::Mutex::new(None));
        let answered = relation.clone();
        with_lost_reads(|writer, repository, counting| async move {
            let walked = lost_kept_lookup(&writer, &repository, &counting, lost).await;
            *answered.lock().expect("the answer") = Some(walked);
        })
        .await;
        relations.push((lost, relation.lock().expect("the answer").take()));
    }
    assert_eq!(
        relations,
        LostAt::ALL.map(|lost| (lost, Some(lost.expected())))
    );
}

/// A history slot naming a node the older revision's tree doesn't have, as a history written
/// wrongly records, ends its line as a slot naming another file does, rather than failing the walk.
/// So does it below the bound on a kept chain whose first lookups of `K_c` missed the file, where
/// the walk would look `K_c` up by the path of the slot's node, and so does a slot naming a node
/// that holds another file there: the line ends without that lookup, and the other line, reaching
/// `K_c`, settles ahead at its own hop.
#[tokio::test]
async fn a_slot_naming_a_node_past_the_tree_ends_its_line() {
    in_memory_run(|repository| async move {
        let (node, [first, _, third], file) = three_edits(&repository).await;
        let past =
            ((NodeBlock::index(node) + 64) * lore_revision::node::BLOCK_NODE_COUNT) as NodeID;
        let latest = with_history(&repository, third, node, |history| {
            history.node[0] = past;
        })
        .await;
        let state = state_of(&repository, latest).await;
        let entry = held_entry(&repository, &state, node, file, chain(first, elsewhere())).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Behind { hops: 0 }
        );

        let fixture = moved_from_kept(&repository).await;
        let moved = fixture.moved.0;
        let past = ((NodeBlock::index(fixture.moved.1) + 64) * BLOCK_NODE_COUNT) as NodeID;
        for slot in [past, fixture.other] {
            assert_eq!(
                moved_relation(
                    (&repository, &repository),
                    &fixture,
                    Kept::RenamedSinceEdit,
                    [(moved, slot), fixture.k_c]
                )
                .await,
                Relation::Ahead { hops: 1 },
                "slot node {slot}"
            );
        }
    })
    .await;
}

/// On a chain marked [`Kept::RenamedSinceEdit`] whose first lookups of `K_c` missed the file, a
/// line below the bound at a path the chain revision lacks leaves `K_c` unfound, and resolves no
/// revisions back to the holder's edit; a later line reaching the holder's edit, whose path finds
/// `K_c`, a carry above it, then resolves them and settles ahead. So it does where the store no
/// longer holds the first line's node block: that line's lookup is left short, and the later
/// line still looks `K_c` up by its path.
#[tokio::test]
async fn a_kept_chain_resolves_the_edits_at_the_first_line_that_finds_k_c_by_its_path() {
    with_lost_reads(|writer, repository, counting| async move {
        let fixture = moved_from_kept(&writer).await;
        let slots = [fixture.moved, fixture.edit];
        let relation = async || {
            moved_relation(
                (&writer, &repository),
                &fixture,
                Kept::RenamedSinceEdit,
                slots,
            )
            .await
        };
        assert_eq!(relation().await, Relation::Ahead { hops: 2 });
        let (moved, moved_node) = fixture.moved;
        let lost = node_block(&writer, moved, NodeBlock::index(moved_node)).await;
        counting.lose_reads_of([lost]);
        assert_eq!(relation().await, Relation::Ahead { hops: 2 });
    })
    .await;
}

/// On a chain marked [`Kept::Yes`], a history slot that names `K_c`'s revision at a node holding
/// another file, as a reused node ID leaves it, isn't `K_c`: the line ends there, below the bound.
#[tokio::test]
async fn a_kept_chain_counts_its_first_slot_only_at_the_files_node() {
    in_memory_run(|repository| async move {
        let branch = branch_id();
        let state = State::new();
        let f = file("f.bin");
        let g = file("g.bin");
        let node = add(&state, repository.clone(), ROOT_NODE, f, "f.bin").await;
        let other = add(&state, repository.clone(), ROOT_NODE, g, "g.bin").await;
        let first = commit_in_memory(&repository, &state, Hash::default(), branch).await;
        let second = commit_editing(&repository, first, (node, f), "second", branch).await;
        let third = commit_editing(&repository, second, (node, f), "third", branch).await;
        let latest = with_history(&repository, third, node, |history| {
            assert_eq!(history.revision[0], second);
            history.node[0] = other;
        })
        .await;
        let state = state_of(&repository, latest).await;
        let at = Latest {
            kept: Kept::Yes,
            ..chain(third, elsewhere())
        };
        let entry = held_entry(&repository, &state, node, f.address.context, at).await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Behind { hops: 0 }
        );
    })
    .await;
}

/// A history slot naming a node of the older revision's tree that holds another file, as a reused
/// node id leaves it, ends its line there: the walk compares neither that file's content nor the
/// slot's revision with the chain's, though the chain names both.
#[tokio::test]
async fn a_slot_naming_a_node_that_holds_another_file_ends_its_line() {
    in_memory_run(|repository| async move {
        let branch = branch_id();
        let state = State::new();
        let f = file("f.bin");
        let g = file("g.bin");
        let node = add(&state, repository.clone(), ROOT_NODE, f, "f.bin").await;
        let other = add(&state, repository.clone(), ROOT_NODE, g, "g.bin").await;
        let first = commit_in_memory(&repository, &state, Hash::default(), branch).await;
        let second = commit_editing(&repository, first, (node, f), "second", branch).await;
        let third = commit_editing(&repository, second, (node, f), "third", branch).await;
        let latest = with_history(&repository, third, node, |history| {
            assert_eq!(history.revision[0], second);
            history.node[0] = other;
        })
        .await;
        let state = state_of(&repository, latest).await;
        let other_content = content_at(&repository, second, other).await;
        let entry = held_entry(
            &repository,
            &state,
            node,
            f.address.context,
            chain(second, other_content),
        )
        .await;
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Behind { hops: 0 }
        );
    })
    .await;
}

/// One walk of held and removed entries, given out of order, answers each as walking it alone
/// does: a held file ahead and one behind, and a removed file carrying the delete, one with no
/// tombstone, and one whose tombstone's delete the store no longer holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_walk_of_held_and_removed_entries_answers_each_as_it_alone_is_answered() {
    run("caught_up_mixed", &TREE, |instance| async move {
        let fixture = deleted_fixture(&instance).await;
        let latest = fixture.merged;
        let first = revision_state(&instance, fixture.main).await.parent_self();
        let deleted = file_id(&instance, fixture.concluded, F).await;
        let top = file_id(&instance, latest, "Top.txt").await;
        let tombstone = Latest {
            deleted: Some(fixture.deleted),
            ..chain_at(&instance, fixture.concluded, F).await
        };
        let cases = [
            ("Top.txt", top, chain_at(&instance, first, "Top.txt").await),
            ("Top.txt", top, chain(fixture.concluded, elsewhere())),
            (F, deleted, tombstone),
            (
                F,
                deleted,
                Latest {
                    deleted: None,
                    ..tombstone
                },
            ),
            (
                F,
                deleted,
                Latest {
                    deleted: Some(hash_slice(b"a pruned revision")),
                    ..tombstone
                },
            ),
        ];
        let state = revision_state(&instance, latest).await;
        let mut entries = Vec::with_capacity(cases.len());
        let mut alone = Vec::with_capacity(cases.len());
        for (index, (path, file, chained)) in cases.into_iter().enumerate() {
            let mut entry = entry_at(&instance, latest, path, file, chained).await;
            entry.index = index as u32;
            alone.push(
                walk_one(
                    &instance.repository,
                    state.clone(),
                    entry.clone(),
                    HOP_BUDGET,
                )
                .await,
            );
            entries.push(entry);
        }
        assert!(matches!(alone[0], Relation::Ahead { .. }), "{:?}", alone[0]);
        assert!(
            matches!(alone[1], Relation::Behind { .. }),
            "{:?}",
            alone[1]
        );
        assert_eq!(
            alone[2..],
            [
                Relation::CarriesDelete,
                Relation::NotInBranch,
                Relation::Indeterminate { hops: 0 }
            ]
        );
        entries.reverse();
        let mut walk = CaughtUpWalk::new(instance.repository.clone(), state);
        let mut results = Vec::new();
        walk.walk(&mut entries, &mut results)
            .await
            .expect("Failed to walk");
        results.sort_unstable_by_key(|walked| walked.index);
        assert_eq!(
            results
                .iter()
                .map(|walked| walked.relation)
                .collect::<Vec<_>>(),
            alone
        );
    })
    .await;
}

/// A deletion line that meets a revision the store no longer holds answers each deletion it
/// settled above that revision as a walk for that deletion alone does, and leaves the one it was
/// still looking for indeterminate: a deletion whose revision it met is carried, one a merge above
/// it removed is followed to the merge's other parent and carried, and one it passed without
/// meeting is absent.
#[tokio::test]
async fn a_deletion_line_keeps_what_it_met_before_a_revision_the_store_no_longer_holds() {
    in_memory_run(|repository| async move {
        let state = State::new();
        let mut files = Vec::new();
        for name in ["a.bin", "b.bin", "c.bin", "d.bin"] {
            let like = file(name);
            files.push((
                add(&state, repository.clone(), ROOT_NODE, like, name).await,
                like,
            ));
        }
        let [a, b, c, d] = [files[0], files[1], files[2], files[3]];
        let base = commit_in_memory(&repository, &state, Hash::default(), branch_id()).await;
        let b_deleted = commit_deleting(&repository, base, b.0, branch_id()).await;
        let edited = commit_editing(&repository, b_deleted, c, "edited", branch_id()).await;
        let cut = rewired(&repository, edited, |state| {
            state.set_parent_self(hash_slice(b"a pruned revision"));
        })
        .await;
        let d_deleted = commit_deleting(&repository, base, d.0, branch_id()).await;
        let side = commit_editing(&repository, d_deleted, c, "side", branch_id()).await;
        let side_top = commit_editing(&repository, side, c, "side top", branch_id()).await;
        let removed_d = commit_deleting(&repository, cut, d.0, branch_id()).await;
        let merged_d = rewired(&repository, removed_d, |state| {
            state.set_parent_other(d_deleted);
        })
        .await;
        let a_deleted = commit_deleting(&repository, merged_d, a.0, branch_id()).await;
        let latest = commit_editing(&repository, a_deleted, c, "latest", branch_id()).await;
        let number = async |revision| state_of(&repository, revision).await.revision_number();
        assert!(
            number(side_top).await > number(cut).await,
            "the line passes the deletion never held on it before the revision it can't read"
        );
        let sought = [
            SoughtDeletion {
                path: "a.bin",
                deleted: a_deleted,
                deleted_number: number(a_deleted).await,
            },
            SoughtDeletion {
                path: "b.bin",
                deleted: b_deleted,
                deleted_number: number(b_deleted).await,
            },
            SoughtDeletion {
                path: "d.bin",
                deleted: d_deleted,
                deleted_number: number(d_deleted).await,
            },
            SoughtDeletion {
                path: "e.bin",
                deleted: side_top,
                deleted_number: number(side_top).await,
            },
        ];
        let expected = [
            Carried::Carries,
            Carried::Indeterminate,
            Carried::Carries,
            Carried::Absent,
        ];
        assert_alone_and_together(&repository, latest, &sought, &expected).await;
    })
    .await;
}

/// A deletion line in memory, written through `writer`: `b.bin` deleted at `b_deleted` on top of
/// `base`, then `c.bin` edited at each of `edits`, oldest first, and at `latest`; and `aside`, a
/// revision off the line numbered as the newest edit. Where `cut`, the oldest edit names a parent
/// the store doesn't hold.
struct EditedLine {
    b_deleted: Hash,
    edits: [Hash; 3],
    latest: Hash,
    aside: Hash,
}

async fn edited_line(writer: &Arc<RepositoryContext>, cut: bool) -> EditedLine {
    let state = State::new();
    let b = add(&state, writer.clone(), ROOT_NODE, file("b.bin"), "b.bin").await;
    let like = file("c.bin");
    let c = (
        add(&state, writer.clone(), ROOT_NODE, like, "c.bin").await,
        like,
    );
    let base = commit_in_memory(writer, &state, Hash::default(), branch_id()).await;
    let b_deleted = commit_deleting(writer, base, b, branch_id()).await;
    let mut parent = b_deleted;
    let mut edits = [Hash::default(); 3];
    for (at, edit) in edits.iter_mut().enumerate() {
        *edit = commit_editing(writer, parent, c, &format!("edit {at}"), branch_id()).await;
        if cut && at == 0 {
            *edit = rewired(writer, *edit, |state| {
                state.set_parent_self(hash_slice(b"a pruned revision"));
            })
            .await;
        }
        parent = *edit;
    }
    let latest = commit_editing(writer, parent, c, "latest", branch_id()).await;
    let mut aside = base;
    for at in 0..edits.len() + 1 {
        aside = commit_editing(writer, aside, c, &format!("aside {at}"), branch_id()).await;
    }
    EditedLine {
        b_deleted,
        edits,
        latest,
        aside,
    }
}

/// Checks that the deletion walk from `latest` answers each of `sought` as `expected` says, walked
/// alone and all together, with 1 and with 4 comparisons in flight.
async fn assert_alone_and_together(
    repository: &Arc<RepositoryContext>,
    latest: Hash,
    sought: &[SoughtDeletion<'_>],
    expected: &[Carried],
) {
    for permits in [1, 4] {
        for (at, alone) in expected.iter().enumerate() {
            let walked = carried(
                repository.clone(),
                state_of(repository, latest).await,
                &sought[at..=at],
                HOP_BUDGET,
                permits,
            )
            .await
            .expect("Failed to walk");
            assert_eq!(
                walked,
                [*alone],
                "{} alone, {permits} in flight",
                sought[at].path
            );
        }
        let walked = carried(
            repository.clone(),
            state_of(repository, latest).await,
            sought,
            HOP_BUDGET,
            permits,
        )
        .await
        .expect("Failed to walk");
        assert_eq!(walked, expected, "{permits} in flight");
    }
}

/// Three revisions holding `a/x.bin` and `z/x.bin` in two node blocks other than the root's, the
/// second editing `a/x.bin` and the third `z/x.bin`, through `writer`: the last two, and the hashes
/// of the third's root node block and of its node blocks holding `a/x.bin` and `z/x.bin`.
async fn paths_in_further_blocks(writer: &Arc<RepositoryContext>) -> ([Hash; 2], [Hash; 3]) {
    let state = State::new();
    let a = add(&state, writer.clone(), ROOT_NODE, directory("a"), "a").await;
    let z = add(&state, writer.clone(), ROOT_NODE, directory("z"), "z").await;
    fill_node_block(writer, &state, ROOT_NODE, "fill").await;
    let like = file_named("x.bin");
    let in_a = add(&state, writer.clone(), a, like, "x.bin").await;
    fill_node_block(writer, &state, a, "fill").await;
    let in_z = add(&state, writer.clone(), z, like, "x.bin").await;
    let blocks = [ROOT_NODE, in_a, in_z].map(NodeBlock::index);
    assert!(blocks[0] < blocks[1] && blocks[1] < blocks[2], "{blocks:?}");
    let added = commit_in_memory(writer, &state, Hash::default(), branch_id()).await;
    let first = commit_editing(writer, added, (in_a, like), "edited", branch_id()).await;
    let second = commit_editing(writer, first, (in_z, like), "edited", branch_id()).await;
    (
        [first, second],
        [
            node_block(writer, second, blocks[0]).await,
            node_block(writer, second, blocks[1]).await,
            node_block(writer, second, blocks[2]).await,
        ],
    )
}

/// A line walk whose lookup at its start meets a block the store no longer holds fails with that
/// read's failure before it compares any revision: it reads no revision below its start, though
/// another of its paths is absent at the start.
#[tokio::test]
async fn a_line_walk_whose_start_lookup_meets_a_lost_block_reads_no_further_revision() {
    with_lost_reads(|writer, repository, counting| async move {
        let ([first, second], [_, _, z_block]) = paths_in_further_blocks(&writer).await;
        counting.lose_reads_of([z_block]);
        counting.count_reads_of(first);
        let err = walk_line(
            repository.clone(),
            state_of(&repository, second).await,
            vec!["b.bin".to_string(), "z/x.bin".to_string()],
            0,
            &LineWalks::new(2),
        )
        .await
        .expect_err("a lost block fails the walk");
        assert!(err.is_address_not_found(), "{err:?}");
        assert_eq!(counting.reads_of(first), 0);
    })
    .await;
}

/// A line walk cancelled while the first [`LOOKUPS`] lookups at its start are in flight fails as
/// cancelled and starts no lookup of the next: the one path past them, whose lookup's read fails
/// as disconnected, would fail the walk so.
#[tokio::test]
async fn a_line_walk_cancelled_during_its_first_lookups_starts_no_further_lookup() {
    with_lost_reads(|writer, repository, counting| async move {
        let ([_, second], [root_block, _, z_block]) = paths_in_further_blocks(&writer).await;
        let mut paths: Vec<String> = (0..LOOKUPS).map(|at| format!("d{at:02}.bin")).collect();
        paths.push("z/x.bin".to_string());
        counting.fail_reads_of([z_block]);
        counting.hold_reads_of([root_block]);
        let cancellation = Cancellation::new();
        let canceller = release_once_held(&counting, 1, Some(cancellation.clone()));
        let walked = LORE_CONTEXT
            .scope(
                cancelled_by(cancellation),
                walk_line(
                    repository.clone(),
                    state_of(&repository, second).await,
                    paths,
                    0,
                    &LineWalks::new(2),
                ),
            )
            .await;
        assert_eq!(canceller.await.expect("The canceller failed"), 1);
        let err = walked.expect_err("a cancelled walk answers nothing");
        assert!(err.is_cancelled(), "{err:?}");
    })
    .await;
}

/// A line walk whose first start lookup meets a block the store no longer holds starts no further
/// lookup: the one path past the first [`LOOKUPS`], whose lookup's read fails as disconnected,
/// would fail the walk so.
#[tokio::test]
async fn a_line_walk_whose_first_start_lookup_meets_a_lost_block_starts_no_further_lookup() {
    with_lost_reads(|writer, repository, counting| async move {
        let ([_, second], [_, a_block, z_block]) = paths_in_further_blocks(&writer).await;
        let mut paths: Vec<String> = (1..LOOKUPS).map(|at| format!("d{at:02}.bin")).collect();
        paths.extend(["a/x.bin".to_string(), "z/x.bin".to_string()]);
        counting.lose_reads_of([a_block]);
        counting.fail_reads_of([z_block]);
        let err = walk_line(
            repository.clone(),
            state_of(&repository, second).await,
            paths,
            0,
            &LineWalks::new(2),
        )
        .await
        .expect_err("a lost block fails the walk");
        assert!(err.is_address_not_found(), "{err:?}");
    })
    .await;
}

/// Adds a directory `name` below `parent` of `state`, through `writer`, holding a node block's
/// worth of files, so that the nodes added after it are in a later node block.
async fn fill_node_block(
    writer: &Arc<RepositoryContext>,
    state: &State,
    parent: NodeID,
    name: &str,
) {
    let fill = add(state, writer.clone(), parent, directory(name), name).await;
    for at in 0..BLOCK_NODE_COUNT {
        let name = format!("f{at}.bin");
        add(state, writer.clone(), fill, file_named(&name), &name).await;
    }
}

/// The hash of node block `index` of `revision`, written through `writer`.
pub(super) async fn node_block(
    writer: &Arc<RepositoryContext>,
    revision: Hash,
    index: usize,
) -> Hash {
    let state = state_of(writer, revision).await;
    state
        .block(writer.clone(), index)
        .await
        .expect("Failed to read the node block");
    state.block_hash_for_tests(index).expect("The block's hash")
}

/// A deletion line whose comparison with an older revision fails, as the store no longer holds a
/// block of that revision, answers as a walk for each deletion alone does, whatever comparisons
/// below it ended first: a deletion it passed without meeting is absent, and one below the
/// revision is indeterminate.
#[tokio::test]
async fn a_deletion_line_whose_comparison_meets_a_lost_block_answers_each_deletion_as_alone() {
    with_lost_reads(|writer, repository, counting| async move {
        let line = edited_line(&writer, false).await;
        counting.lose_reads_of([node_block(&writer, line.edits[0], 0).await]);
        let number = async |revision| state_of(&writer, revision).await.revision_number();
        assert_eq!(number(line.aside).await, number(line.edits[2]).await);
        let sought = [
            SoughtDeletion {
                path: "b.bin",
                deleted: line.b_deleted,
                deleted_number: number(line.b_deleted).await,
            },
            SoughtDeletion {
                path: "z.bin",
                deleted: line.aside,
                deleted_number: number(line.aside).await,
            },
        ];
        let expected = [Carried::Indeterminate, Carried::Absent];
        assert_alone_and_together(&repository, line.latest, &sought, &expected).await;
    })
    .await;
}

/// A deletion line answers a lookup that meets a lost block per path, so the answers don't depend
/// on how many comparisons are in flight. `a/x.bin` is settled one comparison above the revision that concluded
/// the delete of `z/x.bin`, where the store no longer holds the block `a/x.bin`'s lookup needs: a
/// comparison issued before `a/x.bin` was settled still looks it up there, and its miss counts for
/// nothing, so the line still meets `z/x.bin`'s delete. And a block only a live path's lookup needs,
/// `z/x.bin` in a revision above `w.bin`'s delete, leaves that path unknown and the line goes on to
/// meet `w.bin`'s delete. A path left unknown at a comparison counts as unknown further back too,
/// though a comparison issued while it was live finds it held there, and is indeterminate only for
/// a deletion numbered below that comparison's newer revision, as a walk for that deletion alone
/// stops at it.
#[tokio::test]
async fn a_deletion_line_answers_a_lost_block_per_path_whatever_is_in_flight() {
    with_lost_reads(|writer, repository, counting| async move {
        let number = async |revision| state_of(&writer, revision).await.revision_number();

        let state = State::new();
        let a = add(&state, writer.clone(), ROOT_NODE, directory("a"), "a").await;
        let z = add(&state, writer.clone(), ROOT_NODE, directory("z"), "z").await;
        let w = add(
            &state,
            writer.clone(),
            ROOT_NODE,
            file_named("w.bin"),
            "w.bin",
        )
        .await;
        fill_node_block(&writer, &state, ROOT_NODE, "fill").await;
        let like = file_named("x.bin");
        let in_a = add(&state, writer.clone(), a, like, "x.bin").await;
        fill_node_block(&writer, &state, a, "fill").await;
        let in_z = add(&state, writer.clone(), z, like, "x.bin").await;
        assert!(NodeBlock::index(in_a) > NodeBlock::index(w));
        assert!(NodeBlock::index(in_z) > NodeBlock::index(in_a));
        let base = commit_in_memory(&writer, &state, Hash::default(), branch_id()).await;
        let z_deleted = commit_deleting(&writer, base, in_z, branch_id()).await;
        let a_edited =
            commit_editing(&writer, z_deleted, (in_a, like), "edited", branch_id()).await;
        let a_deleted = commit_deleting(&writer, a_edited, in_a, branch_id()).await;
        let w_like = file_named("w.bin");
        let latest = commit_editing(&writer, a_deleted, (w, w_like), "latest", branch_id()).await;
        counting.lose_reads_of([node_block(&writer, z_deleted, NodeBlock::index(in_a)).await]);
        let sought = [
            SoughtDeletion {
                path: "a/x.bin",
                deleted: a_deleted,
                deleted_number: number(a_deleted).await,
            },
            SoughtDeletion {
                path: "z/x.bin",
                deleted: z_deleted,
                deleted_number: number(z_deleted).await,
            },
        ];
        assert_alone_and_together(&repository, latest, &sought, &[Carried::Carries; 2]).await;

        let state = State::new();
        let w = add(
            &state,
            writer.clone(),
            ROOT_NODE,
            file_named("w.bin"),
            "w.bin",
        )
        .await;
        let y_like = file_named("y.bin");
        let y = add(&state, writer.clone(), ROOT_NODE, y_like, "y.bin").await;
        let z = add(&state, writer.clone(), ROOT_NODE, directory("z"), "z").await;
        fill_node_block(&writer, &state, ROOT_NODE, "fill").await;
        let in_z = add(&state, writer.clone(), z, like, "x.bin").await;
        assert!(NodeBlock::index(in_z) > NodeBlock::index(w));
        let base = commit_in_memory(&writer, &state, Hash::default(), branch_id()).await;
        let w_deleted = commit_deleting(&writer, base, w, branch_id()).await;
        let above = commit_editing(&writer, w_deleted, (y, y_like), "above", branch_id()).await;
        let z_deleted = commit_deleting(&writer, above, in_z, branch_id()).await;
        let latest = commit_editing(&writer, z_deleted, (y, y_like), "latest", branch_id()).await;
        counting.lose_reads_of([node_block(&writer, above, NodeBlock::index(in_z)).await]);
        let sought = [
            SoughtDeletion {
                path: "z/x.bin",
                deleted: z_deleted,
                deleted_number: number(z_deleted).await,
            },
            SoughtDeletion {
                path: "w.bin",
                deleted: w_deleted,
                deleted_number: number(w_deleted).await,
            },
        ];
        assert_alone_and_together(&repository, latest, &sought, &[Carried::Carries; 2]).await;

        let state = State::new();
        let p_like = file_named("p.bin");
        let p = add(&state, writer.clone(), ROOT_NODE, p_like, "p.bin").await;
        let q_like = file_named("q.bin");
        let q = add(&state, writer.clone(), ROOT_NODE, q_like, "q.bin").await;
        let base = commit_in_memory(&writer, &state, Hash::default(), branch_id()).await;
        let p_edited = commit_editing(&writer, base, (p, p_like), "edited", branch_id()).await;
        let p_deleted = commit_deleting(&writer, p_edited, p, branch_id()).await;
        let latest = commit_editing(&writer, p_deleted, (q, q_like), "latest", branch_id()).await;
        let mut off_line = [base; 2];
        for at in 0..2 {
            let parent = if at == 0 { base } else { off_line[at - 1] };
            off_line[at] = commit_editing(
                &writer,
                parent,
                (q, q_like),
                &format!("aside {at}"),
                branch_id(),
            )
            .await;
        }
        assert_eq!(number(off_line[0]).await, number(p_edited).await);
        assert_eq!(number(off_line[1]).await, number(p_deleted).await);
        counting.lose_reads_of([node_block(&writer, p_edited, NodeBlock::index(p)).await]);
        let sought = [
            SoughtDeletion {
                path: "p.bin",
                deleted: off_line[0],
                deleted_number: number(off_line[0]).await,
            },
            SoughtDeletion {
                path: "p.bin",
                deleted: off_line[1],
                deleted_number: number(off_line[1]).await,
            },
        ];
        assert_alone_and_together(
            &repository,
            latest,
            &sought,
            &[Carried::Indeterminate, Carried::Absent],
        )
        .await;
    })
    .await;
}

/// A deletion line that meets a revision the store no longer holds, and a failed read in a
/// comparison above it, fails as the read did, rather than answering as the line's history ends.
#[tokio::test]
async fn a_failed_read_above_a_revision_the_store_no_longer_holds_fails_the_deletion_walk() {
    with_lost_reads(|writer, repository, counting| async move {
        let line = edited_line(&writer, true).await;
        counting.fail_reads_of([node_block(&writer, line.edits[1], 0).await]);
        let sought = [SoughtDeletion {
            path: "b.bin",
            deleted: line.b_deleted,
            deleted_number: state_of(&writer, line.b_deleted).await.revision_number(),
        }];
        let err = carried(
            repository.clone(),
            state_of(&repository, line.latest).await,
            &sought,
            HOP_BUDGET,
            4,
        )
        .await
        .expect_err("a failed read fails the walk");
        assert!(err.is_disconnected(), "{err:?}");
    })
    .await;
}

/// A line walk that meets a revision the store no longer holds, and then a failed read in a
/// comparison above it, fails as the store no longer holding the revision, the first failure it
/// met.
#[tokio::test]
async fn a_line_walk_keeps_a_revision_the_store_no_longer_holds_over_a_later_failed_read() {
    with_lost_reads(|writer, repository, counting| async move {
        let line = edited_line(&writer, true).await;
        let compared = node_block(&writer, line.edits[1], 0).await;
        counting.hold_reads_of([compared]);
        let shared = LineWalks::new(4);
        let fail_once_stopped = async {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !shared.stopped() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the walk stopped within ten seconds"
                );
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            counting.fail_reads_of([compared]);
            counting.release_reads_of(compared);
        };
        let (walked, ()) = tokio::join!(
            walk_line(
                repository.clone(),
                state_of(&repository, line.latest).await,
                vec!["b.bin".to_string()],
                0,
                &shared,
            ),
            fail_once_stopped,
        );
        let err = walked.expect_err("a revision the store no longer holds fails the walk");
        assert!(err.is_not_found(), "{err:?}");
    })
    .await;
}

/// A deletion line whose start's lookup of one path meets a node block the store no longer holds
/// leaves that path's deletion indeterminate, and answers the others as a walk for each alone
/// does: a path the start holds is absent, and one deleted below the start is carried.
#[tokio::test]
async fn a_line_start_whose_lookup_meets_a_lost_block_answers_the_other_paths_as_alone() {
    with_lost_reads(|writer, repository, counting| async move {
        let state = State::new();
        let like = file("a.bin");
        let a = (
            add(&state, writer.clone(), ROOT_NODE, like, "a.bin").await,
            like,
        );
        let d = add(&state, writer.clone(), ROOT_NODE, directory("d"), "d").await;
        let c = add(&state, writer.clone(), ROOT_NODE, file("c.bin"), "c.bin").await;
        fill_node_block(&writer, &state, ROOT_NODE, "fill").await;
        let b = add(&state, writer.clone(), d, file("b.bin"), "b.bin").await;
        assert_eq!(
            NodeBlock::index(b),
            1,
            "b.bin is the only path in the second node block"
        );
        let base = commit_in_memory(&writer, &state, Hash::default(), branch_id()).await;
        let c_deleted = commit_deleting(&writer, base, c, branch_id()).await;
        let latest = commit_editing(&writer, c_deleted, a, "latest", branch_id()).await;
        counting.lose_reads_of([node_block(&writer, latest, 1).await]);
        let number = state_of(&writer, base).await.revision_number();
        let sought = [
            SoughtDeletion {
                path: "a.bin",
                deleted: base,
                deleted_number: number,
            },
            SoughtDeletion {
                path: "d/b.bin",
                deleted: base,
                deleted_number: number,
            },
            SoughtDeletion {
                path: "c.bin",
                deleted: c_deleted,
                deleted_number: number + 1,
            },
        ];
        let expected = [Carried::Absent, Carried::Indeterminate, Carried::Carries];
        assert_alone_and_together(&repository, latest, &sought, &expected).await;
    })
    .await;
}

/// A deletion line that reaches the deletion's revision, whose parent the store no longer holds,
/// carries the deletion: the path is held in none of the line's revisions down to it. A deletion
/// below that revision is indeterminate.
#[tokio::test]
async fn a_deletion_whose_revision_s_parent_is_gone_is_carried_where_the_line_reaches_it() {
    in_memory_run(|repository| async move {
        let state = State::new();
        let a = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("a.bin"),
            "a.bin",
        )
        .await;
        let like = file("c.bin");
        let c = (
            add(&state, repository.clone(), ROOT_NODE, like, "c.bin").await,
            like,
        );
        let base = commit_in_memory(&repository, &state, Hash::default(), branch_id()).await;
        let removed = commit_deleting(&repository, base, a, branch_id()).await;
        let deleted = rewired(&repository, removed, |state| {
            state.set_parent_self(hash_slice(b"a pruned revision"));
        })
        .await;
        let latest = commit_editing(&repository, deleted, c, "latest", branch_id()).await;
        let number = async |revision| state_of(&repository, revision).await.revision_number();
        let sought = [
            SoughtDeletion {
                path: "a.bin",
                deleted,
                deleted_number: number(deleted).await,
            },
            SoughtDeletion {
                path: "z.bin",
                deleted: base,
                deleted_number: number(base).await,
            },
        ];
        let expected = [Carried::Carries, Carried::Indeterminate];
        assert_alone_and_together(&repository, latest, &sought, &expected).await;
    })
    .await;
}

/// A deletion line that reaches the deletion's revision where that revision holds the path, as
/// another file at the path does, doesn't carry the deletion: the path is held at the revision.
#[tokio::test]
async fn a_deletion_whose_revision_holds_the_path_again_is_absent() {
    in_memory_run(|repository| async move {
        let state = State::new();
        let p = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("p.bin"),
            "p.bin",
        )
        .await;
        let base = commit_in_memory(&repository, &state, Hash::default(), branch_id()).await;
        let state = state_of(&repository, base).await;
        state
            .node_delete(repository.clone(), p)
            .await
            .expect("Failed to delete the file");
        let again = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("p.bin"),
            "p.bin",
        )
        .await;
        let replaced = commit_in_memory(&repository, &state, base, branch_id()).await;
        let latest = commit_deleting(&repository, replaced, again, branch_id()).await;
        let sought = [SoughtDeletion {
            path: "p.bin",
            deleted: replaced,
            deleted_number: state_of(&repository, replaced).await.revision_number(),
        }];
        for permits in [1, 4] {
            let walked = carried(
                repository.clone(),
                state_of(&repository, latest).await,
                &sought,
                HOP_BUDGET,
                permits,
            )
            .await
            .expect("Failed to walk");
            assert_eq!(walked, [Carried::Absent], "{permits} in flight");
        }
    })
    .await;
}

/// A deletion line that meets a revision the store no longer holds right below a revision
/// numbered as a deletion's, which isn't that deletion's revision, answers the deletion absent, as
/// a walk for it alone does, and the deletion below the missing revision indeterminate.
#[tokio::test]
async fn a_line_that_ends_at_a_deletion_s_number_answers_it_as_alone() {
    in_memory_run(|repository| async move {
        let line = edited_line(&repository, true).await;
        let number = async |revision| state_of(&repository, revision).await.revision_number();
        let above_aside = state_of(&repository, line.aside).await.parent_self();
        let off_line = state_of(&repository, above_aside).await.parent_self();
        assert_eq!(number(off_line).await, number(line.edits[0]).await);
        let sought = [
            SoughtDeletion {
                path: "z.bin",
                deleted: off_line,
                deleted_number: number(off_line).await,
            },
            SoughtDeletion {
                path: "b.bin",
                deleted: line.b_deleted,
                deleted_number: number(line.b_deleted).await,
            },
        ];
        let expected = [Carried::Absent, Carried::Indeterminate];
        assert_alone_and_together(&repository, line.latest, &sought, &expected).await;
    })
    .await;
}

/// A line that holds a deleted path again, as another file at the path holds it, misses the
/// deletion below it whatever the comparisons in flight and the other deletions walked with it: a
/// deeper deletion keeps the line going past where the path is held, and is carried itself.
#[tokio::test]
async fn a_path_held_again_ends_its_deletion_however_the_line_is_walked() {
    in_memory_run(|repository| async move {
        let state = State::new();
        let mut files = Vec::new();
        for name in ["p.bin", "q.bin"] {
            let like = file(name);
            files.push((
                add(&state, repository.clone(), ROOT_NODE, like, name).await,
                like,
            ));
        }
        let [p, q] = [files[0], files[1]];
        let base = commit_in_memory(&repository, &state, Hash::default(), branch_id()).await;
        let q_deleted = commit_deleting(&repository, base, q.0, branch_id()).await;
        let p_deleted = commit_deleting(&repository, q_deleted, p.0, branch_id()).await;
        let state = state_of(&repository, p_deleted).await;
        let again = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("p.bin"),
            "p.bin",
        )
        .await;
        let re_added = commit_in_memory(&repository, &state, p_deleted, branch_id()).await;
        let latest = commit_deleting(&repository, re_added, again, branch_id()).await;
        let number = async |revision| state_of(&repository, revision).await.revision_number();
        let sought = [
            SoughtDeletion {
                path: "p.bin",
                deleted: p_deleted,
                deleted_number: number(p_deleted).await,
            },
            SoughtDeletion {
                path: "q.bin",
                deleted: q_deleted,
                deleted_number: number(q_deleted).await,
            },
        ];
        for permits in [1, 24] {
            for (asked, expected) in [
                (&sought[..1], &[Carried::Absent][..]),
                (&sought[..], &[Carried::Absent, Carried::Carries][..]),
            ] {
                let walked = carried(
                    repository.clone(),
                    state_of(&repository, latest).await,
                    asked,
                    HOP_BUDGET,
                    permits,
                )
                .await
                .expect("Failed to walk");
                assert_eq!(
                    walked,
                    expected,
                    "{permits} in flight, {} asked",
                    asked.len()
                );
            }
        }
    })
    .await;
}

/// An entry whose node is past the latest revision's tree is indeterminate with no hop: the walk
/// has no history of it to read.
#[tokio::test]
async fn an_entry_past_the_latest_tree_is_indeterminate() {
    in_memory_run(|repository| async move {
        let (node, [first, _, third], file) = three_edits(&repository).await;
        let past =
            ((NodeBlock::index(node) + 64) * lore_revision::node::BLOCK_NODE_COUNT) as NodeID;
        let entry = WalkEntry {
            index: 0,
            file,
            presence: Presence::Held {
                node: past,
                content: hash_slice(b"another content"),
            },
            latest: chain(first, elsewhere()),
        };
        assert_eq!(
            walk_one(
                &repository,
                state_of(&repository, third).await,
                entry,
                HOP_BUDGET
            )
            .await,
            Relation::Indeterminate { hops: 0 }
        );
    })
    .await;
}

/// With the latest revision's delta too large to read, the walk answers as with it read: a file
/// the latest revision left alone counts its last modification as the content already compared,
/// and one it changed counts it as a hop.
#[tokio::test]
async fn an_oversized_latest_delta_answers_as_the_delta_read() {
    in_memory_run(|repository| async move {
        let (node, [first, _, third], file) = three_edits(&repository).await;
        let state = state_of(&repository, third).await;
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file_named("g.bin"),
            "g.bin",
        )
        .await;
        let fourth = commit_in_memory(&repository, &state, third, branch_id()).await;
        let first_content = content_at(&repository, first, node).await;
        for latest in [third, fourth] {
            for chained in [chain(first, first_content), chain(first, elsewhere())] {
                let latest_state = state_of(&repository, latest).await;
                let entry = held_entry(&repository, &latest_state, node, file, chained).await;
                let read =
                    walk_one(&repository, latest_state.clone(), entry.clone(), HOP_BUDGET).await;
                assert_eq!(
                    walk_one_oversized(&repository, latest_state, entry).await,
                    read,
                    "{latest} against {chained:?}"
                );
            }
        }
    })
    .await;
}

/// Adds `d.bin`, then `g.bin`, on `third`, so `g.bin` takes a node ID that one add on `third`
/// gives to another file; edits `g.bin`; then edits the file at `node`. Answers the node and the
/// file of `g.bin`, and the three revisions.
async fn added_and_carried(
    repository: &Arc<RepositoryContext>,
    third: Hash,
    node: NodeID,
) -> (NodeID, lore_revision::node::Node, [Hash; 3]) {
    let state = state_of(repository, third).await;
    add(
        &state,
        repository.clone(),
        ROOT_NODE,
        file_named("d.bin"),
        "d.bin",
    )
    .await;
    let like = file_named("g.bin");
    let added_node = add(&state, repository.clone(), ROOT_NODE, like, "g.bin").await;
    let added = commit_in_memory(repository, &state, third, branch_id()).await;
    let edited = commit_editing(
        repository,
        added,
        (added_node, like),
        "g edited",
        branch_id(),
    )
    .await;
    let state = state_of(repository, edited).await;
    modify(
        &state,
        repository,
        node,
        holding(
            state
                .node(repository.clone(), node)
                .await
                .expect("The node"),
            "fourth",
        ),
        NodeFlags::StagedModify,
    )
    .await;
    let last = commit_in_memory(repository, &state, edited, branch_id()).await;
    (added_node, like, [added, edited, last])
}

/// With the latest revision's delta too large to read, a file the first slot of its history holds
/// with its content counts as carried, though the latest revision's parent doesn't hold it, as a
/// tree built from another revision than the parent leaves it: the walk answers as with the delta
/// read. Where the first slot is gone, the file counts as added, behind with no hop, unless the
/// latest revision is a merge, its parent holds the file at the same node ID, though at another
/// path, or its parent holds a file at the file's path, whatever its node ID or file ID; it then
/// counts as changed, and the walk is indeterminate one hop past the latest revision. A directory
/// at the path is no file.
#[tokio::test]
async fn an_oversized_latest_delta_tells_an_add_from_a_carry_by_the_first_slot_and_the_parent() {
    in_memory_run(|repository| async move {
        let (node, [_, _, third], _) = three_edits(&repository).await;
        let (added_node, like, [added, edited, last]) =
            added_and_carried(&repository, third, node).await;
        let file = like.address.context;
        let added_content = content_at(&repository, added, added_node).await;
        let pruned = |history: &mut NodeFileMetadata| {
            history.revision[0] = hash_slice(b"a pruned revision");
        };
        let walks = async |latest: Hash| {
            let state = state_of(&repository, latest).await;
            let entry = held_entry(
                &repository,
                &state,
                added_node,
                file,
                chain(added, added_content),
            )
            .await;
            let read = walk_one(&repository, state.clone(), entry.clone(), HOP_BUDGET).await;
            (read, walk_one_oversized(&repository, state, entry).await)
        };

        let rebased = with_parents(&repository, last, [third, Hash::default()]).await;
        assert_eq!(
            history(&repository, rebased, added_node).await.revision[0],
            edited
        );
        assert_eq!(
            walks(rebased).await,
            (Relation::Ahead { hops: 1 }, Relation::Ahead { hops: 1 })
        );

        let state = state_of(&repository, last).await;
        state
            .node_rename(repository.clone(), added_node, NameChange::Rename("h.bin"))
            .await
            .expect("Failed to rename the file");
        state.set_parent_self(last);
        state.mark_dirty();
        let renamed = state
            .serialize(repository.clone(), &token())
            .await
            .expect("Failed to store the revision");
        let same_node = with_history(&repository, renamed, added_node, pruned).await;
        assert_eq!(
            walks(same_node).await.1,
            Relation::Indeterminate { hops: 1 }
        );

        let state = state_of(&repository, third).await;
        let elsewhere_node = add(&state, repository.clone(), ROOT_NODE, like, "g.bin").await;
        assert_ne!(elsewhere_node, added_node);
        let at_path = commit_in_memory(&repository, &state, third, branch_id()).await;
        let reparented = with_parents(&repository, last, [at_path, Hash::default()]).await;
        let by_path = with_history(&repository, reparented, added_node, pruned).await;
        assert_eq!(walks(by_path).await.1, Relation::Indeterminate { hops: 1 });

        let state = state_of(&repository, third).await;
        let mut other = like;
        other.address.context = Context::from([7; 16]);
        add(&state, repository.clone(), ROOT_NODE, other, "g.bin").await;
        let other_at_path = commit_in_memory(&repository, &state, third, branch_id()).await;
        let reparented = with_parents(&repository, last, [other_at_path, Hash::default()]).await;
        let other_by_path = with_history(&repository, reparented, added_node, pruned).await;
        assert_eq!(
            walks(other_by_path).await.1,
            Relation::Indeterminate { hops: 1 }
        );

        let state = state_of(&repository, third).await;
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            directory("g.bin"),
            "g.bin",
        )
        .await;
        let directory_at_path = commit_in_memory(&repository, &state, third, branch_id()).await;
        let reparented =
            with_parents(&repository, last, [directory_at_path, Hash::default()]).await;
        let directory_by_path = with_history(&repository, reparented, added_node, pruned).await;
        assert_eq!(
            walks(directory_by_path).await.1,
            Relation::Behind { hops: 0 }
        );

        let merged = with_parents(&repository, last, [third, added]).await;
        let merge = with_history(&repository, merged, added_node, pruned).await;
        assert_eq!(walks(merge).await.1, Relation::Indeterminate { hops: 1 });
    })
    .await;
}

/// With the latest revision's delta too large to read, and the first slot of a file's history
/// gone, a latest revision doesn't take the file for one it added where the store no longer holds
/// its parent, the parent's node block at the file's node ID, the parent's block that holds the
/// file at its path, or its own node block of the file: the walk is indeterminate.
#[tokio::test]
async fn an_oversized_latest_delta_whose_parent_is_gone_takes_no_add() {
    with_lost_reads(|writer, repository, counting| async move {
        let (_, [_, _, third], _) = three_edits(&writer).await;
        let state = state_of(&writer, third).await;
        let like = file_named("g.bin");
        let added_node = add(&state, writer.clone(), ROOT_NODE, like, "g.bin").await;
        let added = commit_in_memory(&writer, &state, third, branch_id()).await;
        let latest = with_history(&writer, added, added_node, |history| {
            history.revision[0] = hash_slice(b"a pruned revision");
            history.node[0] = added_node;
        })
        .await;
        let state = state_of(&repository, latest).await;
        let entry = held_entry(
            &repository,
            &state,
            added_node,
            like.address.context,
            chain(hash_slice(b"another pruned revision"), elsewhere()),
        )
        .await;
        let parent_block = node_block(&writer, third, NodeBlock::index(added_node)).await;
        counting.lose_reads_of([parent_block]);
        assert_eq!(
            walk_one_oversized(&repository, state.clone(), entry.clone()).await,
            Relation::Indeterminate { hops: 1 }
        );
        counting.lose_reads_of([third]);
        assert_eq!(
            walk_one_oversized(&repository, state, entry).await,
            Relation::Indeterminate { hops: 1 }
        );

        let (_, [_, _, third], _) = three_edits(&writer).await;
        let state = state_of(&writer, third).await;
        fill_node_block(&writer, &state, ROOT_NODE, "fill").await;
        let in_parent = add(&state, writer.clone(), ROOT_NODE, like, "g.bin").await;
        let parent = commit_in_memory(&writer, &state, third, branch_id()).await;
        let state = state_of(&writer, third).await;
        let in_latest = add(&state, writer.clone(), ROOT_NODE, like, "g.bin").await;
        assert_ne!(NodeBlock::index(in_latest), NodeBlock::index(in_parent));
        let added = commit_in_memory(&writer, &state, third, branch_id()).await;
        let reparented = with_parents(&writer, added, [parent, Hash::default()]).await;
        let latest = with_history(&writer, reparented, in_latest, |history| {
            history.revision[0] = hash_slice(b"a pruned revision");
            history.node[0] = in_latest;
        })
        .await;
        let parent_block = node_block(&writer, parent, NodeBlock::index(in_parent)).await;
        let latest_block = node_block(&writer, latest, NodeBlock::index(in_latest)).await;
        let state = state_of(&repository, latest).await;
        let entry = held_entry(
            &repository,
            &state,
            in_latest,
            like.address.context,
            chain(hash_slice(b"another pruned revision"), elsewhere()),
        )
        .await;
        drop(state);
        for lost in [parent_block, latest_block] {
            counting.lose_reads_of([lost]);
            let state = state_of(&repository, latest).await;
            assert_eq!(
                walk_one_oversized(&repository, state, entry.clone()).await,
                Relation::Indeterminate { hops: 1 },
                "{lost}"
            );
        }
    })
    .await;
}

/// A walk cancelled while the read of its last hop is in flight fails as cancelled and appends
/// nothing, though that read then succeeds and settles the entry ahead.
#[tokio::test]
async fn a_walk_cancelled_during_its_last_read_appends_nothing() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [_, second, third], file) = three_edits(&writer).await;
        let held = node_block(&writer, second, NodeBlock::index(node)).await;
        let second_content = content_at(&writer, second, node).await;
        let state = state_of(&repository, third).await;
        let entry = held_entry(
            &repository,
            &state,
            node,
            file,
            chain(second, second_content),
        )
        .await;
        counting.hold_reads_of([held]);
        let before = Walked {
            index: 9,
            relation: Relation::NotInBranch,
        };
        let mut results = vec![before];
        let cancellation = Cancellation::new();
        let canceller = release_once_held(&counting, 1, Some(cancellation.clone()));
        let mut walk = CaughtUpWalk::new(repository.clone(), state.clone());
        let walked = LORE_CONTEXT
            .scope(
                cancelled_by(cancellation),
                walk.walk(&mut [entry.clone()], &mut results),
            )
            .await;
        assert_eq!(canceller.await.expect("The canceller failed"), 1);
        let err = walked.expect_err("a cancelled walk answers nothing");
        assert!(err.is_cancelled(), "{err:?}");
        assert_eq!(results, [before]);
        assert_eq!(
            walk_one(&repository, state, entry, HOP_BUDGET).await,
            Relation::Ahead { hops: 1 }
        );
    })
    .await;
}

/// A walk that fails after an earlier entry answered appends nothing: the earlier entry's answer
/// is dropped with the rest, and the results keep what they held before the call. The failing
/// read is the deletion walk's, of the latest revision's parent, made after the held entry
/// answered.
#[tokio::test]
async fn a_walk_that_fails_after_an_answer_appends_nothing() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let state = state_of(&repository, third).await;
        let content = content_at(&repository, third, node).await;
        let answered = held_entry(&repository, &state, node, file, chain(third, content)).await;
        let failing = WalkEntry {
            index: 1,
            file,
            presence: Presence::Removed {
                path: "gone.bin".into(),
            },
            latest: Latest {
                deleted: Some(first),
                ..chain(third, content)
            },
        };
        counting.fail_reads_of([second]);
        let before = Walked {
            index: 9,
            relation: Relation::NotInBranch,
        };
        let mut results = vec![before];
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let err = walk
            .walk(&mut [failing, answered], &mut results)
            .await
            .expect_err("a failed read fails the walk");
        assert!(err.is_disconnected(), "{err:?}");
        assert_eq!(results, [before]);
    })
    .await;
}

/// A walk dropped while it waits on a read, after it answered an earlier entry, appends nothing.
/// The read it waits on is the deletion walk's, of the latest revision's parent, made after the
/// held entry answered.
#[tokio::test]
async fn a_walk_dropped_after_an_answer_appends_nothing() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], file) = three_edits(&writer).await;
        let state = state_of(&repository, third).await;
        let content = content_at(&repository, third, node).await;
        let answered = held_entry(&repository, &state, node, file, chain(third, content)).await;
        let waiting = WalkEntry {
            index: 1,
            file,
            presence: Presence::Removed {
                path: "gone.bin".into(),
            },
            latest: Latest {
                deleted: Some(first),
                ..chain(third, content)
            },
        };
        counting.hold_reads_of([second]);
        let before = Walked {
            index: 9,
            relation: Relation::NotInBranch,
        };
        let mut results = vec![before];
        let mut walk = CaughtUpWalk::new(repository.clone(), state);
        let mut entries = [waiting, answered];
        assert!(
            walk.walk(&mut entries, &mut results)
                .now_or_never()
                .is_none(),
            "the walk waits on the held read"
        );
        assert!(
            counting.most_held() >= 1,
            "the walk reached the deletion walk's held read"
        );
        counting.release_reads();
        assert_eq!(results, [before]);
    })
    .await;
}

/// The candidate the lookup from `landed` finds for the content of `path` there that descends from
/// `replaced` ([`descending_producer`]), `None` where the conclusion names `landed`.
async fn descending(
    instance: &Instance,
    landed: Hash,
    path: &str,
    replaced: Latest,
) -> Option<Hash> {
    let produced = produced_at(instance, landed, path).await;
    let held = node_at(instance, landed, path).await.address;
    descending_producer(
        &instance.repository,
        &produced,
        held.context,
        held.hash,
        &replaced,
    )
    .await
    .expect("Failed to walk")
    .map(|(revision, _)| revision)
}

/// `count` edits of `node`, the file `like`, on one branch from `from`, in memory: each revision.
async fn edit_line(
    repository: &Arc<RepositoryContext>,
    from: Hash,
    (node, like): (NodeID, Node),
    count: usize,
) -> Vec<Hash> {
    let branch = branch_id();
    let mut revisions = Vec::with_capacity(count);
    let mut previous = from;
    for edit in 0..count {
        previous = commit_editing(
            repository,
            previous,
            (node, like),
            &edit.to_string(),
            branch,
        )
        .await;
        revisions.push(previous);
    }
    revisions
}

/// A file with an edit `replaced`, which a chain latest names, and a line of
/// `CONCLUSION_HOP_BUDGET + 1` edits above it: the file's node and ID, the chain latest, and the
/// line, whose revision at place `k` is `k + 1` hops above `replaced`.
async fn long_line(repository: &Arc<RepositoryContext>) -> (NodeID, Context, Latest, Vec<Hash>) {
    let branch = branch_id();
    let state = State::new();
    let f = file("f.bin");
    let node = add(&state, repository.clone(), ROOT_NODE, f, "f.bin").await;
    let base = commit_in_memory(repository, &state, Hash::default(), branch).await;
    let replaced = commit_editing(repository, base, (node, f), "replaced", branch).await;
    let line = edit_line(
        repository,
        replaced,
        (node, f),
        CONCLUSION_HOP_BUDGET as usize + 1,
    )
    .await;
    let at = chain(replaced, content_at(repository, replaced, node).await);
    (node, f.address.context, at, line)
}

/// A conclusion's walk from a producer candidate takes [`CONCLUSION_HOP_BUDGET`] hops: a producer
/// past an acquisition's budget above the chain latest it replaces is found, as is one at the
/// conclusion's budget, and one past that, whose walk is indeterminate, doesn't descend.
#[tokio::test]
async fn a_conclusion_finds_a_producer_past_an_acquisitions_budget_and_not_past_its_own() {
    in_memory_run(|repository| async move {
        let (node, file, replaced, line) = long_line(&repository).await;
        for (hops, found) in [
            (HOP_BUDGET + 1, true),
            (CONCLUSION_HOP_BUDGET, true),
            (CONCLUSION_HOP_BUDGET + 1, false),
        ] {
            let revision = line[hops as usize - 1];
            let produced = ProducingRevision {
                revision,
                node,
                merge: None,
                stepped_past_first: false,
            };
            let content = content_at(&repository, revision, node).await;
            let descends = descending_producer(&repository, &produced, file, content, &replaced)
                .await
                .expect("Failed to walk");
            assert_eq!(
                descends,
                found.then_some((revision, node)),
                "{hops} hops above"
            );
        }
    })
    .await;
}

/// A walk with a conclusion's budget releases what it has passed once it is past an acquisition's
/// budget, so a walk of a thousand hops holds no more blocks or revisions at once than the bound
/// of one within [`HOP_BUDGET`], which a 64-hop walk keeps to; and a walk with an acquisition's
/// budget is still indeterminate past it.
#[tokio::test]
async fn a_long_walk_holds_no_more_than_a_walk_within_an_acquisitions_budget() {
    in_memory_run(|repository| async move {
        let (node, file, _, line) = long_line(&repository).await;
        let latest_revision = *line.last().expect("an edit");
        let latest = state_of(&repository, latest_revision).await;
        let walked = async |hops: usize, budget: Option<u32>| {
            let produced = line[line.len() - 1 - hops];
            let at = chain(produced, content_at(&repository, produced, node).await);
            let entry = held_entry(&repository, &latest, node, file, at).await;
            let mut walk = CaughtUpWalk::new(repository.clone(), latest.clone());
            if let Some(budget) = budget {
                walk = walk.with_budget(budget);
            }
            let mut results = Vec::new();
            walk.walk(&mut [entry], &mut results)
                .await
                .expect("Failed to walk");
            (results[0].relation, walk)
        };
        let per_hop = 2;
        for hops in [HOP_BUDGET as usize, 1_000] {
            let (relation, walk) = walked(hops, Some(CONCLUSION_HOP_BUDGET)).await;
            assert_eq!(relation, Relation::Ahead { hops: hops as u32 });
            assert!(
                walk.peak_held_blocks() <= HELD_BLOCKS + per_hop,
                "{hops} hops: {} blocks held",
                walk.peak_held_blocks()
            );
            assert!(
                walk.peak_held_states() <= HELD_STATES + per_hop,
                "{hops} hops: {} revisions held",
                walk.peak_held_states()
            );
        }
        let (relation, _) = walked(HOP_BUDGET as usize + 1, None).await;
        assert_eq!(relation, Relation::Indeterminate { hops: HOP_BUDGET });
    })
    .await;
}

/// A walk past an acquisition's budget drops the revisions its queued lines hold as it releases
/// what it holds: a line of 300 merges, each recording a side numbered below the chain revision,
/// which a walk visits only after the chain revision, holds no more of those sides' revisions at
/// once than a walk within [`HOP_BUDGET`] reads, two a hop, and one hop's reads more, whether it
/// reaches the chain revision, ahead, or ends every line, behind, the dropped sides below the bound
/// ending unread.
#[tokio::test]
async fn a_long_walk_drops_the_revisions_its_queued_lines_hold() {
    in_memory_run(|repository| async move {
        let branch = branch_id();
        let state = State::new();
        let f = file("f.bin");
        let node = add(&state, repository.clone(), ROOT_NODE, f, "f.bin").await;
        let base = commit_in_memory(&repository, &state, Hash::default(), branch).await;
        let before = commit_editing(&repository, base, (node, f), "before", branch).await;
        let replaced = commit_editing(&repository, before, (node, f), "replaced", branch).await;
        let mut latest = replaced;
        for merge in 0..300 {
            let side = commit_editing(
                &repository,
                base,
                (node, f),
                &format!("side {merge}"),
                branch_id(),
            )
            .await;
            latest = carried_by(
                &repository,
                latest,
                node,
                &format!("merge {merge}"),
                [(latest, node), (side, node)],
            )
            .await;
        }
        let outside = commit_editing(&repository, before, (node, f), "outside", branch_id()).await;
        let state = state_of(&repository, latest).await;
        let per_hop = 2;
        let within_budget = per_hop * (HOP_BUDGET as usize + 1);
        for (produced, expected) in [
            (replaced, Relation::Ahead { hops: 300 }),
            (outside, Relation::Behind { hops: 300 }),
        ] {
            let at = chain(produced, content_at(&repository, produced, node).await);
            let entry = held_entry(&repository, &state, node, f.address.context, at).await;
            let mut walk = CaughtUpWalk::new(repository.clone(), state.clone())
                .with_budget(CONCLUSION_HOP_BUDGET);
            let mut results = Vec::new();
            walk.walk(&mut [entry], &mut results)
                .await
                .expect("Failed to walk");
            assert_eq!(results[0].relation, expected);
            assert!(
                walk.peak_held_states() <= within_budget + per_hop,
                "{expected:?}: {} revisions held",
                walk.peak_held_states()
            );
        }
    })
    .await;
}

/// A resolution of the revisions back to the holder's edit past an acquisition's budget releases
/// what the walk holds as the walk does: a chain marked [`Kept::RenamedSinceEdit`] whose `K_c`
/// carried the holder's edit through 100 revisions, walked with a conclusion's budget from a branch
/// whose line meets the edit below the bound, is ahead at the edit, holding no more blocks at once
/// than the same walk within [`HOP_BUDGET`], which is indeterminate, and one hop's reads.
#[tokio::test]
async fn a_long_resolution_holds_no_more_than_a_walk_within_an_acquisitions_budget() {
    in_memory_run(|repository| async move {
        let branch = branch_id();
        let state = State::new();
        let f = file("f.bin");
        let node = add(&state, repository.clone(), ROOT_NODE, f, "f.bin").await;
        let base = commit_in_memory(&repository, &state, Hash::default(), branch).await;
        let edit = commit_editing(&repository, base, (node, f), "edit", branch).await;
        let mut k_c = edit;
        for _ in 0..100 {
            k_c = carried_by(
                &repository,
                k_c,
                node,
                "edit",
                [(k_c, node), (Hash::default(), 0)],
            )
            .await;
        }
        let chain_revision = carried_by(
            &repository,
            k_c,
            node,
            "edit",
            [(k_c, node), (Hash::default(), 0)],
        )
        .await;
        let latest = carried_by(
            &repository,
            chain_revision,
            node,
            "latest",
            [(edit, node), (Hash::default(), 0)],
        )
        .await;
        let state = state_of(&repository, latest).await;
        let at = Latest {
            kept: Kept::RenamedSinceEdit,
            ..chain(chain_revision, content_at(&repository, edit, node).await)
        };
        let entry = held_entry(&repository, &state, node, f.address.context, at).await;
        let walked = async |budget: u32| {
            let mut walk = CaughtUpWalk::new(repository.clone(), state.clone()).with_budget(budget);
            let mut results = Vec::new();
            walk.walk(&mut [entry.clone()], &mut results)
                .await
                .expect("Failed to walk");
            (results[0].relation, walk.peak_held_blocks())
        };
        let (within, within_peak) = walked(HOP_BUDGET).await;
        assert_eq!(within, Relation::Indeterminate { hops: HOP_BUDGET });
        let (relation, peak) = walked(CONCLUSION_HOP_BUDGET).await;
        assert_eq!(relation, Relation::Ahead { hops: 101 });
        let per_hop = 2;
        assert!(
            peak <= within_peak + per_hop,
            "{peak} blocks held, against {within_peak} within the budget"
        );
    })
    .await;
}

/// A restore by merge on the main branch.
struct Restore {
    /// The edit of [`F`] to Y on `old`, and the edit to X on the main branch, which the restore
    /// replaces.
    y: Hash,
    x: Hash,
    /// The merge that takes Y back from `old`.
    merge: Hash,
    file: Context,
    /// The chain latest the restore concludes: the merge, with Y.
    chain: Latest,
}

/// A restore by merge: branches `early` names are made first, at the main branch's first revision,
/// then `old`, a branch made there, edits [`F`] to Y, the main branch changes another file and
/// edits F to X, numbered above Y, and merges `old`, taking Y back. `at_x`, a branch made at X,
/// adds another file. Boxed, as [`side_edit`] is.
fn restored_by_a_merge<'a>(instance: &'a Instance, early: &'a [&'a str]) -> BoxFuture<'a, Restore> {
    async move {
        for name in early {
            create_branch(instance, name).await;
            switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        }
        create_branch(instance, "old").await;
        let y = commit_edits(instance, &[Edit::Write(F, "y")], "Y").await;
        let file = file_id(instance, y, F).await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        let x = commit_edits(instance, &[Edit::Write(F, "x")], "X").await;
        assert!(number_of(instance, y).await < number_of(instance, x).await);
        create_branch(instance, "at_x").await;
        commit_edits(instance, &[Edit::Write("Dir/b.txt", "at x")], "At X").await;
        switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
        let merge = merge_resolving(instance, "old", false).await;
        Restore {
            y,
            x,
            merge,
            file,
            chain: chain_at(instance, merge, F).await,
        }
    }
    .boxed()
}

/// Merges branch `name` into the current branch, resolving the conflict on [`F`] to the current
/// branch's side where `mine` says so and to `name`'s otherwise, and answers the merge.
async fn merge_resolving(instance: &Instance, name: &str, mine: bool) -> Hash {
    let before = current(instance).await;
    let _conflicted = start_merge(instance, name, false).await;
    assert_eq!(
        current(instance).await,
        before,
        "the merge stops at the conflict"
    );
    let paths = LoreArray::from_vec(vec![LoreString::from(instance.path.join(F).as_path())]);
    let resolved = if mine {
        branch::merge::merge_resolve_mine(instance.repository.clone(), &instance.write_token, paths)
            .await
    } else {
        branch::merge::merge_resolve_theirs(
            instance.repository.clone(),
            &instance.write_token,
            paths,
        )
        .await
    };
    resolved.expect("Failed to resolve the conflict");
    let merged = commit(instance, "Resolved")
        .await
        .expect("Failed to commit the merge");
    assert!(
        !revision_state(instance, merged)
            .await
            .parent_other()
            .is_zero(),
        "the revision is a merge"
    );
    merged
}

/// Commits `count` changes of another file than [`F`] on the current branch.
async fn other_changes(instance: &Instance, count: usize) {
    for change in 0..count {
        let content: &'static str = Box::leak(format!("other {change}").into_boxed_str());
        commit_edits(instance, &[Edit::Write("Dir/a.txt", content)], "Other").await;
    }
}

/// A branch made before the restore that copies Y by a plain push at a revision its own line
/// numbers at or above the restore, and then X the same way. Answers the branch's latest revision
/// and the restore. Boxed, as [`side_edit`] is.
fn copied_by_pushes(instance: &Instance) -> BoxFuture<'_, (Hash, Restore)> {
    async move {
        let restore = restored_by_a_merge(instance, &["copier"]).await;
        switch_to(instance, "copier").await;
        other_changes(instance, 3).await;
        let copy = commit_edits(instance, &[Edit::Write(F, "y")], "Copy Y").await;
        assert!(number_of(instance, copy).await >= number_of(instance, restore.merge).await);
        assert_eq!(
            node_at(instance, copy, F).await.address.hash,
            restore.chain.content
        );
        let latest = commit_edits(instance, &[Edit::Write(F, "x")], "Copy X").await;
        (latest, restore)
    }
    .boxed()
}

/// A branch that copied the restored content by a plain push, at a revision its own line numbers
/// at or above the restore, and copied the older content over it, is behind: the copy settles
/// nothing by its content, and the line ends below the bound.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_counts_no_copy_pushed_above_the_bound() {
    run("caught_up_copy_pushed", &TREE, |instance| async move {
        let (latest, restore) = copied_by_pushes(&instance).await;
        assert_eq!(
            relation(&instance, latest, F, restore.file, restore.chain).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// A branch made before the restore that took the restored content by a merge, at a revision its
/// own line numbers at or above the restore, and the older content over it by another merge, is
/// behind: the merge that took the restored content settles nothing by it.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_counts_no_copy_merged_above_the_bound() {
    run("caught_up_copy_merged", &TREE, |instance| async move {
        let restore = restored_by_a_merge(&instance, &["merger"]).await;
        switch_to(&instance, "merger").await;
        other_changes(&instance, 2).await;
        assert!(merge_branch(&instance, "old").await, "the merge committed");
        let took_y = current(&instance).await;
        assert!(number_of(&instance, took_y).await >= number_of(&instance, restore.merge).await);
        assert_eq!(
            node_at(&instance, took_y, F).await.address.hash,
            restore.chain.content
        );
        let latest = merge_resolving(&instance, "at_x", false).await;
        assert_eq!(
            node_at(&instance, latest, F).await.address.hash,
            node_at(&instance, restore.x, F).await.address.hash
        );
        assert_eq!(
            relation(&instance, latest, F, restore.file, restore.chain).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// A branch made before the restore that merged the main branch after it, and edited [`F`] since,
/// is ahead: the merge that took the restored content settles nothing by it, and the line on its
/// second slot reaches the chain revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_is_reached_through_a_merge_of_the_restorers_branch() {
    run("caught_up_restore_follower", &TREE, |instance| async move {
        let restore = restored_by_a_merge(&instance, &["follower"]).await;
        switch_to(&instance, "follower").await;
        other_changes(&instance, 1).await;
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let latest = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        assert_eq!(
            relation(&instance, latest, F, restore.file, restore.chain).await,
            Relation::Ahead { hops: 2 }
        );
    })
    .await;
}

/// A branch made from the main branch after the restore, which edited [`F`], is ahead at the chain
/// revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_is_reached_from_a_branch_made_after_the_restore() {
    run("caught_up_restore_child", &TREE, |instance| async move {
        let restore = restored_by_a_merge(&instance, &[]).await;
        create_branch(&instance, "child").await;
        let latest = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        assert_eq!(
            relation(&instance, latest, F, restore.file, restore.chain).await,
            Relation::Ahead { hops: 1 }
        );
    })
    .await;
}

/// The producing revision of a restore by merge is the merge: the revision that authored the
/// content doesn't descend from the chain latest the restore replaces, and the merge does.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_by_merge_is_produced_by_the_merge() {
    run("caught_up_restore_lookup", &TREE, |instance| async move {
        let restore = restored_by_a_merge(&instance, &[]).await;
        let produced = produced_at(&instance, restore.merge, F).await;
        assert_eq!(
            (produced.revision, produced.merge.map(|(merge, _)| merge)),
            (restore.y, Some(restore.merge))
        );
        let replaced = chain_at(&instance, restore.x, F).await;
        assert_eq!(
            descending(&instance, restore.merge, F, replaced).await,
            Some(restore.merge)
        );
    })
    .await;
}

/// The owner's scenario: the main branch edits [`F`] to X and then to Y, each concluded, while
/// `copier`, made at the first revision on a longer line, takes X and then Y as the same bytes by
/// plain pushes. An ordinary commit on the main branch reverts F to X and concludes. `copier` holds
/// a copy of X at a revision its own line numbers above the revert, which counts nowhere: behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_bytes_a_revert_concludes_counts_nowhere() {
    run("caught_up_copy_of_a_revert", &TREE, |instance| async move {
        create_branch(&instance, "copier").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let file = {
            let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
            file_id(&instance, x, F).await
        };
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        let revert = commit_edits(&instance, &[Edit::Write(F, "x")], "Revert to X").await;
        switch_to(&instance, "copier").await;
        other_changes(&instance, 4).await;
        let copy_x = commit_edits(&instance, &[Edit::Write(F, "x")], "Copy X").await;
        let copy_y = commit_edits(&instance, &[Edit::Write(F, "y")], "Copy Y").await;
        assert!(number_of(&instance, copy_x).await > number_of(&instance, revert).await);
        let chain = chain_at(&instance, revert, F).await;
        assert_eq!(
            node_at(&instance, copy_x, F).await.address.hash,
            chain.content
        );
        assert_eq!(
            relation(&instance, copy_y, F, file, chain).await,
            Relation::Behind { hops: 1 }
        );
    })
    .await;
}

/// A branch that set [`F`] to the chain's bytes without merging is caught up, by the one
/// comparison, so it acquires; once it edits on top, the copy beneath counts nowhere and it is
/// behind. A merge that takes the concluding branch's content over its own edit, made after that
/// branch moved on, and the edit made again, reach the chain revision: ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_chain_s_bytes_is_caught_up_and_behind_once_edited_on_top() {
    run("caught_up_copy_then_edit", &TREE, |instance| async move {
        create_branch(&instance, "copier").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let concluded = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        let file = file_id(&instance, concluded, F).await;
        let chain = chain_at(&instance, concluded, F).await;
        switch_to(&instance, "copier").await;
        other_changes(&instance, 3).await;
        let copy = commit_edits(&instance, &[Edit::Write(F, "z")], "Copy Z").await;
        assert_eq!(
            relation(&instance, copy, F, file, chain).await,
            Relation::CaughtUp
        );
        let edited = commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
        assert_eq!(
            relation(&instance, edited, F, file, chain).await,
            Relation::Behind { hops: 1 }
        );
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        switch_to(&instance, "copier").await;
        merge_resolving(&instance, branch::DEFAULT_DEFAULT_NAME, false).await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "v")], "V").await;
        let relation = relation(&instance, edited, F, file, chain).await;
        assert!(matches!(relation, Relation::Ahead { .. }), "{relation:?}");
    })
    .await;
}

/// A branch that copied the chain's bytes, then merged the concluding branch after that branch's
/// latest revision stopped changing [`F`], takes F's history from it: the concluding branch changed
/// F since the merge base, and the merge records that change though both sides hold the same
/// bytes. Its edit on top reaches the chain revision, ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_merged_with_a_concluding_branch_that_moved_on_is_ahead_once_edited() {
    run(
        "caught_up_copy_merge_moved_on",
        &TREE,
        |instance| async move {
            create_branch(&instance, "copier").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let concluded = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
            let file = file_id(&instance, concluded, F).await;
            let chain = chain_at(&instance, concluded, F).await;
            commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
            switch_to(&instance, "copier").await;
            other_changes(&instance, 3).await;
            commit_edits(&instance, &[Edit::Write(F, "z")], "Copy Z").await;
            assert!(
                merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
                "the merge committed"
            );
            let edited = commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
            let relation = relation(&instance, edited, F, file, chain).await;
            assert_eq!(relation, Relation::Ahead { hops: 3 });
        },
    )
    .await;
}

/// A branch that copied the chain's bytes, then merged the concluding branch while that branch's
/// latest revision is the one that produced the chain's content, takes F's history from it: its
/// edit on top reaches the chain revision, ahead.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_merged_with_the_producing_revision_is_ahead_once_edited() {
    run(
        "caught_up_copy_merge_producer",
        &TREE,
        |instance| async move {
            create_branch(&instance, "copier").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let concluded = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
            let file = file_id(&instance, concluded, F).await;
            let chain = chain_at(&instance, concluded, F).await;
            switch_to(&instance, "copier").await;
            other_changes(&instance, 3).await;
            commit_edits(&instance, &[Edit::Write(F, "z")], "Copy Z").await;
            assert!(
                merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
                "the merge committed"
            );
            let edited = commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
            let relation = relation(&instance, edited, F, file, chain).await;
            assert!(matches!(relation, Relation::Ahead { .. }), "{relation:?}");
        },
    )
    .await;
}

/// A merge of the concluding branch records no history of [`F`] where that branch holds the merge
/// base's content of F and its latest revision didn't change F: K sets F to X, then Y, reverts it
/// to X and concludes, then makes an unrelated commit; a branch made at the first X edits F and
/// merges K keeping its edit, and is behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_a_branch_that_reverted_to_the_merge_base_s_content_is_behind() {
    run(
        "caught_up_merge_reverted_base",
        &TREE,
        |instance| async move {
            let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
            let file = file_id(&instance, x, F).await;
            create_branch(&instance, "early").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
            let reverted = commit_edits(&instance, &[Edit::Write(F, "x")], "Revert to X").await;
            let chain = chain_at(&instance, reverted, F).await;
            commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
            switch_to(&instance, "early").await;
            commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
            assert!(
                merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
                "the merge committed"
            );
            let merged = current(&instance).await;
            let relation = relation(&instance, merged, F, file, chain).await;
            assert!(matches!(relation, Relation::Behind { .. }), "{relation:?}");
        },
    )
    .await;
}

/// A branch that merged the concluding branch and edited [`F`] on top is ahead: the merge took
/// the file from the chain revision, which the line on its second slot reaches.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_that_merged_the_concluding_branch_and_edited_on_top_is_ahead() {
    run("caught_up_merged_then_edit", &TREE, |instance| async move {
        create_branch(&instance, "follower").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let concluded = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        let file = file_id(&instance, concluded, F).await;
        let chain = chain_at(&instance, concluded, F).await;
        switch_to(&instance, "follower").await;
        other_changes(&instance, 2).await;
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let edited = commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
        assert_eq!(
            relation(&instance, edited, F, file, chain).await,
            Relation::Ahead { hops: 2 }
        );
    })
    .await;
}

/// A branch made from the holder's branch at the holder's edit, which then adopted the reverted
/// content by a merge of the concluding branch, numbered as the holder's kept merge is, lacks the
/// holder's conclusion: behind a chain latest naming that kept merge. The main branch edits [`F`]
/// to X and to Y, each concluded, and reverts it to X; `holder`, made at X, edits F to Z; `g`,
/// made there, merges the main branch taking X; `holder` merges the main branch keeping Z, and
/// that merge, marked kept with `K_c` the holder's edit, is the chain latest.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "the walk reaches K_c through the adopting merge's first slot and answers ahead"]
async fn a_branch_made_at_the_holder_s_edit_that_adopted_other_content_is_behind_a_kept_chain() {
    run("caught_up_kept_adopter", &TREE, |instance| async move {
        let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        let file = file_id(&instance, x, F).await;
        create_branch(&instance, "holder").await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        create_branch(&instance, "g").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        let reverted = commit_edits(&instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(&instance, "g").await;
        start_merge(&instance, branch::DEFAULT_DEFAULT_NAME, true)
            .await
            .expect("Failed to start the merge");
        let adopted = commit_edits(&instance, &[Edit::Write(F, "x")], "Merge taking X").await;
        assert!(
            !revision_state(&instance, adopted)
                .await
                .parent_other()
                .is_zero(),
            "the adoption is a merge"
        );
        let x_content = node_at(&instance, reverted, F).await.address.hash;
        assert_eq!(node_at(&instance, adopted, F).await.address.hash, x_content);
        switch_to(&instance, "holder").await;
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let kept = current(&instance).await;
        let z = node_at(&instance, edited, F).await.address.hash;
        assert_eq!(node_at(&instance, kept, F).await.address.hash, z);
        assert_eq!(
            number_of(&instance, adopted).await,
            number_of(&instance, kept).await
        );
        assert_eq!(
            first_parent_history(&instance, kept, F).await.0,
            edited,
            "K_c is the holder's edit"
        );
        let chain = Latest {
            kept: Kept::Yes,
            ..chain(kept, z)
        };
        let relation = relation(&instance, adopted, F, file, chain).await;
        assert!(matches!(relation, Relation::Behind { .. }), "{relation:?}");
    })
    .await;
}

/// A restore from another line: the main branch concludes Y and then a revert to X; `t`, made
/// before them on a longer line, wrote the same Y at a revision numbered above the revert; `b`,
/// made from `t` there, adopts X by a merge of the main branch; the main branch restores Y by
/// merging `t`, taking its Y. The revision that authored Y, on `t`, is numbered above the revert
/// but doesn't descend from it, so the restore names the main branch's merge, which does; `b`,
/// which holds X and lacks the restore, is behind that chain latest.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_from_another_line_names_the_merge_and_leaves_its_adopter_behind() {
    run(
        "caught_up_restore_other_line",
        &TREE,
        |instance| async move {
            create_branch(&instance, "t").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let y = commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
            let file = file_id(&instance, y, F).await;
            let reverted = commit_edits(&instance, &[Edit::Write(F, "x")], "Revert to X").await;
            switch_to(&instance, "t").await;
            other_changes(&instance, 4).await;
            let t_y = commit_edits(&instance, &[Edit::Write(F, "y")], "Y on t").await;
            assert!(number_of(&instance, t_y).await > number_of(&instance, reverted).await);
            create_branch(&instance, "b").await;
            let adopted = merge_resolving(&instance, branch::DEFAULT_DEFAULT_NAME, false).await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let restore = merge_resolving(&instance, "t", false).await;
            assert_eq!(produced_at(&instance, restore, F).await.revision, t_y);
            let replaced = chain_at(&instance, reverted, F).await;
            assert_eq!(
                descending(&instance, restore, F, replaced).await,
                Some(restore)
            );
            let chain = chain_at(&instance, restore, F).await;
            let relation = relation(&instance, adopted, F, file, chain).await;
            assert!(matches!(relation, Relation::Behind { .. }), "{relation:?}");
        },
    )
    .await;
}

/// A holder on a longer line edits [`F`] at a revision numbered above the chain latest but not
/// descended from it, merges the concluding branch keeping its edit, and concludes: the edit
/// doesn't descend from the chain latest, so the conclusion names the revision it lands, which
/// holds the content as its first parent does.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_line_edit_not_descended_from_the_chain_names_the_landed_revision() {
    run("caught_up_long_line_edit", &TREE, |instance| async move {
        create_branch(&instance, "holder").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let concluded = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        switch_to(&instance, "holder").await;
        other_changes(&instance, 4).await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        assert!(number_of(&instance, edited).await > number_of(&instance, concluded).await);
        let landed = merge_resolving(&instance, branch::DEFAULT_DEFAULT_NAME, true).await;
        assert_eq!(produced_at(&instance, landed, F).await.revision, edited);
        let replaced = chain_at(&instance, concluded, F).await;
        assert_eq!(descending(&instance, landed, F, replaced).await, None);
        assert_eq!(
            node_at(&instance, landed, F).await.address.hash,
            node_at(&instance, edited, F).await.address.hash
        );
    })
    .await;
}

/// The holder's edit of [`F`] to X, a few revisions below the revision that concludes it, descends
/// from the chain latest it replaces: the conclusion names the edit.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_below_its_concluding_revision_is_named() {
    run(
        "caught_up_edit_below_conclusion",
        &TREE,
        |instance| async move {
            let replaced = commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
            let edited = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
            other_changes(&instance, 4).await;
            let concluding = current(&instance).await;
            let replaced = chain_at(&instance, replaced, F).await;
            assert_eq!(
                descending(&instance, concluding, F, replaced).await,
                Some(edited)
            );
        },
    )
    .await;
}

/// The holder's edit of [`F`] to Z, numbered below the main branch's revert, which is the chain
/// latest, doesn't descend from it: the conclusion names the merge that kept Z over the revert,
/// which holds the content as its first parent does, so the chain latest is marked kept.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_below_the_chain_latest_names_the_landed_revision() {
    run("caught_up_edit_below_chain", &TREE, |instance| async move {
        commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        create_branch(&instance, "feat-r").await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        let reverted = commit_edits(&instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(&instance, "feat-r").await;
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let landed = current(&instance).await;
        assert!(number_of(&instance, edited).await < number_of(&instance, reverted).await);
        let replaced = chain_at(&instance, reverted, F).await;
        assert_eq!(descending(&instance, landed, F, replaced).await, None);
        assert_eq!(
            node_at(&instance, landed, F).await.address.hash,
            node_at(&instance, edited, F).await.address.hash
        );
    })
    .await;
}

/// Where both candidates descend from the chain latest, the authoring revision is named: `feature`,
/// made at X, edits [`F`] to Z, and the main branch merges it, the merge candidate.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_descending_candidates_the_authoring_revision_is_named() {
    run("caught_up_two_descending", &TREE, |instance| async move {
        let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        create_branch(&instance, "feature").await;
        let z = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        assert!(
            merge_branch(&instance, "feature").await,
            "the merge committed"
        );
        let merged = current(&instance).await;
        let produced = produced_at(&instance, merged, F).await;
        assert_eq!(produced.merge.map(|(merge, _)| merge), Some(merged));
        let replaced = chain_at(&instance, x, F).await;
        assert_eq!(descending(&instance, merged, F, replaced).await, Some(z));
    })
    .await;
}

/// Where neither candidate descends from the chain latest, the conclusion names the revision it
/// lands: a holder made at X merges `side`, which authored Y, below the main branch's revert to X.
#[tokio::test(flavor = "multi_thread")]
async fn where_neither_candidate_descends_the_landed_revision_is_named() {
    run("caught_up_neither_descends", &TREE, |instance| async move {
        commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        create_branch(&instance, "side").await;
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        create_branch(&instance, "holder").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Other").await;
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        let reverted = commit_edits(&instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(&instance, "holder").await;
        assert!(merge_branch(&instance, "side").await, "the merge committed");
        let merged = current(&instance).await;
        let produced = produced_at(&instance, merged, F).await;
        assert_eq!(produced.merge.map(|(merge, _)| merge), Some(merged));
        let replaced = chain_at(&instance, reverted, F).await;
        assert_eq!(descending(&instance, merged, F, replaced).await, None);
    })
    .await;
}

/// A branch made from the holder's edit, whose own edit is numbered above the holder's kept
/// conclusion, doesn't descend from that conclusion: it reaches only the kept edit, which the
/// choice of the producing revision doesn't count, so the conclusion names the revision it lands.
#[tokio::test(flavor = "multi_thread")]
async fn a_sibling_of_the_kept_edit_is_not_named_over_a_kept_chain() {
    run(
        "caught_up_kept_sibling_producer",
        &TREE,
        |instance| async move {
            commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
            create_branch(&instance, "holder").await;
            let edited = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
            create_branch(&instance, "sibling").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
            commit_edits(&instance, &[Edit::Write(F, "x")], "Revert").await;
            switch_to(&instance, "holder").await;
            assert!(
                merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
                "the merge committed"
            );
            let kept = current(&instance).await;
            let z = node_at(&instance, edited, F).await.address.hash;
            let replaced = Latest {
                kept: Kept::Yes,
                ..chain(kept, z)
            };
            switch_to(&instance, "sibling").await;
            other_changes(&instance, 4).await;
            let sibling = commit_edits(&instance, &[Edit::Write(F, "s")], "S").await;
            assert!(number_of(&instance, sibling).await > number_of(&instance, kept).await);
            assert_eq!(descending(&instance, sibling, F, replaced).await, None);
        },
    )
    .await;
}

/// The holder's next edit, directly on its kept conclusion, whose file history skips that
/// conclusion for the holder's edit beneath it, doesn't reach the conclusion: the next conclusion
/// names the revision it lands, the edit, which holds other content than its first parent, so isn't
/// kept.
#[tokio::test(flavor = "multi_thread")]
async fn the_holder_s_edit_on_its_kept_conclusion_names_the_landed_revision() {
    run("caught_up_kept_next_edit", &TREE, |instance| async move {
        commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        create_branch(&instance, "holder").await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        commit_edits(&instance, &[Edit::Write(F, "x")], "Revert").await;
        switch_to(&instance, "holder").await;
        assert!(
            merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
            "the merge committed"
        );
        let kept = current(&instance).await;
        let z = node_at(&instance, edited, F).await.address.hash;
        let replaced = Latest {
            kept: Kept::Yes,
            ..chain(kept, z)
        };
        let next = commit_edits(&instance, &[Edit::Write(F, "n")], "N").await;
        assert_eq!(first_parent_history(&instance, next, F).await.0, edited);
        assert_eq!(descending(&instance, next, F, replaced).await, None);
        assert_ne!(node_at(&instance, next, F).await.address.hash, z);
    })
    .await;
}

/// A lookup that steps past `K_c` through `K_c`'s second slot, a merge that took the file from its
/// other parent, doesn't answer `stepped_past_first`: the merge changed the file on its line. One
/// that steps past `K_c` through its first slot, a rename, does.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_step_past_k_c_through_its_first_slot_is_stepped_past_first() {
    run(
        "caught_up_stepped_past_first",
        &TREE,
        |instance| async move {
            create_branch(&instance, "taken").await;
            let edited = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            other_changes(&instance, 1).await;
            assert!(
                merge_branch(&instance, "taken").await,
                "the merge committed"
            );
            let landed =
                commit_edits(&instance, &[Edit::Write("Top.txt", "landed")], "Landed").await;
            let lookup = async |landed: Hash, path: &str| {
                producing_revision(
                    &instance.repository,
                    &revision_state(&instance, landed).await,
                    node_id_at(&instance, landed, path)
                        .await
                        .expect("The revision holds the file"),
                    HOP_BUDGET,
                )
                .await
                .expect("Failed to find the producing revision")
            };
            let produced = lookup(landed, F).await;
            assert_eq!(
                (produced.revision, produced.stepped_past_first),
                (edited, false)
            );
            rename_f(&instance).await;
            let landed =
                commit_edits(&instance, &[Edit::Write("Top.txt", "renamed")], "Landed").await;
            let produced = lookup(landed, RENAMED).await;
            assert_eq!(
                (produced.revision, produced.stepped_past_first),
                (edited, true)
            );
        },
    )
    .await;
}
