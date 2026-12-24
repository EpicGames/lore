// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_revision::change;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::change::NodeChangeState;
use lore_revision::commit::BasedOn;
use lore_revision::lore::BranchId;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::MergedHistories;
use lore_revision::revision::MergesAcross;
use lore_revision::revision::deletions::Deletions;
use lore_revision::revision::find_last_merged_revision;
use lore_revision::revision::is_last_change_merged;
use lore_revision::revision::stands_unwalked;
use lore_revision::state::NodeMapping;
use lore_revision::state::State;
use lore_revision::util::path::RelativePathBuf;

use crate::helper::in_memory;
use crate::helper::in_memory::add;
use crate::helper::in_memory::add_staged;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::commit;
use crate::helper::in_memory::file;
use crate::helper::in_memory::revision_state;
use crate::helper::in_memory::token;
use crate::helper::in_place;
use crate::helper::test_store_create;

/// The deletions of a diff whose conflicts delete nothing, which the changes here are.
async fn no_deletions(repository: &RepositoryContext) -> Deletions {
    Deletions::walk(
        std::iter::empty::<&(NodeChange, NodeChange)>(),
        repository.id,
        0,
        1,
    )
    .await
    .expect("walking no history lines")
}

/// Sets the history of `node_id` in `state` to `first` along the first parent and `second` along
/// the second, each a revision and the file's node ID there, both as modifications, and serializes
/// `state`.
async fn with_history(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    node_id: NodeID,
    first: (Hash, NodeID),
    second: (Hash, NodeID),
) -> Hash {
    let metadata_node = node_to_file_metadata(node_id);
    let block_index = NodeFileMetadataBlock::index(metadata_node);
    let block = state
        .block_file_metadata(repository.clone(), block_index)
        .await
        .expect("reading the file metadata block");
    let dirtied = {
        let mut writer = block.write();
        let history = writer.node(NodeFileMetadata::index(metadata_node));
        history.revision = [first.0, second.0];
        history.node = [first.1, second.1];
        history.action = [FileAction::Keep as u16; 2];
        history.flags = [0; 2];
        writer.mark_dirty()
    };
    if dirtied {
        state.block_file_metadata_modified(block, block_index);
        state.mark_dirty();
    }
    state
        .serialize(repository.clone(), &token())
        .await
        .expect("serializing the revision")
}

/// A change whose target side is `node_id` of `state`, at `path`.
fn change_at(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    node_id: NodeID,
    path: &str,
) -> NodeChange {
    let side = NodeChangeState {
        mapping: NodeMapping {
            repository: repository.clone(),
            state: state.clone(),
            path: RelativePathBuf::new().push_and_freeze(path),
            node: node_id,
        },
        observed: None,
        flags: NodeFlags::File,
        address: Address::default(),
        mode: 0,
    };
    NodeChange {
        action: FileAction::Keep,
        flags: change::Flags::None,
        from: side.clone(),
        to: side,
    }
}

/// The target branch merged `shared.txt` from the source branch in a revision that gives the file
/// another node ID than the merge of divergent history after it. The walk reads that revision's
/// history at the node ID the merge's history records for the file there, and finds the merge from
/// the source branch.
#[tokio::test]
async fn the_last_merged_revision_is_found_past_a_merge_that_gives_the_file_another_node_id() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let target = branch_id();
        let source = branch_id();
        let local = branch_id();

        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("base.txt"),
            "base.txt",
        )
        .await;
        let branch_point = commit(&repository, &state, Hash::default(), target).await;

        let shared = file("shared.txt");
        let source_state = revision_state(&repository, branch_point).await;
        let shared_in_source = add(
            &source_state,
            repository.clone(),
            ROOT_NODE,
            shared,
            "shared.txt",
        )
        .await;
        let merged_from_source = commit(&repository, &source_state, branch_point, source).await;

        let remote = revision_state(&repository, branch_point).await;
        add(
            &remote,
            repository.clone(),
            ROOT_NODE,
            file("earlier.txt"),
            "earlier.txt",
        )
        .await;
        let shared_in_remote =
            add(&remote, repository.clone(), ROOT_NODE, shared, "shared.txt").await;
        commit(&repository, &remote, branch_point, target).await;
        remote.set_parent_other(merged_from_source);
        let remote_latest = with_history(
            &repository,
            &remote,
            shared_in_remote,
            (Hash::default(), INVALID_NODE),
            (merged_from_source, shared_in_source),
        )
        .await;

        let local_state = revision_state(&repository, branch_point).await;
        let shared_in_local = add(
            &local_state,
            repository.clone(),
            ROOT_NODE,
            shared,
            "shared.txt",
        )
        .await;
        let local_latest = commit(&repository, &local_state, branch_point, local).await;
        assert_ne!(shared_in_local, shared_in_remote);

        let merge = revision_state(&repository, local_latest).await;
        add(
            &merge,
            repository.clone(),
            ROOT_NODE,
            file("merge.txt"),
            "merge.txt",
        )
        .await;
        let merged = commit(&repository, &merge, local_latest, local).await;
        let merge = revision_state(&repository, merged).await;
        merge.set_parent_self(remote_latest);
        merge.set_parent_other(local_latest);
        let merge_revision = with_history(
            &repository,
            &merge,
            shared_in_local,
            (remote_latest, shared_in_remote),
            (local_latest, shared_in_local),
        )
        .await;

        let merge = revision_state(&repository, merge_revision).await;
        let state_branch_point = revision_state(&repository, branch_point).await;
        let found = find_last_merged_revision(
            &change_at(&repository, &merge, shared_in_local, "shared.txt"),
            source,
            target,
            state_branch_point,
            &no_deletions(&repository).await,
        )
        .await
        .expect("walking the history");

        let source_revision = revision_state(&repository, merged_from_source).await;
        assert_eq!(
            found,
            Some((merged_from_source, source_revision.revision_number()))
        );
    }))
    .await;
}

