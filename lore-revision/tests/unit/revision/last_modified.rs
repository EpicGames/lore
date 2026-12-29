// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The revision that last modified a file, from a revision's delta and its file history, read for
//! one node or for every node of a delta at once, and the revision that produced a file's content,
//! past the merges and renames that only carried it.

use std::sync::Arc;

use lore_base::types::Address;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeDelta;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::caught_up::HOP_BUDGET;
use lore_revision::revision::last_modified::DeltaNodes;
use lore_revision::revision::last_modified::Here;
use lore_revision::revision::last_modified::ProducingRevision;
use lore_revision::revision::last_modified::last_modified_revision;
use lore_revision::revision::last_modified::last_modified_revision_given;
use lore_revision::revision::last_modified::producing_revision;
use lore_revision::state::State;
use lore_storage::hash::hash_slice;

use super::caught_up::commit_diverged_sync;
use super::caught_up::holding;
use super::caught_up::node_block;
use super::caught_up::three_edits;
use super::caught_up::with_lost_reads;
use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit as commit_instance;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::merge_branch;
use super::instance::node_id_at;
use super::instance::revision_state;
use super::instance::run;
use super::instance::start_merge;
use super::instance::switch_to;
use crate::helper::in_memory::add;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::commit;
use crate::helper::in_memory::file;
use crate::helper::in_memory::modify;
use crate::helper::in_memory::revision_state as state_of;
use crate::helper::in_memory::run as in_memory_run;
use crate::helper::in_memory::with_history;

const F: &str = "Art/f.bin";
const TREE: [&str; 3] = [F, "Dir/a.txt", "Top.txt"];

/// The revision that last modified `path` at `revision`, as the primitive answers it.
async fn last_modified_at(instance: &Instance, revision: Hash, path: &str) -> Hash {
    let node = node_id_at(instance, revision, path)
        .await
        .expect("The file");
    let state = revision_state(instance, revision).await;
    let last = last_modified_revision(&instance.repository, &state, node)
        .await
        .expect("Failed to find the last modification");
    last.revision
}

/// The revision that authored the content of `path` at `revision`.
async fn producer_at(instance: &Instance, revision: Hash, path: &str) -> Hash {
    produced_at(instance, revision, path).await.revision
}

/// The authoring revision and the merge candidate the producing-revision lookup answers for the
/// content of `path` at `revision`.
async fn candidates_at(instance: &Instance, revision: Hash, path: &str) -> (Hash, Option<Hash>) {
    let produced = produced_at(instance, revision, path).await;
    (produced.revision, produced.merge.map(|(merge, _)| merge))
}

/// What the producing-revision lookup answers for the content of `path` at `revision`.
pub(super) async fn produced_at(
    instance: &Instance,
    revision: Hash,
    path: &str,
) -> ProducingRevision {
    let node = node_id_at(instance, revision, path)
        .await
        .expect("The file");
    producing_revision(
        &instance.repository,
        &revision_state(instance, revision).await,
        node,
        HOP_BUDGET,
    )
    .await
    .expect("Failed to find the producing revision")
}

/// The number of `revision`.
pub(super) async fn number_of(instance: &Instance, revision: Hash) -> u64 {
    revision_state(instance, revision).await.revision_number()
}

/// Merges branch `name` into the main branch, giving [`F`], at `path` in the merge, the content
/// `content`, and answers the merge.
pub(super) async fn merge_taking(
    instance: &Instance,
    name: &str,
    path: &'static str,
    content: &'static str,
) -> Hash {
    start_merge(instance, name, true)
        .await
        .expect("Failed to merge");
    let merged = commit_edits(instance, &[Edit::Write(path, content)], "Merge").await;
    assert!(
        !revision_state(instance, merged)
            .await
            .parent_other()
            .is_zero(),
        "the revision is a merge"
    );
    merged
}

/// The main branch edits [`F`] to X, and a branch made there makes `side`, which leaves F's content
/// alone; the main branch then edits F to Y, which a session concludes. Answers X's edit and Y's.
async fn undo_by_merge(instance: &Instance, side: Edit) -> (Hash, Hash) {
    let x = commit_edits(instance, &[Edit::Write(F, "x")], "X").await;
    create_branch(instance, "old").await;
    commit_edits(instance, &[side], "Side").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let y = commit_edits(instance, &[Edit::Write(F, "y")], "Y").await;
    (x, y)
}

