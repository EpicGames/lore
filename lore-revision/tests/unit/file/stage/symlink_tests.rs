// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)]
use std::path::Path;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::fs::filesystem_provider::InstanceOperation;
use lore_revision::fs::os::OsFilesystem;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::stage::StageError;
use lore_revision::stage::StageOptions;
use lore_revision::util::path::RelativePath;

use crate::helper::TestRepository;
use crate::helper::test_commit_tree;
use crate::helper::test_repository_create;
use crate::helper::test_store_create;

async fn test_instance() -> (
    TestRepository,
    Arc<lore_revision::interface::ExecutionContext>,
) {
    let (immutable, mutable, execution) = test_store_create().await.expect("test stores");
    let instance = LORE_CONTEXT
        .scope(execution.clone(), async {
            test_repository_create(immutable, mutable, RepositoryId::from(uuid::Uuid::now_v7()))
                .await
        })
        .await;
    (instance, execution)
}

async fn stage_path(
    repository: Arc<RepositoryContext>,
    token: &RepositoryWriteToken,
    path: &Path,
) -> Result<lore_base::types::Hash, StageError> {
    lore_revision::file::stage::stage(
        repository,
        token,
        LoreArray::from_vec(vec![LoreString::from(path)]),
        StageOptions::default(),
    )
    .await
}

#[tokio::test]
async fn staging_a_link_records_the_link_target() {
    let (instance, execution) = test_instance().await;
    std::fs::create_dir(instance.path.join("Pool")).expect("create target directory");
    std::fs::write(
        instance.path.join("Pool").join("images"),
        b"different target contents",
    )
    .expect("write target");
    std::os::unix::fs::symlink("pool/images", instance.path.join("alias"))
        .expect("make a symbolic link");

    LORE_CONTEXT
        .scope(execution, async {
            let state = test_commit_tree(&instance, "Add a symbolic link").await;
            let alias = state
                .find_node_link(instance.repository.clone(), "alias")
                .await
                .expect("the staged link");
            let node: Node = state
                .node(instance.repository.clone(), alias.node)
                .await
                .expect("the staged link node");

            assert_eq!(node.size, b"Pool/images".len() as u64);
            assert_eq!(node.mode & 0x2000, 0x2000);
            assert_eq!(node.mode & 0x1000, 0, "no target-kind bit is stored");
            // The state format does not change for symbolic links: an older client reads a
            // link node as a small text file.
            assert_eq!(state.format(), 2);
            let target = lore_revision::immutable::read(
                instance.repository.clone(),
                node.address,
                None,
                lore_revision::immutable::read_options_from_repository(&instance.repository),
            )
            .await
            .expect("read the symbolic link target");
            assert_eq!(&target[..], b"Pool/images");

            std::fs::remove_file(instance.path.join("Pool").join("images"))
                .expect("remove the link target after staging");
            let operation = OsFilesystem::new(&instance.path).begin_operation();
            operation
                .write_node(
                    instance.repository.clone(),
                    &node,
                    &RelativePath::new().join("alias"),
                )
                .await
                .expect("check out the symbolic link");
            assert_eq!(
                std::fs::read_link(instance.path.join("alias")).expect("read the checked-out link"),
                Path::new("Pool/images")
            );
            assert!(
                std::fs::symlink_metadata(instance.path.join("alias"))
                    .expect("the link remains when its target is absent")
                    .file_type()
                    .is_symlink()
            );
        })
        .await;
}

#[tokio::test]
async fn staging_a_link_to_a_directory_records_the_link() {
    let (instance, execution) = test_instance().await;
    std::fs::create_dir(instance.path.join("target_dir")).expect("create target directory");
    std::os::unix::fs::symlink("target_dir", instance.path.join("alias"))
        .expect("make a symbolic link to a directory");

    LORE_CONTEXT
        .scope(execution, async {
            let state = test_commit_tree(&instance, "Add a directory symbolic link").await;
            let alias = state
                .find_node_link(instance.repository.clone(), "alias")
                .await
                .expect("the staged link");
            let node: Node = state
                .node(instance.repository.clone(), alias.node)
                .await
                .expect("the staged link node");

            assert_eq!(node.size, b"target_dir".len() as u64);
            // One mode bit marks the link: whether it is written as a directory or a file link
            // is decided from what its target resolves to when it is written.
            assert_eq!(node.mode & 0x2000, 0x2000);
            assert_eq!(node.mode & 0x1000, 0);
            assert_eq!(state.format(), 2);
            let target = lore_revision::immutable::read(
                instance.repository.clone(),
                node.address,
                None,
                lore_revision::immutable::read_options_from_repository(&instance.repository),
            )
            .await
            .expect("read the symbolic link target");
            assert_eq!(&target[..], b"target_dir");
        })
        .await;
}

