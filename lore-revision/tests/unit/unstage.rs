// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
#![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::runtime::runtime;
use lore_base::types::Context;
use lore_revision::branch;
use lore_revision::commit;
use lore_revision::commit::CommitOptions;
use lore_revision::file;
use lore_revision::file::unstage;
use lore_revision::file::unstage::UnstageOptions;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeExtFlags;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository;
use lore_revision::repository::RepositoryContext;
use lore_revision::stage::StageOptions;
use lore_revision::state;
use lore_revision::state::Ext;
use lore_revision::state::Mark;

use crate::helper::*;

fn create_file(path: &Path) -> File {
    let mut file = File::options()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(path)
        .unwrap_or_else(|_| panic!("Failed to create test file at {}", path.display()));

    file.write_all(&[0, 1, 2, 3, 4])
        .unwrap_or_else(|_| panic!("Failed to write test file at {}", path.display()));

    file
}

#[tokio::test]
async fn unstage_all() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    let repository_id = RepositoryId::from(uuid::Uuid::now_v7());

    #[allow(clippy::disallowed_methods)]
    runtime()
        .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
            let tempdir = generate_tempdir();
            let path = tempdir.to_path_buf();
            std::fs::create_dir_all(path.as_path()).expect("Create directory failed");

            let default_branch_id = Context::from(uuid::Uuid::now_v7());
            let write_token = repository::RepositoryWriteToken::acquire(path.as_path()).await;
            let created_repo = repository::create_local(
                path.as_path(),
                &write_token,
                repository_id,
                default_branch_id,
                branch::DEFAULT_DEFAULT_NAME.to_string(),
                repository::RepositoryConfig::default(),
                false,
            )
            .await
            .expect("Failed to create repository");

            let repository = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(
                        immutable_store.clone(),
                        mutable_store.clone(),
                    )
                    .with_path(&path)
                    .with_id(repository_id)
                    .with_instance_id(created_repo.instance_id),
                )
                .with_write_token(write_token.share()),
            );

            lore_revision::instance::store_current_anchor_branch(&repository, default_branch_id)
                .await
                .expect("Failed to store anchor branch");

            // Create initial test directories
            // - dir_deleted
            // - dir_modified
            std::fs::create_dir(path.join("dir_deleted").as_path())
                .expect("Create dir_deleted failed");
            std::fs::create_dir(path.join("dir_modified").as_path())
                .expect("Create dir_modified failed");

            let file_modified_path = path.join("dir_modified/file_modified.txt");

            // Create initial test files
            // - dir_deleted/file_deleted.txt
            // - dir_modified/file_modified.txt
            let _ = create_file(path.join("dir_deleted/file_deleted.txt").as_path());
            let mut file_modified = create_file(file_modified_path.as_path());

            // Stage current state
            let _signature = file::stage::stage(
                repository.clone(),
                &write_token,
                LoreArray::from_vec(vec![LoreString::from(&path)]),
                StageOptions {
                    scan: true,
                    ..StageOptions::default()
                },
            )
            .await
            .expect("Failed to stage repository");

            // Commit the initial revision
            let options = CommitOptions {
                message: String::new(),
                link_messages: std::collections::HashMap::new(),
                link: None,
                layer_messages: std::collections::HashMap::new(),
                layer: None,
            };
            let _signature = commit::commit_boxed(repository.clone(), &write_token, options)
                .await
                .expect("Failed to commit revision");

            // Create a new directory
            // - dir_added
            std::fs::create_dir(path.join("dir_added").as_path()).expect("Create dir_added failed");

            // Create a new file
            // - dir_added/file_added.txt
            let _ = create_file(path.join("dir_added/file_added.txt").as_path());

            // Delete a directory
            // - dir_deleted
            std::fs::remove_dir_all(path.join("dir_deleted"))
                .expect("Failed to delete dir_deleted directory");

            // Modify a file
            // - dir_modified/file_modified.txt
            file_modified
                .write_all(&[5, 6, 7, 8, 9])
                .expect("Failed to modify file_modified.txt");

            // Stage the other stages
            let _signature = file::stage::stage(
                repository.clone(),
                &write_token,
                LoreArray::from_vec(vec![LoreString::from(&path)]),
                StageOptions {
                    scan: true,
                    ..StageOptions::default()
                },
            )
            .await
            .expect("Failed to stage repository");

            let repository_context = Arc::new(
                RepositoryContext::new(
                    default_repository_creation_args(
                        immutable_store.clone(),
                        mutable_store.clone(),
                    )
                    .with_path(path.as_path())
                    .with_id(repository_id)
                    .with_instance_id(created_repo.instance_id),
                )
                .with_write_token(write_token.share()),
            );

            unstage::unstage(
                repository_context.clone(),
                &write_token,
                LoreArray::from_vec(vec![LoreString::from(&path)]),
                UnstageOptions::default(),
            )
            .await
            .expect("Failed to unstage repository");

            let (current_revision, _current_branch) =
                lore_revision::instance::load_current_anchor_boxed(&repository_context)
                    .await
                    .expect("Failed to load current anchor");

            let staged_revision =
                lore_revision::instance::load_staged_revision(&repository_context)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(current_revision);

            let state_current =
                state::State::deserialize(repository_context.clone(), current_revision)
                    .await
                    .expect("Failed to deserialize current state");

            let state_staged =
                state::State::deserialize(repository_context.clone(), staged_revision)
                    .await
                    .expect("Failed to deserialize staged state");

            let changes = state::diff_collect(
                repository_context.clone(),
                state_current.clone(),
                repository_context.clone(),
                state_staged.clone(),
                None, /* No subpath */
                lore_revision::filter::FilterMode::Full,
            )
            .await
            .expect("Failed to diff staged and current states");

            for change in changes.iter() {
                println!(
                    "{}: {} {:?}",
                    change.action.as_string_short(),
                    change.path(),
                    change.flags
                );
            }

            for change in changes.iter() {
                assert!(!change.flags.is_stage());
            }

            // Modify single file
            file_modified
                .write_all(&[10, 11, 12, 13, 14])
                .expect("Failed to modify file_modified.txt");

            // Stage the modified file
            let _signature = file::stage::stage(
                repository.clone(),
                &write_token,
                LoreArray::from_vec(vec![LoreString::from(&file_modified_path)]),
                StageOptions {
                    scan: true,
                    ..StageOptions::default()
                },
            )
            .await
            .expect("Failed to stage repository");

            // Unstage single file
            unstage::unstage(
                repository_context.clone(),
                &write_token,
                LoreArray::from_vec(vec![LoreString::from(file_modified_path.as_path())]),
                UnstageOptions::default(),
            )
            .await
            .expect("Failed to unstage modified file");

            let staged_anchor_exists = std::fs::exists(path.join(".urc/staged").as_path())
                .expect("Failed to check whether staged anchor exists");

            assert!(!staged_anchor_exists);
        }))
        .await
        .expect("Test task failed");
}