/// A merge of a branch made before the concluded edit, which never touched the file, records no
/// history of the file from that branch: older content written back over it is the merge's own
/// edit, so the merge authored it, and is no merge candidate.
#[tokio::test(flavor = "multi_thread")]
async fn older_content_written_over_a_merge_is_authored_by_the_merge() {
    run(
        "producer_written_over_merge",
        &TREE,
        |instance| async move {
            undo_by_merge(&instance, Edit::Write("Top.txt", "old")).await;
            let merged = merge_taking(&instance, "old", F, "x").await;
            assert_eq!(candidates_at(&instance, merged, F).await, (merged, None));
        },
    )
    .await;
}

/// A merge that takes back older content from a branch made before the concluded edit that only
/// renamed the file took the file from its other parent: the lookup steps past the merge and the
/// rename to the edit that authored the content, and answers the merge as its merge candidate.
#[tokio::test(flavor = "multi_thread")]
async fn the_merge_candidate_is_the_merge_past_a_rename_on_the_merged_branch() {
    const G: &str = "Art/g.bin";
    run("producer_undo_past_rename", &TREE, |instance| async move {
        let (x, _) = undo_by_merge(&instance, Edit::Move(F, G)).await;
        let merged = merge_taking(&instance, "old", G, "x").await;
        assert_eq!(candidates_at(&instance, merged, G).await, (x, Some(merged)));
    })
    .await;
}

/// A revision after `parent` that gives the file `node` the content `content`, its history's slots
/// rewritten to name `slots`, each a revision and the file's node there.
pub(super) async fn carried_by(
    repository: &Arc<RepositoryContext>,
    parent: Hash,
    node: NodeID,
    content: &str,
    slots: [(Hash, NodeID); 2],
) -> Hash {
    let state = state_of(repository, parent).await;
    let like = state
        .node(repository.clone(), node)
        .await
        .expect("Failed to read the node");
    modify(
        &state,
        repository,
        node,
        holding(like, content),
        NodeFlags::StagedModify,
    )
    .await;
    let revision = commit(repository, &state, parent, branch_id()).await;
    with_history(repository, revision, node, |history| {
        for (slot, (revision, node)) in slots.into_iter().enumerate() {
            history.revision[slot] = revision;
            history.node[slot] = node;
        }
    })
    .await
}

/// The authoring revision and the merge candidate the lookup answers for the content `merged`
/// holds at `node`.
async fn candidates_in(
    repository: &Arc<RepositoryContext>,
    merged: Hash,
    node: NodeID,
) -> (Hash, Option<Hash>) {
    let produced = producing_revision(
        repository,
        &state_of(repository, merged).await,
        node,
        HOP_BUDGET,
    )
    .await
    .expect("Failed to find the producing revision");
    (produced.revision, produced.merge.map(|(merge, _)| merge))
}

/// A revision the lookup steps past through its second slot, whose first slot names no revision,
/// took the file from its other parent: it is the merge candidate.
#[tokio::test]
async fn the_merge_candidate_is_a_second_slot_step_whose_first_slot_is_absent() {
    in_memory_run(|repository| async move {
        let (node, [_, second, third], _) = three_edits(&repository).await;
        let absent = carried_by(
            &repository,
            third,
            node,
            "second",
            [(Hash::default(), 0), (second, node)],
        )
        .await;
        assert_eq!(
            candidates_in(&repository, absent, node).await,
            (second, Some(absent))
        );
    })
    .await;
}

/// A merge the lookup steps past through its second slot, whose first slot names a revision the
/// store no longer holds, only carried the content: the lookup answers the revision that authored
/// it, and no merge candidate.
#[tokio::test]
async fn a_merge_whose_first_slot_is_gone_is_no_merge_candidate() {
    in_memory_run(|repository| async move {
        let (node, [_, second, third], _) = three_edits(&repository).await;
        let merge = carried_by(
            &repository,
            third,
            node,
            "second",
            [
                (hash_slice(b"an obliterated revision"), node),
                (second, node),
            ],
        )
        .await;
        assert_eq!(
            candidates_in(&repository, merge, node).await,
            (second, None)
        );
    })
    .await;
}