/// The source branch revision `old.txt` was added in, and its node there, on top of
/// `branch_point`.
async fn source_add(
    repository: &Arc<RepositoryContext>,
    branch_point: Hash,
    source: BranchId,
) -> (Hash, NodeID) {
    let state = revision_state(repository, branch_point).await;
    let node_id = add(
        &state,
        repository.clone(),
        ROOT_NODE,
        file("old.txt"),
        "old.txt",
    )
    .await;
    (
        commit(repository, &state, branch_point, source).await,
        node_id,
    )
}

/// The target branch adds `new.txt` in the revision the walk starts from, at a node whose history
/// still names a merge of another file from the source branch. The file has no history before
/// that revision, so the walk finds no merge.
#[tokio::test]
async fn a_file_the_target_adds_in_the_start_revision_has_no_last_merge() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let target = branch_id();
        let source = branch_id();

        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("base.txt"),
            "base.txt",
        )
        .await;
        let branch_point = commit(&repository, &state, Hash::default(), target).await;
        let (merged_from_source, old_in_source) =
            source_add(&repository, branch_point, source).await;

        let state = revision_state(&repository, branch_point).await;
        let added = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("new.txt"),
            "new.txt",
        )
        .await;
        let adding = commit(&repository, &state, branch_point, target).await;
        let start = with_history(
            &repository,
            &revision_state(&repository, adding).await,
            added,
            (branch_point, added),
            (merged_from_source, old_in_source),
        )
        .await;

        let start = revision_state(&repository, start).await;
        let found = find_last_merged_revision(
            &change_at(&repository, &start, added, "new.txt"),
            source,
            target,
            revision_state(&repository, branch_point).await,
            &no_deletions(&repository).await,
        )
        .await
        .expect("walking the history");

        assert_eq!(found, None);
    }))
    .await;
}

/// The target branch adds `new.txt` at a node whose history still names a merge of another file
/// from the source branch, and changes another file after it. The walk stops at the revision that
/// added the file and finds no merge.
#[tokio::test]
async fn the_walk_stops_at_the_revision_the_target_added_the_file_in() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let target = branch_id();
        let source = branch_id();

        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("base.txt"),
            "base.txt",
        )
        .await;
        let branch_point = commit(&repository, &state, Hash::default(), target).await;
        let (merged_from_source, old_in_source) =
            source_add(&repository, branch_point, source).await;

        let state = revision_state(&repository, branch_point).await;
        let added = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("new.txt"),
            "new.txt",
        )
        .await;
        let adding = commit(&repository, &state, branch_point, target).await;
        let adding = with_history(
            &repository,
            &revision_state(&repository, adding).await,
            added,
            (branch_point, added),
            (merged_from_source, old_in_source),
        )
        .await;

        let state = revision_state(&repository, adding).await;
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("later.txt"),
            "later.txt",
        )
        .await;
        let latest = commit(&repository, &state, adding, branch_id()).await;

        let latest = revision_state(&repository, latest).await;
        let found = find_last_merged_revision(
            &change_at(&repository, &latest, added, "new.txt"),
            source,
            target,
            revision_state(&repository, branch_point).await,
            &no_deletions(&repository).await,
        )
        .await
        .expect("walking the history");

        assert_eq!(found, None);
    }))
    .await;
}