/// Unstaging a staged modification of a file puts the current revision's size and mode back
/// into its node, while another file stays staged.
#[tokio::test]
async fn unstage_restores_a_modified_files_size_and_mode() {
    let (immutable_store, mutable_store, execution) =
        test_store_create().await.expect("Failed to create stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let instance = test_repository_create(
                immutable_store,
                mutable_store,
                RepositoryId::from(uuid::Uuid::now_v7()),
            )
            .await;
            test_file_write(&instance.path.join("a.txt"), b"short");
            test_file_write(&instance.path.join("b.txt"), b"other");
            let committed = test_commit_tree(&instance, "First").await;
            let repository = instance.repository.clone();
            let committed_a = committed
                .find_node_link(repository.clone(), "a.txt")
                .await
                .expect("a.txt");
            let committed_a = committed
                .node(repository.clone(), committed_a.node)
                .await
                .expect("a.txt");
            test_file_write(&instance.path.join("a.txt"), b"a longer content");
            test_file_write(&instance.path.join("b.txt"), b"other content");
            file::stage::stage(
                repository.clone(),
                &instance.write_token,
                LoreArray::from_vec(vec![LoreString::from(&instance.path)]),
                StageOptions {
                    scan: true,
                    ..StageOptions::default()
                },
            )
            .await
            .expect("Failed to stage the changes");

            unstage::unstage(
                repository.clone(),
                &instance.write_token,
                LoreArray::from_vec(vec![LoreString::from(
                    instance.path.join("a.txt").as_path(),
                )]),
                UnstageOptions::default(),
            )
            .await
            .expect("Failed to unstage a.txt");

            let staged = lore_revision::instance::load_staged_revision(&repository)
                .await
                .expect("Failed to load the staged revision")
                .expect("b.txt keeps a staged revision");
            let staged = state::State::deserialize(repository.clone(), staged)
                .await
                .expect("Failed to deserialize the staged state");
            let link = staged
                .find_node_link(repository.clone(), "a.txt")
                .await
                .expect("a.txt");
            let a = staged
                .node(repository.clone(), link.node)
                .await
                .expect("a.txt");
            assert!(!a.is_staged(), "a.txt is unstaged, flags {:#x}", a.flags);
            assert_eq!(
                (a.size, a.mode),
                (committed_a.size, committed_a.mode),
                "a.txt takes the current revision's size and mode back"
            );
        })
        .await;
}