/// A holder branch made from the main branch at X merges a branch that authored Y, taking Y, at a
/// merge numbered below the main branch's revert: the lookup answers the revision that authored Y,
/// and the holder's merge as the merge candidate, whatever its number.
#[tokio::test(flavor = "multi_thread")]
async fn a_holder_merge_below_the_chain_latest_is_the_merge_candidate() {
    run(
        "producer_holder_merge_below_replaced",
        &TREE,
        |instance| async move {
            commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
            create_branch(&instance, "side").await;
            let authored = commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            create_branch(&instance, "holder").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Other").await;
            commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
            let reverted = commit_edits(&instance, &[Edit::Write(F, "x")], "Revert").await;
            switch_to(&instance, "holder").await;
            assert!(merge_branch(&instance, "side").await, "the merge committed");
            let merged = current(&instance).await;
            assert!(number_of(&instance, merged).await < number_of(&instance, reverted).await);
            assert_eq!(
                candidates_at(&instance, merged, F).await,
                (authored, Some(merged))
            );
        },
    )
    .await;
}

/// A merge the lookup steps past through its second slot, whose first slot holds other content,
/// took the file from its other parent: the lookup answers the authoring revision and the merge.
#[tokio::test]
async fn a_merge_whose_first_slot_holds_other_content_is_the_merge_candidate() {
    in_memory_run(|repository| async move {
        let (node, [first, second, third], _) = three_edits(&repository).await;
        let merge = carried_by(
            &repository,
            third,
            node,
            "second",
            [(first, node), (second, node)],
        )
        .await;
        assert_eq!(
            candidates_in(&repository, merge, node).await,
            (second, Some(merge))
        );
    })
    .await;
}

/// A revision the lookup steps past through its second slot, whose first slot names a revision
/// with other content, took the file from its other parent and is the merge candidate; where the
/// store no longer holds that slot's node block, it only carried the content, and is none.
#[tokio::test]
async fn a_merge_whose_first_slot_block_is_gone_is_no_merge_candidate() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [first, second, third], _) = three_edits(&writer).await;
        let carried = carried_by(
            &writer,
            third,
            node,
            "second",
            [(first, node), (second, node)],
        )
        .await;
        assert_eq!(
            candidates_in(&writer, carried, node).await,
            (second, Some(carried))
        );
        let lost = node_block(&writer, first, NodeBlock::index(node)).await;
        counting.lose_reads_of([lost]);
        assert_eq!(
            candidates_in(&repository, carried, node).await,
            (second, None)
        );
    })
    .await;
}

/// Of two revisions the lookup steps past through their second slots, the one nearer the
/// concluding revision is the merge candidate.
#[tokio::test]
async fn the_merge_candidate_is_the_nearer_of_two_second_slot_steps() {
    in_memory_run(|repository| async move {
        let (node, [_, second, third], _) = three_edits(&repository).await;
        let earlier = carried_by(
            &repository,
            third,
            node,
            "second",
            [(Hash::default(), 0), (second, node)],
        )
        .await;
        let nearer = carried_by(
            &repository,
            earlier,
            node,
            "second",
            [(Hash::default(), 0), (earlier, node)],
        )
        .await;
        assert_eq!(
            candidates_in(&repository, nearer, node).await,
            (second, Some(nearer))
        );
    })
    .await;
}

/// A merge a diverged sync commits is built from its other parent, the local revision, and its
/// first slot names the local line: where the file's content there is a local edit the remote line
/// didn't touch, the merge's first slot holds that content, so the merge counts as only carrying
/// it: the lookup answers the local edit, and no merge candidate.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_built_from_its_other_parent_is_no_merge_candidate_over_a_local_edit() {
    run("producer_rebased_merge", &TREE, |instance| async move {
        create_branch(&instance, "upstream").await;
        let fetched =
            commit_edits(&instance, &[Edit::Write("Top.txt", "upstream")], "Upstream").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "local")], "Local").await;
        let local = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "local")], "Other").await;
        let merged = commit_diverged_sync(&instance, local, fetched).await;
        assert_eq!(
            revision_state(&instance, merged).await.parents(),
            [fetched, local]
        );
        assert_eq!(candidates_at(&instance, merged, F).await, (edited, None));
    })
    .await;
}