/// The remote side merges `shared.txt` from the source branch at another node ID than the merge
/// of divergent history after it gives the file, and the history weave records both. The walk from
/// that merge follows the node ID the history records and finds the merge from the source branch.
#[tokio::test]
async fn the_last_merged_revision_is_found_past_a_woven_merge_of_divergent_history() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let target = branch_id();
        let source = branch_id();
        let local = branch_id();
        let merged_in = NodeFlags::StagedAdd | NodeFlags::StagedMerge;

        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("base.txt"),
            "base.txt",
        )
        .await;
        let branch_point = commit(&repository, &state, Hash::default(), target).await;

        let shared = file("shared.txt");
        let source_state = revision_state(&repository, branch_point).await;
        add(
            &source_state,
            repository.clone(),
            ROOT_NODE,
            shared,
            "shared.txt",
        )
        .await;
        let merged_from_source = commit(&repository, &source_state, branch_point, source).await;

        let remote = revision_state(&repository, branch_point).await;
        add(
            &remote,
            repository.clone(),
            ROOT_NODE,
            file("earlier.txt"),
            "earlier.txt",
        )
        .await;
        add(
            &remote,
            repository.clone(),
            ROOT_NODE,
            file("later.txt"),
            "later.txt",
        )
        .await;
        let shared_in_remote = add_staged(
            &remote,
            repository.clone(),
            ROOT_NODE,
            shared,
            "shared.txt",
            merged_in,
        )
        .await;
        let remote_commit = commit(&repository, &remote, branch_point, target).await;
        let remote = revision_state(&repository, remote_commit).await;
        remote.set_parent_other(merged_from_source);
        in_memory::weave_recorded_delta(&repository, &remote, BasedOn::FirstParent).await;
        let remote_latest = remote
            .serialize(repository.clone(), &token())
            .await
            .expect("serializing the merge from the source branch");

        let local_state = revision_state(&repository, branch_point).await;
        add(
            &local_state,
            repository.clone(),
            ROOT_NODE,
            file("local.txt"),
            "local.txt",
        )
        .await;
        let local_latest = commit(&repository, &local_state, branch_point, local).await;

        let merge = revision_state(&repository, local_latest).await;
        let shared_in_merge = add_staged(
            &merge,
            repository.clone(),
            ROOT_NODE,
            shared,
            "shared.txt",
            merged_in,
        )
        .await;
        let merged = commit(&repository, &merge, local_latest, local).await;
        assert_ne!(shared_in_merge, shared_in_remote);

        let merge = revision_state(&repository, merged).await;
        merge.set_parent_self(remote_latest);
        merge.set_parent_other(local_latest);
        in_memory::weave_recorded_delta(&repository, &merge, BasedOn::Other).await;

        let found = find_last_merged_revision(
            &change_at(&repository, &merge, shared_in_merge, "shared.txt"),
            source,
            target,
            revision_state(&repository, branch_point).await,
            &no_deletions(&repository).await,
        )
        .await
        .expect("walking the history");

        let source_revision = revision_state(&repository, merged_from_source).await;
        assert_eq!(
            found,
            Some((merged_from_source, source_revision.revision_number()))
        );
    }))
    .await;
}

/// Told that no merge in the repository joins the sides above the base, a conflict whose every
/// side is in the repository stands without a walk, and a conflict below a link, whose sides are
/// in the linked repository, does not: the base search read none of that repository's history.
#[tokio::test]
async fn only_a_conflict_in_the_repository_the_base_search_read_stands_unwalked() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let linked = Arc::new(
            repository
                .to_link_context(lore_revision::lore::RepositoryId::from([7; 16]))
                .await,
        );
        let state = State::new();
        let in_repository = change_at(&repository, &state, ROOT_NODE, "a.txt");
        let below_link = change_at(&linked, &state, ROOT_NODE, "lib/a.txt");

        let stands = |change: &NodeChange, merges| {
            stands_unwalked(&(change.clone(), change.clone()), repository.id, merges)
        };

        assert!(stands(&in_repository, MergesAcross::NoneAboveBase));
        assert!(
            !stands(&in_repository, MergesAcross::Unknown),
            "Nothing is proven of the merges"
        );
        assert!(
            !stands(&below_link, MergesAcross::NoneAboveBase),
            "The linked repository's history may hold a merge"
        );
    }))
    .await;
}

