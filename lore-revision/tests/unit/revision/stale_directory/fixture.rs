// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::change::FileAction;
use lore_revision::change::NodeChange;
use lore_revision::commit::merge_tree_changes;
use lore_revision::filter::FilterMode;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::revision::diff3_collect;
use lore_revision::stage::stage_single_node;
use lore_revision::state::apply_tree_changes;
use lore_revision::state::diff_collect;
use lore_revision::util::path::RelativePath;

use crate::revision::instance::Edit;
use crate::revision::instance::Instance;
use crate::revision::instance::commit_edits;
use crate::revision::instance::create_branch;
use crate::revision::instance::current;
use crate::revision::instance::node_at;
use crate::revision::instance::revision_state;
use crate::revision::instance::switch_to;

/// The files every fixture starts from, each holding its own path.
pub(in crate::revision) const TREE: [&str; 2] = ["Dir/a.txt", "Top.txt"];

/// The revisions of a fixture: `stale`, a merge that adds `Dir/x.txt` stored as it was staged, holds
/// `Dir` staged with the address of `Dir` in its first parent, and `deleted`, a committed merge onto
/// `stale` of the delete of `Dir/x.txt`, holds that address clean.
pub(in crate::revision) struct Revisions {
    pub(in crate::revision) stale: Hash,
    pub(in crate::revision) deleted: Hash,
}

/// Stages `changes`, which carry `source`'s content, onto the tree of `target`, and answers the
/// stored revision: the merged tree committed as a client merge commits it where `commit`, and
/// stored as staged where not, with `Dir` staged at the address it holds in `target`.
pub(in crate::revision) async fn store_merge(
    instance: &Instance,
    mut changes: Vec<NodeChange>,
    source: Hash,
    target: Hash,
    commit: bool,
) -> Hash {
    let repository = instance.repository.clone();
    let merged = revision_state(instance, target).await;
    let source = revision_state(instance, source).await;
    if commit {
        merge_tree_changes(repository.clone(), merged.clone(), &source, &mut changes)
            .await
            .expect("Failed to merge the changes");
    } else {
        merged.set_parent_self(target);
        merged.set_parent_other(source.revision());
        merged.set_revision_number(merged.revision_number() + 1);
        apply_tree_changes(repository.clone(), merged.clone(), &source, &mut changes)
            .await
            .expect("Failed to stage the merged changes");
        let directory = node_at(instance, target, "Dir").await;
        stage_single_node(
            repository.clone(),
            merged.clone(),
            RelativePath::new_from_clean_parts("Dir", ""),
            Node {
                flags: NodeFlags::StagedMerge.bits(),
                address: directory.address,
                mode: directory.mode,
                ..Default::default()
            },
            Arc::default(),
            None,
            FilterMode::empty(),
        )
        .await
        .expect("Failed to stage the directory");
    }
    merged
        .serialize(repository, &instance.write_token)
        .await
        .expect("Failed to store the merged revision")
}

/// The changes of the 3-way diff of `source` and `target` from `base`, which has no conflicts.
pub(in crate::revision) async fn merged_changes(
    instance: &Instance,
    base: Hash,
    source: Hash,
    target: Hash,
) -> Vec<NodeChange> {
    let diff = diff3_collect(
        instance.repository.clone(),
        base,
        source,
        target,
        None,
        true,
    )
    .await
    .expect("Failed to diff the revisions");
    assert!(diff.conflicts.is_empty(), "{:?}", diff.conflicts);
    diff.changes
}

/// The changes of the 2-way diff from `from` to `to`.
pub(in crate::revision) async fn changes_between(
    instance: &Instance,
    from: Hash,
    to: Hash,
) -> Vec<NodeChange> {
    diff_collect(
        instance.repository.clone(),
        revision_state(instance, from).await,
        instance.repository.clone(),
        revision_state(instance, to).await,
        None,
        FilterMode::Full,
    )
    .await
    .expect("Failed to diff the revisions")
}

/// Stores the fixture's [`Revisions`], `stale` as the latest of the main branch, and leaves the
/// instance there.
pub(in crate::revision) async fn revisions(instance: &Instance) -> Revisions {
    let base = current(instance).await;
    create_branch(instance, "feature").await;
    let added = commit_edits(instance, &[Edit::Write("Dir/x.txt", "x")], "Add").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let target = commit_edits(instance, &[Edit::Write("Top.txt", "top")], "Top").await;
    let changes = merged_changes(instance, base, added, target).await;
    let stale = store_merge(instance, changes, added, target, false).await;
    branch::store_latest(
        instance.repository.clone(),
        instance.main,
        target,
        stale,
        BranchLatestStatus::Convergent,
    )
    .await
    .expect("Failed to move the branch");
    switch_to(instance, "feature").await;
    let removed = commit_edits(instance, &[Edit::Delete("Dir/x.txt")], "Delete").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let changes = changes_between(instance, added, removed).await;
    let deleted = store_merge(instance, changes, removed, stale, true).await;

    let address = node_at(instance, target, "Dir").await.address;
    let (stale_directory, deleted_directory) = (
        node_at(instance, stale, "Dir").await,
        node_at(instance, deleted, "Dir").await,
    );
    assert_eq!(
        (stale_directory.address, stale_directory.is_staged()),
        (address, true)
    );
    assert_eq!(
        (deleted_directory.address, deleted_directory.is_staged()),
        (address, false)
    );
    Revisions { stale, deleted }
}

/// Each change by its action and the path it stands at.
pub(in crate::revision) fn actions(changes: &[NodeChange]) -> Vec<(FileAction, String)> {
    changes
        .iter()
        .map(|change| (change.action, change.path().to_string()))
        .collect()
}