/// A merge that resolved the file's conflict to its own side kept its first side's content, and so
/// took no change of the file from its other parent: the lookup answers the edit that authored the
/// content under it, and no merge candidate.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_resolved_to_mine_is_no_merge_candidate() {
    run("producer_resolved_mine", &TREE, |instance| async move {
        commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        create_branch(&instance, "feat-r").await;
        let z = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        let w = commit_edits(&instance, &[Edit::Write(F, "w")], "W").await;
        switch_to(&instance, "feat-r").await;
        let before = current(&instance).await;
        let _conflicted = start_merge(&instance, branch::DEFAULT_DEFAULT_NAME, false).await;
        assert_eq!(
            current(&instance).await,
            before,
            "the merge stops at the conflict"
        );
        let path = instance.path.join(F);
        branch::merge::merge_resolve_mine(
            instance.repository.clone(),
            &instance.write_token,
            LoreArray::from_vec(vec![LoreString::from(path.as_path())]),
        )
        .await
        .expect("Failed to resolve the conflict");
        let merged = commit_instance(&instance, "Resolved")
            .await
            .expect("Failed to commit the merge");
        assert!(
            !revision_state(&instance, merged)
                .await
                .parent_other()
                .is_zero(),
            "the revision is a merge"
        );
        assert!(number_of(&instance, z).await < number_of(&instance, w).await);
        assert_eq!(candidates_at(&instance, merged, F).await, (z, None));
    })
    .await;
}

/// Content that only renames carried, with no merge stepped past, is answered as the revision that
/// authored it, with no merge candidate.
#[tokio::test(flavor = "multi_thread")]
async fn a_lookup_with_no_merge_stepped_past_answers_no_merge_candidate() {
    const G: &str = "Art/g.bin";
    run("producer_no_merge", &TREE, |instance| async move {
        let x = commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        create_branch(&instance, "renamer").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write(F, "y")], "Y").await;
        switch_to(&instance, "renamer").await;
        let renamed = commit_edits(&instance, &[Edit::Move(F, G)], "Rename").await;
        assert_eq!(candidates_at(&instance, renamed, G).await, (x, None));
    })
    .await;
}

/// Where the lookup steps past two merges, the merge candidate is the first that took the file from
/// its other parent: a later merge that took a rename of the file from another branch kept the
/// content through its first slot and only carried it, so the earlier merge, which brought the
/// older content back, is the candidate.
#[tokio::test(flavor = "multi_thread")]
async fn the_merge_candidate_is_the_first_merge_that_took_the_file_from_its_other_parent() {
    const G: &str = "Art/g.bin";
    const H: &str = "Art/h.bin";
    run("producer_two_merges", &TREE, |instance| async move {
        let (x, _) = undo_by_merge(&instance, Edit::Move(F, G)).await;
        let merged = merge_taking(&instance, "old", G, "x").await;
        create_branch(&instance, "again").await;
        commit_edits(&instance, &[Edit::Move(G, H)], "Rename again").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        assert!(
            merge_branch(&instance, "again").await,
            "the merge committed"
        );
        let later = current(&instance).await;
        assert_eq!(candidates_at(&instance, later, H).await, (x, Some(merged)));
    })
    .await;
}

/// A merge that took another branch's edit of the file answers that edit as the authoring revision
/// and itself as the merge candidate.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_another_branch_s_edit_answers_both_candidates() {
    run("producer_both_candidates", &TREE, |instance| async move {
        commit_edits(&instance, &[Edit::Write(F, "x")], "X").await;
        create_branch(&instance, "feature").await;
        let z = commit_edits(&instance, &[Edit::Write(F, "z")], "Z").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        assert!(
            merge_branch(&instance, "feature").await,
            "the merge committed"
        );
        let merged = current(&instance).await;
        assert_eq!(candidates_at(&instance, merged, F).await, (z, Some(merged)));
    })
    .await;
}

/// A revision that modified the file answers itself; a later one that left the file alone answers
/// the earlier revision from its file history.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_modified_revision_is_the_latest_one_where_it_modified_the_file() {
    run("last_modified_latest", &TREE, |instance| async move {
        let edited = commit_edits(&instance, &[Edit::Write(F, "edited")], "Edit").await;
        assert_eq!(last_modified_at(&instance, edited, F).await, edited);
        let later = commit_edits(&instance, &[Edit::Write("Top.txt", "later")], "Later").await;
        assert_eq!(last_modified_at(&instance, later, F).await, edited);
    })
    .await;
}