/// Two clones of one branch each commit `shared.txt` on the same revision, which numbers both
/// commits alike, and the remote side merges one of them. That one counts as merged, and the other,
/// which the merged history does not hold, does not.
///
/// The store refuses a commit that isn't on its branch's latest, so each commit is on a branch of
/// its own. The check reads only the branch of the merged revision.
#[tokio::test]
async fn a_change_numbered_as_the_merged_one_on_a_diverged_history_is_not_merged() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let branch = branch_id();

        let state = State::new();
        add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("base.txt"),
            "base.txt",
        )
        .await;
        let branch_point = commit(&repository, &state, Hash::default(), branch_id()).await;

        let merged_state = revision_state(&repository, branch_point).await;
        let in_merged = add(
            &merged_state,
            repository.clone(),
            ROOT_NODE,
            file("shared.txt"),
            "shared.txt",
        )
        .await;
        let merged = commit(&repository, &merged_state, branch_point, branch).await;

        let unmerged_state = revision_state(&repository, branch_point).await;
        add(
            &unmerged_state,
            repository.clone(),
            ROOT_NODE,
            file("mine.txt"),
            "mine.txt",
        )
        .await;
        let in_unmerged = add(
            &unmerged_state,
            repository.clone(),
            ROOT_NODE,
            file("shared.txt"),
            "shared.txt",
        )
        .await;
        let unmerged = commit(&repository, &unmerged_state, branch_point, branch_id()).await;

        let remote = revision_state(&repository, branch_point).await;
        add(
            &remote,
            repository.clone(),
            ROOT_NODE,
            file("remote.txt"),
            "remote.txt",
        )
        .await;
        let in_remote = add_staged(
            &remote,
            repository.clone(),
            ROOT_NODE,
            file("shared.txt"),
            "shared.txt",
            NodeFlags::StagedAdd | NodeFlags::StagedMerge,
        )
        .await;
        let remote = commit(&repository, &remote, branch_point, branch_id()).await;
        let remote = revision_state(&repository, remote).await;
        remote.set_parent_other(merged);
        let remote_latest = with_history(
            &repository,
            &remote,
            in_remote,
            (Hash::default(), INVALID_NODE),
            (merged, in_merged),
        )
        .await;

        let merged = revision_state(&repository, merged).await;
        let unmerged = revision_state(&repository, unmerged).await;
        assert_ne!(merged.revision(), unmerged.revision());
        assert_eq!(merged.revision_number(), unmerged.revision_number());

        let remote = revision_state(&repository, remote_latest).await;
        let histories = MergedHistories::default();
        for (side, node, expected) in [(&merged, in_merged, true), (&unmerged, in_unmerged, false)]
        {
            let is_merged = is_last_change_merged(
                change_at(&repository, side, node, "shared.txt"),
                branch,
                change_at(&repository, &remote, in_remote, "shared.txt"),
                branch,
                revision_state(&repository, branch_point).await,
                &no_deletions(&repository).await,
                &histories,
            )
            .await
            .expect("walking the histories");
            assert_eq!(is_merged, expected);
        }
    }))
    .await;
}

/// A merge holds itself, the revisions below it on both parents however the questions about them
/// are ordered, and no revision of a history that diverged below it.
#[tokio::test]
async fn a_merged_history_holds_the_revisions_of_both_parents_only() {
    let (immutable, mutable, execution) = test_store_create().await.expect("creating the stores");
    in_place(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory::repository(immutable, mutable);
        let commit_file = async |parent: Hash, name: &str| {
            let state = if parent.is_zero() {
                State::new()
            } else {
                revision_state(&repository, parent).await
            };
            add(&state, repository.clone(), ROOT_NODE, file(name), name).await;
            commit(&repository, &state, parent, branch_id()).await
        };

        let base = commit_file(Hash::default(), "base.txt").await;
        let first = commit_file(base, "first.txt").await;
        let second = commit_file(base, "second.txt").await;
        let diverged = commit_file(base, "diverged.txt").await;

        let state = revision_state(&repository, first).await;
        let node = add(
            &state,
            repository.clone(),
            ROOT_NODE,
            file("merge.txt"),
            "merge.txt",
        )
        .await;
        commit(&repository, &state, first, branch_id()).await;
        state.set_parent_other(second);
        let merge = with_history(
            &repository,
            &state,
            node,
            (first, INVALID_NODE),
            (second, INVALID_NODE),
        )
        .await;

        let histories = MergedHistories::default();
        for (revision, expected) in [
            (diverged, false),
            (merge, true),
            (second, true),
            (base, true),
            (first, true),
            (diverged, false),
        ] {
            let holds = histories
                .holds(&repository, merge, revision)
                .await
                .expect("walking the merged history");
            assert_eq!(holds, expected);
        }
    }))
    .await;
}
