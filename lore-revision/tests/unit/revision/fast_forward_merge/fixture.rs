// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use lore_base::types::Hash;
use lore_revision::commit::merge_tree_changes;
use lore_revision::revision::diff3_collect;

use crate::revision::instance::Instance;
use crate::revision::instance::revision_state;

/// Merges `source` into `target`, both made on `base`, as the server's fast-forward merge does,
/// leaving out the changes at `dropped`, and answers the stored revision.
pub(in crate::revision) async fn fast_forward_merge(
    instance: &Instance,
    base: Hash,
    source: Hash,
    target: Hash,
    dropped: &[&str],
) -> Hash {
    let repository = instance.repository.clone();
    let mut diff = diff3_collect(repository.clone(), base, source, target, None, true)
        .await
        .expect("Failed to diff the revisions");
    assert!(diff.conflicts.is_empty(), "{:?}", diff.conflicts);
    diff.changes
        .retain(|change| !dropped.contains(&change.path().as_str()));
    let merged = revision_state(instance, target).await;
    merge_tree_changes(
        repository.clone(),
        merged.clone(),
        &revision_state(instance, source).await,
        &mut diff.changes,
    )
    .await
    .expect("Failed to merge the changes");
    merged
        .serialize(repository, &instance.write_token)
        .await
        .expect("Failed to store the merged revision")
}