/// The delta read once for every node answers as the delta scanned for each node does, for every
/// node of a delta that modifies, adds and deletes files.
#[tokio::test(flavor = "multi_thread")]
async fn the_batch_form_agrees_with_the_single_form_on_every_node() {
    in_memory_run(|repository| async move {
        let branch = branch_id();
        let state = State::new();
        let mut nodes = Vec::new();
        for index in 0..1_500 {
            let name = format!("f{index:05}.bin");
            let f = file(&name);
            nodes.push((
                add(&state, repository.clone(), ROOT_NODE, f, &name).await,
                f,
            ));
        }
        let first = commit(&repository, &state, Hash::default(), branch).await;
        let state = state_of(&repository, first).await;
        for &(node, f) in nodes.iter().step_by(2) {
            let address = Address {
                hash: hash_slice(format!("{node}").as_bytes()),
                context: f.address.context,
            };
            modify(&state, &repository, node, address, NodeFlags::StagedModify).await;
        }
        for &(node, _) in nodes.iter().skip(1).step_by(7) {
            state
                .node_delete(repository.clone(), node)
                .await
                .expect("Failed to delete");
        }
        for index in 0..300 {
            let name = format!("g{index:05}.bin");
            add(&state, repository.clone(), ROOT_NODE, file(&name), &name).await;
        }
        let latest = commit(&repository, &state, first, branch).await;
        let state = state_of(&repository, latest).await;
        let delta = DeltaNodes::of(&repository, &state)
            .await
            .expect("Failed to read the delta");
        let last_node = state.block_count() * 512 - 1;
        let mut changed = 0;
        for node in 1..=last_node as NodeID {
            let single = match state
                .node_change(repository.clone(), node)
                .await
                .expect("Failed to read the delta")
            {
                Some(entry) => Here::of(&entry),
                None => Here::Unchanged,
            };
            assert_eq!(delta.here(node), single, "node {node}");
            if single != Here::Unchanged {
                changed += 1;
                assert_eq!(
                    last_modified_revision_given(&repository, &state, node, delta.here(node))
                        .await
                        .expect("Failed to answer the batch form"),
                    last_modified_revision(&repository, &state, node)
                        .await
                        .expect("Failed to answer the single form"),
                    "node {node}"
                );
            }
        }
        assert!(changed > nodes.len() / 3, "{changed} changed nodes");
    })
    .await;
}

/// A merge that took the file unchanged from its other side only carried it: the producer is the
/// revision on that side that edited it.
#[tokio::test(flavor = "multi_thread")]
async fn the_producer_is_found_past_a_merge_that_took_the_file_from_its_other_side() {
    run("producer_past_merge", &TREE, |instance| async move {
        create_branch(&instance, "feature").await;
        let edited = commit_edits(&instance, &[Edit::Write(F, "edited")], "Edit").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        assert!(
            merge_branch(&instance, "feature").await,
            "the merge committed"
        );
        let merged = current(&instance).await;
        assert_eq!(last_modified_at(&instance, merged, F).await, merged);
        assert_eq!(producer_at(&instance, merged, F).await, edited);

        let later = commit_edits(&instance, &[Edit::Write("Top.txt", "again")], "Later").await;
        assert_eq!(producer_at(&instance, later, F).await, edited);
    })
    .await;
}

/// A merge a diverged sync commits builds its tree from the local revision, its other parent: the
/// producer of a file it took from either side is the revision on that side that edited it.
#[tokio::test(flavor = "multi_thread")]
async fn the_producer_is_found_past_a_merge_built_from_its_other_parent() {
    for local_edits in [true, false] {
        run(
            "producer_past_rebased_merge",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "upstream").await;
                let fetched_edit = if local_edits {
                    Edit::Write("Top.txt", "upstream")
                } else {
                    Edit::Write(F, "upstream")
                };
                let fetched = commit_edits(&instance, &[fetched_edit], "Upstream").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let local_edit = if local_edits {
                    Edit::Write(F, "local")
                } else {
                    Edit::Write("Dir/a.txt", "local")
                };
                let local = commit_edits(&instance, &[local_edit], "Local").await;
                let merged = commit_diverged_sync(&instance, local, fetched).await;
                assert_eq!(
                    revision_state(&instance, merged).await.parents(),
                    [fetched, local]
                );
                let expected = if local_edits { local } else { fetched };
                assert_eq!(
                    producer_at(&instance, merged, F).await,
                    expected,
                    "local edits: {local_edits}"
                );
            },
        )
        .await;
    }
}