/// Unstaging a staged file a directory-only view rule names unstages it: the view is asked
/// about the path as the file the tree holds there. The ignore file leaves out no staged node.
#[tokio::test]
async fn unstaging_a_file_a_directory_only_view_rule_names_unstages_it() {
    in_execution(async {
        let (repository, tempdir) =
            committed_repository("", &["src/Intermediate".to_string()]).await;
        let root = tempdir.to_path_buf();
        test_file_write(root.join("src/Intermediate").as_path(), b"modified");
        stage_paths(&repository, &root, &["src/Intermediate"], false, false).await;
        assert!(
            next_node(&repository, "src/Intermediate").await.is_staged(),
            "the stage of src/Intermediate staged nothing"
        );
        test_file_write(
            root.join(repository::DOT_LORE)
                .join(repository::VIEW_FILTER)
                .as_path(),
            b"Intermediate/\n",
        );
        let viewed = Arc::new(
            repository
                .to_filter_context(repository::load_filter(&root).expect("Load filter failed")),
        );
        unstage::unstage(
            viewed.clone(),
            viewed
                .try_write_token()
                .expect("The repository was opened for writing"),
            path_arguments(&root, &["src/Intermediate"]),
            UnstageOptions::default(),
        )
        .await
        .expect("Unstage failed");
        assert!(
            !next_node(&viewed, "src/Intermediate").await.is_staged(),
            "unstage left src/Intermediate staged"
        );
    })
    .await;
}

/// Unstages `name` below `root`, and answers the nodes of that name the next commit's tree
/// holds below its root.
async fn unstage_and_list(
    repository: &Arc<RepositoryContext>,
    root: &Path,
    name: &str,
) -> Vec<lore_revision::node::Node> {
    unstage::unstage(
        repository.clone(),
        repository
            .try_write_token()
            .expect("The repository was opened for writing"),
        path_arguments(root, &[name]),
        UnstageOptions::default(),
    )
    .await
    .expect("Unstage failed");

    let tree = next_tree(repository).await;
    let mut nodes = Vec::new();
    for id in children_named(repository, &tree, ROOT_NODE, name).await {
        nodes.push(
            tree.node(repository.clone(), id)
                .await
                .expect("Failed to read a node"),
        );
    }
    nodes
}

/// Unstaging a path a directory-to-file change holds discards the file staged for add, and
/// leaves the directory it replaced as a dirty delete.
#[tokio::test]
async fn unstaging_a_staged_type_change_discards_the_added_file() {
    in_execution(async {
        let (repository, tempdir) = committed_repository("", &["shared/a.txt".to_string()]).await;
        let root = tempdir.to_path_buf();
        std::fs::remove_dir_all(root.join("shared")).expect("Failed to delete directory");
        test_file_write(root.join("shared").as_path(), b"file");
        stage_paths(&repository, &root, &["shared"], true, false).await;

        let nodes = unstage_and_list(&repository, &root, "shared").await;
        assert_eq!(nodes.len(), 1, "{nodes:?}");
        assert!(nodes[0].is_directory(), "{nodes:?}");
        assert!(nodes[0].is_dirty_delete(), "{nodes:?}");
    })
    .await;
}