#[tokio::test]
async fn staging_a_link_with_a_missing_target_records_a_broken_link() {
    let (instance, execution) = test_instance().await;
    let alias = instance.path.join("alias");
    std::os::unix::fs::symlink("missing", &alias).expect("make a dangling link");

    // Valid text that names no node is broken, not invalid: the link stages and commits, and
    // dangles until its target appears.
    let result = LORE_CONTEXT
        .scope(execution, async {
            stage_path(instance.repository.clone(), &instance.write_token, &alias).await
        })
        .await;

    assert!(result.is_ok(), "a broken link stages: {result:?}");
}

#[tokio::test]
async fn staging_a_link_that_leaves_the_repository_fails() {
    let (instance, execution) = test_instance().await;
    let outside = crate::helper::generate_tempdir();
    std::fs::write(outside.path().join("target"), b"outside")
        .expect("write target outside the repository");
    let alias = instance.path.join("alias");
    std::os::unix::fs::symlink(outside.path().join("target"), &alias)
        .expect("make a link outside the repository");

    let result = LORE_CONTEXT
        .scope(execution, async {
            stage_path(instance.repository.clone(), &instance.write_token, &alias).await
        })
        .await;

    assert!(result.is_err(), "a link outside the repository is refused");
}

#[tokio::test]
async fn staging_a_link_with_a_parent_dir_after_a_name_fails() {
    let (instance, execution) = test_instance().await;
    let nested = instance.path.join("a").join("b");
    std::fs::create_dir_all(&nested).expect("create nested target directory");
    std::os::unix::fs::symlink("../..", nested.join("up")).expect("make a link to repository root");
    std::os::unix::fs::symlink("up/..", nested.join("alias"))
        .expect("make a chained link with '..' after a name");

    let result = LORE_CONTEXT
        .scope(execution, async {
            stage_path(
                instance.repository.clone(),
                &instance.write_token,
                &nested.join("alias"),
            )
            .await
        })
        .await;

    assert!(
        result.is_err(),
        "text with '..' after a name is refused: no lexical pass can resolve it to the place the OS resolves it"
    );
}

#[tokio::test]
async fn staging_a_link_into_the_lore_directory_fails() {
    let (instance, execution) = test_instance().await;
    let target = instance.path.join(".lore").join("private");
    std::fs::write(&target, b"private").expect("write a target under .lore");
    let alias = instance.path.join("alias");
    std::os::unix::fs::symlink(target, &alias).expect("make a link into .lore");

    let result = LORE_CONTEXT
        .scope(execution, async {
            stage_path(instance.repository.clone(), &instance.write_token, &alias).await
        })
        .await;

    assert!(result.is_err(), "a link into .lore is refused");
}

/// Push validation accepts a revision whose symbolic links are valid or broken: valid text that
/// names no node is broken, not invalid.
#[tokio::test]
async fn push_validation_accepts_valid_and_broken_links() {
    let (instance, execution) = test_instance().await;
    LORE_CONTEXT
        .scope(execution, async {
            std::fs::write(instance.path.join("base.txt"), b"base").expect("write base file");
            let base = test_commit_tree(&instance, "Base").await;
            std::fs::write(instance.path.join("target.txt"), b"x").expect("write target");
            std::os::unix::fs::symlink("target.txt", instance.path.join("alias"))
                .expect("make a link");
            std::os::unix::fs::symlink("missing", instance.path.join("broken"))
                .expect("make a dangling link");
            let head = test_commit_tree(&instance, "Add links").await;
            lore_revision::diff::validate_symbolic_links_between(
                instance.repository.clone(),
                base,
                head,
            )
            .await
            .expect("valid and broken links pass push validation");
        })
        .await;
}