/// A rename changes the file's entry and not its content: the producer is the edit before it.
#[tokio::test(flavor = "multi_thread")]
async fn the_producer_is_found_past_a_rename() {
    run("producer_past_rename", &TREE, |instance| async move {
        let edited = commit_edits(&instance, &[Edit::Write(F, "edited")], "Edit").await;
        let renamed = commit_edits(&instance, &[Edit::Move(F, "Art/g.bin")], "Rename").await;
        assert_eq!(
            last_modified_at(&instance, renamed, "Art/g.bin").await,
            renamed
        );
        assert_eq!(producer_at(&instance, renamed, "Art/g.bin").await, edited);
    })
    .await;
}

/// A merge that gave the file content neither side holds authored it: the producer is the merge,
/// at the merge and at a later revision that left the file alone.
#[tokio::test(flavor = "multi_thread")]
async fn the_producer_is_a_merge_that_changed_the_file() {
    run("producer_merge_changed", &TREE, |instance| async move {
        create_branch(&instance, "feature").await;
        commit_edits(&instance, &[Edit::Write(F, "feature")], "Edit").await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        commit_edits(&instance, &[Edit::Write("Top.txt", "main")], "Main").await;
        start_merge(&instance, "feature", true)
            .await
            .expect("Failed to merge");
        let merged = commit_edits(&instance, &[Edit::Write(F, "merged")], "Merge").await;
        assert!(
            !revision_state(&instance, merged)
                .await
                .parent_other()
                .is_zero(),
            "the revision is a merge"
        );
        assert_eq!(producer_at(&instance, merged, F).await, merged);

        let later = commit_edits(&instance, &[Edit::Write("Top.txt", "again")], "Later").await;
        assert_eq!(producer_at(&instance, later, F).await, merged);
    })
    .await;
}

/// The lookup steps past at most its budget of revisions that only carried the content, and fails
/// past it.
#[tokio::test(flavor = "multi_thread")]
async fn the_producer_lookup_fails_past_its_budget() {
    const H: &str = "Art/h.bin";
    run("producer_budget", &TREE, |instance| async move {
        let edited = commit_edits(&instance, &[Edit::Write(F, "edited")], "Edit").await;
        commit_edits(&instance, &[Edit::Move(F, "Art/g.bin")], "Rename").await;
        let renamed = commit_edits(&instance, &[Edit::Move("Art/g.bin", H)], "Rename").await;
        let node = node_id_at(&instance, renamed, H).await.expect("The file");
        let state = revision_state(&instance, renamed).await;
        let found = producing_revision(&instance.repository, &state, node, 2)
            .await
            .expect("Failed to find the producing revision");
        assert_eq!(found.revision, edited);
        let err = producing_revision(&instance.repository, &state, node, 1)
            .await
            .expect_err("two revisions to step past exceed a budget of one");
        assert!(err.is_max_history_search_depth(), "{err:?}");
    })
    .await;
}

/// A slot naming a revision the store no longer holds is passed over: the revision that last
/// modified the file, with nothing to step to, produced it.
#[tokio::test]
async fn the_producer_lookup_passes_over_a_revision_the_store_no_longer_holds() {
    in_memory_run(|repository| async move {
        let (node, [_, _, third], _) = three_edits(&repository).await;
        let rewritten = with_history(&repository, third, node, |history| {
            history.revision = [
                hash_slice(b"a pruned revision"),
                hash_slice(b"another pruned revision"),
            ];
        })
        .await;
        let state = state_of(&repository, rewritten).await;
        let found = producing_revision(&repository, &state, node, HOP_BUDGET)
            .await
            .expect("Failed to find the producing revision");
        assert_eq!(found.revision, rewritten);
    })
    .await;
}