/// Unstaging a path a file-to-directory change holds discards the directory staged for add
/// with its subtree, and leaves the file it replaced as a dirty delete.
#[tokio::test]
async fn unstaging_a_staged_type_change_discards_the_added_directory() {
    in_execution(async {
        let (repository, tempdir) = committed_repository("", &["entry".to_string()]).await;
        let root = tempdir.to_path_buf();
        std::fs::remove_file(root.join("entry")).expect("Failed to delete file");
        std::fs::create_dir(root.join("entry")).expect("Failed to create directory");
        test_file_write(root.join("entry/inner.txt").as_path(), b"inner");
        stage_paths(&repository, &root, &["entry"], true, false).await;

        let staged = next_tree(&repository).await;
        let added = staged
            .find_node_link(repository.clone(), "entry")
            .await
            .expect("No node at entry")
            .node;
        let added_child = staged
            .find_node_link(repository.clone(), "entry/inner.txt")
            .await
            .expect("No node at entry/inner.txt")
            .node;

        let nodes = unstage_and_list(&repository, &root, "entry").await;
        assert_eq!(nodes.len(), 1, "{nodes:?}");
        assert!(nodes[0].is_file(), "{nodes:?}");
        assert!(nodes[0].is_dirty_delete(), "{nodes:?}");

        let tree = next_tree(&repository).await;
        for id in [added, added_child] {
            let node = tree
                .node(repository.clone(), id)
                .await
                .expect("Failed to read a node");
            assert!(node.is_discarded(), "{id}: {node:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn unstaging_a_move_leaves_it_out_of_a_commit_with_another_staged_change() {
    in_execution(async {
        let (repository, tempdir) =
            committed_repository("", &["old.txt".to_string(), "b.txt".to_string()]).await;
        let root = tempdir.to_path_buf();
        let base = next_tree(&repository).await;
        let base_b = base
            .find_node_link(repository.clone(), "b.txt")
            .await
            .expect("b.txt")
            .node;
        let base_b = base.node(repository.clone(), base_b).await.expect("b.txt");

        std::fs::rename(root.join("old.txt"), root.join("renamed.txt")).expect("Rename old.txt");
        let token = repository
            .try_write_token()
            .expect("The repository was opened for writing");
        file::stage::stage_move(
            repository.clone(),
            token,
            root.join("old.txt").to_string_lossy().into_owned(),
            root.join("renamed.txt").to_string_lossy().into_owned(),
            StageOptions::default(),
        )
        .await
        .expect("Stage the move");

        test_file_write(root.join("b.txt").as_path(), b"modified");
        stage_paths(&repository, &root, &["b.txt"], true, false).await;
        unstage::unstage(
            repository.clone(),
            token,
            path_arguments(&root, &["renamed.txt"]),
            UnstageOptions::default(),
        )
        .await
        .expect("Unstage the move");

        assert!(next_node(&repository, "b.txt").await.is_staged_modify());
        let moved = next_node(&repository, "renamed.txt").await;
        assert!(!moved.is_staged());
        assert!(moved.is_dirty_move());

        commit::commit_boxed(
            repository.clone(),
            token,
            CommitOptions::new("Only b".to_string()),
        )
        .await
        .expect("Commit the staged change");
        let (revision, _) = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("Load current anchor");
        let committed = state::State::deserialize(repository.clone(), revision)
            .await
            .expect("Load committed state");
        assert!(holds(&repository, &committed, "old.txt").await);
        assert!(!holds(&repository, &committed, "renamed.txt").await);
        let (_, staged, _) = state::State::deserialize_current_and_staged(repository.clone())
            .await
            .expect("Load staged state");
        let staged = staged.expect("The working tree move remains tracked");
        let moved = staged
            .find_node_link(repository.clone(), "renamed.txt")
            .await
            .expect("renamed.txt")
            .node;
        let moved = staged
            .node(repository.clone(), moved)
            .await
            .expect("renamed.txt");
        assert!(moved.is_dirty_move());
        assert!(!moved.is_staged());
        assert!(root.join("renamed.txt").exists());
        let committed_b = committed
            .find_node_link(repository.clone(), "b.txt")
            .await
            .expect("b.txt")
            .node;
        let committed_b = committed
            .node(repository.clone(), committed_b)
            .await
            .expect("b.txt");
        assert_ne!(base_b.address.hash, committed_b.address.hash);
    })
    .await;
}

/// Leaves in the staged tree what an unstage of the folder `Mnt`, holding the link add `Mnt/A`,
/// left before it discarded the link: `Mnt` marked dirty as added, holding the link with no change
/// flag and its row in the link registry, beside a staged edit of `README.txt`.
async fn link_left_registered(repository: &Arc<RepositoryContext>, root: &Path) {
    test_file_write(root.join("README.txt").as_path(), b"edited");
    stage_paths(repository, root, &["README.txt"], false, false).await;
    std::fs::create_dir_all(root.join("Mnt/A")).expect("Failed to create the mount");
    let tree = next_tree(repository).await;
    let folder = tree
        .node_add(
            repository.clone(),
            ROOT_NODE,
            in_memory::directory("Mnt"),
            "Mnt",
        )
        .await
        .expect("Failed to add the folder");
    tree.node_mark(
        repository,
        folder,
        Mark::dirty(NodeFlags::DirtyAdd, Ext::Set(NodeExtFlags::NoFlags), true),
    )
    .await
    .expect("Failed to mark the folder");
    let signature = tree
        .serialize(
            repository.clone(),
            repository
                .try_write_token()
                .expect("The repository was opened for writing"),
        )
        .await
        .expect("Failed to store the staged tree");
    lore_revision::instance::store_staged_anchor(repository, signature)
        .await
        .expect("Failed to store the staged anchor");
    let linked_id = RepositoryId::from(uuid::Uuid::now_v7());
    let (pin, _) = linked_tree(repository, linked_id, &[("x", in_memory::directory("x"))]).await;
    mount_at(repository, "Mnt/A", linked_id, pin, ROOT_NODE, false).await;
}

/// A commit refuses a link the link registry keeps with nothing staged, and a forced unstage of its
/// mount drops the link and the folder holding it, so the commit then takes the edit alone.
#[tokio::test]
async fn a_forced_unstage_drops_a_registered_link_the_commit_refuses() {
    in_execution(async {
        let (repository, tempdir) = committed_repository("", &["README.txt".to_string()]).await;
        let root = tempdir.to_path_buf();
        link_left_registered(&repository, &root).await;
        let token = repository
            .try_write_token()
            .expect("The repository was opened for writing");

        let refused = commit::commit_boxed(
            repository.clone(),
            token,
            CommitOptions::new("Edit".to_string()),
        )
        .await
        .expect_err("The registry keeps a link the commit leaves out");
        assert!(refused.is_invalid_arguments(), "{refused:?}");

        LORE_CONTEXT
            .scope(
                forced_execution(),
                unstage::unstage(
                    repository.clone(),
                    token,
                    path_arguments(&root, &["Mnt/A"]),
                    UnstageOptions::default(),
                ),
            )
            .await
            .expect("Forced unstage failed");
        commit::commit_boxed(
            repository.clone(),
            token,
            CommitOptions::new("Edit".to_string()),
        )
        .await
        .expect("Commit the edit");

        let (revision, _) = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("Load current anchor");
        let committed = state::State::deserialize(repository.clone(), revision)
            .await
            .expect("Load committed state");
        assert!(
            committed
                .link_list(repository.clone())
                .await
                .expect("List the committed links")
                .is_empty()
        );
        assert!(!holds(&repository, &committed, "Mnt").await);
        assert!(holds(&repository, &committed, "README.txt").await);
        assert!(!root.join("Mnt").exists());
    })
    .await;
}

/// What the unstage of [`staged_link_add_and_edit`] leaves: whether the staged tree holds the link
/// add at `Mnt` staged, whether it holds the edit of `b.txt` staged, and whether the working tree
/// holds the folder the link pins at the mount.
#[derive(Debug, PartialEq)]
struct LinkUnstageLeaves {
    link_staged: bool,
    edit_staged: bool,
    mount_holds: bool,
}

/// What the instance at `root` holds of [`LinkUnstageLeaves`].
async fn link_unstage_leaves(
    repository: &Arc<RepositoryContext>,
    root: &Path,
) -> LinkUnstageLeaves {
    let tree = next_tree(repository).await;
    let staged = async |path: &str| match tree.find_node_link(repository.clone(), path).await {
        Ok(link) => tree
            .node(repository.clone(), link.node)
            .await
            .is_ok_and(|node| node.is_staged()),
        Err(_) => false,
    };
    LinkUnstageLeaves {
        link_staged: staged("Mnt").await,
        edit_staged: staged("b.txt").await,
        mount_holds: root.join("Mnt/x").exists(),
    }
}

/// An instance whose staged tree holds the add of a link at `Mnt`, pinning a revision that holds
/// the folder `x`, which the working tree holds at the mount, and a staged edit of `b.txt`.
async fn staged_link_add_and_edit() -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir) =
        committed_repository("", &["README.txt".to_string(), "b.txt".to_string()]).await;
    let root = tempdir.to_path_buf();
    test_file_write(root.join("b.txt").as_path(), b"edited");
    stage_paths(&repository, &root, &["b.txt"], false, false).await;
    let linked_id = RepositoryId::from(uuid::Uuid::now_v7());
    let (pin, _) = linked_tree(&repository, linked_id, &[("x", in_memory::directory("x"))]).await;
    mount_at(&repository, "Mnt", linked_id, pin, ROOT_NODE, true).await;
    std::fs::create_dir_all(root.join("Mnt/x")).expect("Failed to create the mount's folder");
    (repository, tempdir)
}

/// Unstages the link add at `Mnt` and then the edit of `b.txt` from the instance at `root`.
async fn unstage_link_add_and_edit(
    repository: &Arc<RepositoryContext>,
    root: &Path,
) -> Result<(), unstage::UnstageError> {
    let token = repository
        .try_write_token()
        .expect("The repository was opened for writing");
    unstage::unstage(
        repository.clone(),
        token,
        path_arguments(root, &["Mnt", "b.txt"]),
        UnstageOptions::default(),
    )
    .await
}

/// Once an unstage puts a staged link change back at its mount, it takes no cancel until it has
/// stored what it leaves staged: stopped at each of its checks in turn, it either leaves the link
/// add, the edit and the mount's folder as they were, or, stopped past the start of that stretch,
/// goes on to unstage both and take the folder away. It never leaves the mount reset with the link
/// add still staged.
#[tokio::test]
async fn an_unstage_stopped_once_it_put_a_link_change_back_goes_on_to_store_what_it_leaves() {
    in_execution(async {
        let before = LinkUnstageLeaves {
            link_staged: true,
            edit_staged: true,
            mount_holds: true,
        };
        let done = LinkUnstageLeaves {
            link_staged: false,
            edit_staged: false,
            mount_holds: false,
        };
        let stops = crate::staging_stops::stop_at_each_check(
            staged_link_add_and_edit,
            async |(repository, tempdir): &(Arc<RepositoryContext>, TempDir)| {
                unstage_link_add_and_edit(repository, tempdir.path())
                    .await
                    .map_err(|err| err.is_cancelled())
            },
            async |(repository, tempdir): &(Arc<RepositoryContext>, TempDir)| {
                link_unstage_leaves(repository, tempdir.path()).await
            },
            &[before],
            done,
        )
        .await;
        assert!(
            stops.iter().any(|stop| stop.went_on),
            "No stop fell past the start of the stretch"
        );
    })
    .await;
}

/// The directories of the add of `new`, `new` included, each holding a file.
const ADDED_DIRECTORIES: [&str; 5] = ["new", "new/a", "new/b", "new/b/c", "new/d"];

/// An instance whose staged tree holds the add of the directory `new`, with the directories of
/// [`ADDED_DIRECTORIES`] and a file in each.
async fn staged_directory_add() -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir) = committed_repository("", &["README.txt".to_string()]).await;
    let root = tempdir.to_path_buf();
    for directory in ADDED_DIRECTORIES {
        std::fs::create_dir_all(root.join(directory)).expect("Failed to create a directory");
        test_file_write(root.join(directory).join("file.txt").as_path(), b"added");
    }
    stage_paths(&repository, &root, &["new"], true, false).await;
    (repository, tempdir)
}

