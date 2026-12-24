// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_revision::filter::FilterStates;
use lore_revision::fs::filesystem_provider::InstanceReadOperation as _;
use lore_revision::stage::KnownChild;
use lore_revision::stage::StageOptions;
use lore_revision::stage::stage_node_from_metadata;
use lore_revision::state::NodeMapping;
use lore_revision::util::path::RelativePath;

mod content_tests;
mod deletion_tests;
mod directory_children_tests;
mod dirty_move_tests;
mod folded_pair_tests;
mod link_tests;
mod move_tests;
mod parent_restore_tests;
mod resolution_tests;
pub(crate) mod sweep_tests;
mod undelete_tests;
mod working_tree_tests;

/// Stages `name`, a child of the root held by node `found`, from the working tree.
pub(super) async fn stage_root_child(
    repository: &Arc<lore_revision::repository::RepositoryContext>,
    state: &Arc<lore_revision::state::State>,
    name: &str,
    found: lore_revision::node::NodeID,
    options: StageOptions,
) {
    let operation = repository
        .file_system()
        .begin_operation()
        .await
        .expect("a filesystem operation");
    let info = operation
        .file_info(&RelativePath::new().join(name))
        .await
        .expect("the file information");
    stage_node_from_metadata(
        &operation,
        NodeMapping::root(repository.clone(), state.clone()),
        name.to_string(),
        info,
        options,
        Arc::default(),
        None,
        KnownChild::Resolved(Some(found)),
        FilterStates::ROOT,
    )
    .await
    .expect("the stage");
    operation.finalize().await.expect("the operation finishes");
}

/// Stages each of `paths` below the working tree without `--scan`, as `lore stage <path>...` does;
/// the empty path stages the whole working tree.
async fn staged_as_marked(instance: &crate::helper::TestRepository, paths: &[&str]) {
    staged_with(instance, paths, StageOptions::default()).await;
}

/// Stages `paths` by name with `options`.
async fn staged_with(
    instance: &crate::helper::TestRepository,
    paths: &[&str],
    options: StageOptions,
) {
    lore_revision::file::stage::stage(
        instance.repository.clone(),
        &instance.write_token,
        lore_revision::interface::LoreArray::from_vec(
            paths
                .iter()
                .map(|path| lore_revision::interface::LoreString::from(&instance.path.join(path)))
                .collect(),
        ),
        options,
    )
    .await
    .expect("the stage");
}