/// A revision whose file history the store no longer holds produced the content, and a slot naming
/// a node its revision's tree doesn't have is passed over, rather than either failing the lookup.
/// A start the history names past its revision's tree fails it, though the history records the
/// file added there without a merge, and so does a start whose tree the store no longer holds.
#[tokio::test]
async fn the_producer_lookup_stops_at_a_history_it_cannot_follow() {
    with_lost_reads(|writer, repository, counting| async move {
        let state = State::new();
        let (f, g) = (file("f.bin"), file("g.bin"));
        let f_node = add(&state, writer.clone(), ROOT_NODE, f, "f.bin").await;
        let g_node = add(&state, writer.clone(), ROOT_NODE, g, "g.bin").await;
        let first = commit(&writer, &state, Hash::default(), branch_id()).await;
        let state = state_of(&writer, first).await;
        modify(
            &state,
            &writer,
            f_node,
            holding(f, "edited"),
            NodeFlags::StagedModify,
        )
        .await;
        let edited = commit(&writer, &state, first, branch_id()).await;
        let state = state_of(&writer, edited).await;
        modify(
            &state,
            &writer,
            g_node,
            holding(g, "edited"),
            NodeFlags::StagedModify,
        )
        .await;
        let carried = commit(&writer, &state, edited, branch_id()).await;
        let past =
            ((NodeBlock::index(f_node) + 64) * lore_revision::node::BLOCK_NODE_COUNT) as NodeID;
        let naming = async |slot_node: NodeID| {
            with_history(&writer, edited, f_node, |history| {
                history.revision[0] = carried;
                history.node[0] = slot_node;
                history.action[0] = FileAction::Keep as u16;
            })
            .await
        };
        let through_carried = naming(f_node).await;
        let past_tree = naming(past).await;
        let added_past_tree = with_history(&writer, carried, f_node, |history| {
            history.revision[0] = edited;
            history.node[0] = past;
            history.action[0] = FileAction::Add as u16;
            history.flags[0] = 0;
        })
        .await;
        let through_edited = with_history(&writer, carried, f_node, |history| {
            history.revision[0] = edited;
            history.node[0] = f_node;
            history.action[0] = FileAction::Keep as u16;
        })
        .await;
        let lost = state_of(&writer, carried)
            .await
            .tree(writer.clone())
            .await
            .expect("Failed to read the tree")
            .hash_file_metadata;
        counting.lose_reads_of([lost]);
        let producer = async |revision: Hash| {
            producing_revision(
                &repository,
                &state_of(&repository, revision).await,
                f_node,
                HOP_BUDGET,
            )
            .await
            .expect("Failed to find the producing revision")
            .revision
        };
        assert_eq!(producer(through_carried).await, carried);
        assert_eq!(producer(past_tree).await, past_tree);

        let err = producing_revision(
            &repository,
            &state_of(&repository, added_past_tree).await,
            f_node,
            HOP_BUDGET,
        )
        .await
        .expect_err("a start past its revision's tree fails the lookup");
        assert!(err.is_internal(), "{err:?}");

        counting.lose_reads_of([state_of(&writer, edited).await.tree_hash()]);
        let err = producing_revision(
            &repository,
            &state_of(&repository, through_edited).await,
            f_node,
            HOP_BUDGET,
        )
        .await
        .expect_err("a start whose tree is gone fails the lookup");
        assert!(err.is_address_not_found(), "{err:?}");
    })
    .await;
}

/// A node the delta lists more than once is answered from its first entry other than a deletion,
/// as the single form answers it, whichever order an add and a modification come in.
#[test]
fn the_batch_form_answers_a_node_listed_twice_from_its_first_entry() {
    let entry = |action: FileAction| NodeDelta {
        node: 5,
        action: action as u16,
        ..Default::default()
    };
    for (entries, added) in [
        (
            [
                entry(FileAction::Delete),
                entry(FileAction::Keep),
                entry(FileAction::Add),
            ],
            false,
        ),
        (
            [
                entry(FileAction::Delete),
                entry(FileAction::Add),
                entry(FileAction::Keep),
            ],
            true,
        ),
    ] {
        let delta = DeltaNodes::of_entries(&entries);
        assert_eq!(delta.here(5), Here::Changed { added }, "{entries:?}");
        assert_eq!(delta.here(6), Here::Unchanged);
    }
}

/// A slot whose revision's tree the store no longer holds is passed over, as one whose revision it
/// no longer holds is: the revision that last modified the file, with nothing to step to, produced
/// it.
#[tokio::test]
async fn the_producer_lookup_passes_over_a_slot_whose_tree_is_gone() {
    with_lost_reads(|writer, repository, counting| async move {
        let (node, [_, _, third], _) = three_edits(&writer).await;
        let carried = commit(&writer, &state_of(&writer, third).await, third, branch_id()).await;
        let rewritten = with_history(&writer, third, node, |history| {
            history.revision[1] = carried;
            history.node[1] = node;
        })
        .await;
        let lost = state_of(&writer, carried).await.tree_hash();
        counting.lose_reads_of([lost]);
        let found = producing_revision(
            &repository,
            &state_of(&repository, rewritten).await,
            node,
            HOP_BUDGET,
        )
        .await
        .expect("Failed to find the producing revision");
        assert_eq!(found.revision, rewritten);
    })
    .await;
}