/// Whether the staged tree of `repository` holds the add of `new`, and the add of the file of its
/// deepest directory, staged.
async fn directory_add_staged(repository: &Arc<RepositoryContext>) -> (bool, bool) {
    (
        next_node(repository, "new").await.is_staged(),
        next_node(repository, "new/b/c/file.txt").await.is_staged(),
    )
}

/// An unstage of a staged directory add stops at one check before each directory of the add, and
/// a stop leaves the add staged, the files below it included. Run to its end, it leaves the add
/// unstaged.
#[tokio::test]
async fn an_unstage_of_a_staged_directory_add_stops_before_each_directory_of_the_add() {
    in_execution(async {
        let stops = crate::staging_stops::stop_at_each_check(
            staged_directory_add,
            async |(repository, tempdir): &(Arc<RepositoryContext>, TempDir)| {
                unstage::unstage(
                    repository.clone(),
                    repository
                        .try_write_token()
                        .expect("The repository was opened for writing"),
                    path_arguments(tempdir.path(), &["new"]),
                    UnstageOptions::default(),
                )
                .await
                .map_err(|err| err.is_cancelled())
            },
            async |(repository, _): &(Arc<RepositoryContext>, TempDir)| {
                directory_add_staged(repository).await
            },
            &[(true, true)],
            (false, false),
        )
        .await;
        let mut stops_by_site = BTreeMap::<String, usize>::new();
        for stop in stops.iter().filter(|stop| {
            !stop.went_on
                && stop
                    .site
                    .file()
                    .replace('\\', "/")
                    .ends_with("src/file/unstage.rs")
        }) {
            *stops_by_site.entry(stop.site.to_string()).or_default() += 1;
        }
        assert!(
            stops_by_site
                .values()
                .any(|&count| count == ADDED_DIRECTORIES.len()),
            "The unstage stops at one check before each directory of the add: {stops:?}"
        );
    })
    .await;
}
