// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What a stage does with a tree holding a link mount and, beside it, another node whose name
//! differs from the mount's only in case: a tree no Lore client commits, which a clone writes to a
//! case-sensitive file system as two entries.

use std::path::Path;
use std::sync::Arc;

use lore_base::types::Hash;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreString;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::DOT_LORE;
use lore_revision::repository::DOT_LOREIGNORE;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::VIEW_FILTER;
use lore_revision::repository::load_filter;
use lore_revision::stage::StageCaseChange;
use lore_revision::stage::StageError;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;
use lore_storage::hash::hash_string;

use crate::dirty_move_fixture::committed;
use crate::dirty_move_fixture::dirtied;
use crate::dirty_move_fixture::folded_children;
use crate::dirty_move_fixture::node_id_at;
use crate::dirty_move_fixture::removed;
use crate::dirty_move_fixture::removed_directory;
use crate::dirty_move_fixture::staged_moved;
use crate::dirty_move_fixture::with_instance;
use crate::dirty_move_fixture::written;
use crate::helper::TestRepository;
use crate::helper::case_insensitive;
use crate::helper::linked_tree;
use crate::helper::mount_at;
use crate::helper::mount_intermediate_at;
use crate::helper::next_tree;
use crate::helper::store_as_staged;
use crate::helper::test_commit;
use crate::helper::test_file_write;

/// The link mount of the tree.
const MOUNT: &str = "vendor";
/// The other node of the mount's folded name.
const BESIDE: &str = "VENDOR";
/// The file of the linked repository the mount holds.
const LINKED_FILE: &str = "vendor/src/Intermediate";

/// The kind of the node beside the mount.
#[derive(Clone, Copy, Debug)]
enum Beside {
    File,
    Directory,
    Link,
}

/// Commits a link mounted at [`MOUNT`], then stores as staged a tree holding beside it a node of
/// `beside`'s kind named [`BESIDE`], found first by a lookup of the folded name, with what that
/// node holds written to disk beside the mount.
async fn tree_with_pair(instance: &TestRepository, beside: Beside) {
    committed(instance, &["other.txt"]).await;
    mount_intermediate_at(
        &instance.repository,
        MOUNT,
        RepositoryId::from(uuid::Uuid::now_v7()),
        true,
    )
    .await;
    written(instance, &[LINKED_FILE]);
    test_commit(instance, "Linked").await;

    let repository = &instance.repository;
    let name_hash = hash_string(BESIDE);
    match beside {
        Beside::Link => {
            let linked_id = RepositoryId::from(uuid::Uuid::now_v7());
            let file = Node {
                flags: NodeFlags::File.bits(),
                ..Default::default()
            };
            let (revision, _) = linked_tree(repository, linked_id, &[("src/Other", file)]).await;
            mount_at(repository, BESIDE, linked_id, revision, ROOT_NODE, false).await;
            written(instance, &["VENDOR/src/Other"]);
            return;
        }
        Beside::File => written(instance, &[BESIDE]),
        Beside::Directory => written(instance, &["VENDOR/kept.txt"]),
    }
    let tree = next_tree(repository).await;
    let node = match beside {
        Beside::File => Node {
            flags: NodeFlags::File.bits(),
            name_hash,
            size: BESIDE.len() as u64,
            ..Default::default()
        },
        _ => Node {
            name_hash,
            ..Default::default()
        },
    };
    let added = tree
        .node_add(repository.clone(), ROOT_NODE, node, BESIDE)
        .await
        .expect("adding the node beside the mount");
    if matches!(beside, Beside::Directory) {
        tree.node_add(
            repository.clone(),
            added,
            Node {
                flags: NodeFlags::File.bits(),
                name_hash: hash_string("kept.txt"),
                size: "VENDOR/kept.txt".len() as u64,
                ..Default::default()
            },
            "kept.txt",
        )
        .await
        .expect("adding the file of the directory");
    }
    store_as_staged(&instance.repository, &tree).await;
}

/// Makes the tree the next commit of `instance` takes its current revision and the latest of its
/// branch, with nothing staged, as a sync to a revision holding that tree leaves an instance.
async fn made_current(instance: &TestRepository) {
    let repository = &instance.repository;
    let tree = next_tree(repository).await;
    let (current, branch) = lore_revision::instance::load_current_anchor_boxed(repository)
        .await
        .expect("the current anchor");
    tree.set_parent_self(current);
    tree.set_revision_number(tree.revision_number() + 1);
    let revision = tree
        .serialize(repository.clone(), &instance.write_token)
        .await
        .expect("serializing the tree");
    lore_revision::branch::store_latest(
        repository.clone(),
        branch,
        current,
        revision,
        lore_revision::branch::BranchLatestStatus::Divergent,
    )
    .await
    .expect("storing the branch's latest");
    lore_revision::instance::store_current_anchor(repository, revision)
        .await
        .expect("storing the current anchor");
    lore_revision::instance::delete_staged_anchor(repository)
        .await
        .expect("deleting the staged anchor");
}

/// A stage of `targets` below the working tree of `instance`, scanned, under `case_change`.
async fn scanned_at(
    instance: &TestRepository,
    targets: &[&str],
    case_change: StageCaseChange,
) -> Result<Hash, StageError> {
    lore_revision::file::stage::stage(
        instance.repository.clone(),
        &instance.write_token,
        LoreArray::from_vec(
            targets
                .iter()
                .map(|target| LoreString::from(&instance.path.join(target)))
                .collect(),
        ),
        StageOptions {
            scan: true,
            case_change,
            ..Default::default()
        },
    )
    .await
}

/// The children of the root of `state` carrying the folded name of [`MOUNT`] not marked deleted,
/// in byte order of their names, each with its name and record.
async fn live_folded_children(instance: &TestRepository, state: &State) -> Vec<(String, Node)> {
    let mut children = folded_children(instance, state, MOUNT).await;
    children.retain(|(_, node)| !node.is_deleted());
    children.sort_by(|a, b| a.0.cmp(&b.0));
    children
}

/// A scan of the mount, of the whole working tree, or of the mount and the other node together, in
/// a tree holding the mount and another node of its folded name, a file, a directory or a link,
/// fails as invalid arguments under every case option: no file of the linked repository is staged
/// in the parent repository, the mount stays on disk with the linked repository's file, and the two
/// nodes keep their spellings, the mount still a link.
#[tokio::test]
async fn a_stage_beside_another_node_of_the_mount_name_fails_under_every_case_option() {
    for beside in [Beside::File, Beside::Directory, Beside::Link] {
        for case_change in [
            StageCaseChange::Error,
            StageCaseChange::Keep,
            StageCaseChange::Rename,
        ] {
            for targets in [&[MOUNT][..], &[""], &[MOUNT, BESIDE]] {
                with_instance(|instance| async move {
                    if case_insensitive(&instance.path) {
                        return;
                    }
                    tree_with_pair(&instance, beside).await;
                    let case = format!("{beside:?} {case_change:?} at {targets:?}");
                    match scanned_at(&instance, targets, case_change).await {
                        Err(error) => {
                            assert!(error.is_invalid_arguments(), "{case}: {error}");
                        }
                        Ok(_) => panic!("{case}: the stage succeeded"),
                    }

                    assert!(
                        instance.path.join(LINKED_FILE).is_file(),
                        "{case}: the mount left the disk"
                    );
                    let tree = next_tree(&instance.repository).await;
                    let children = live_folded_children(&instance, &tree).await;
                    let names: Vec<&str> = children.iter().map(|(name, _)| name.as_str()).collect();
                    assert_eq!(names, [BESIDE, MOUNT], "{case}");
                    assert!(children[1].1.is_link(), "{case}: the mount is no link");
                    assert!(
                        !children[0].1.is_staged(),
                        "{case}: the node beside the mount was staged"
                    );
                    if matches!(beside, Beside::Directory) {
                        let src = tree
                            .find_live_subnode_if_present(
                                instance.repository.clone(),
                                tree.find_node_link(instance.repository.clone(), BESIDE)
                                    .await
                                    .expect("the directory")
                                    .node,
                                hash_string("src"),
                            )
                            .await
                            .expect("the directory's children");
                        assert!(
                            src.is_none(),
                            "{case}: the linked repository's files were staged in the directory"
                        );
                    }
                })
                .await;
            }
        }
    }
}

/// A pair of the mount and, beside it in the current revision, another node of its folded name, a
/// file or a directory, cleared by this client and committed: the other node renamed on disk to a
/// name of its own and the move staged, or removed on disk, marked dirty and the mark staged. A
/// stage of the whole working tree then succeeds under every case option, and the mount is the one
/// node of its folded name, still a link.
#[tokio::test]
async fn a_stage_of_the_working_tree_succeeds_once_a_commit_clears_the_pair() {
    for beside in [Beside::File, Beside::Directory] {
        for renamed in [false, true] {
            for case_change in [
                StageCaseChange::Error,
                StageCaseChange::Keep,
                StageCaseChange::Rename,
            ] {
                with_instance(|instance| async move {
                    if case_insensitive(&instance.path) {
                        return;
                    }
                    tree_with_pair(&instance, beside).await;
                    made_current(&instance).await;
                    let case = format!("{beside:?} renamed {renamed} {case_change:?}");
                    if renamed {
                        staged_moved(&instance, BESIDE, "other").await;
                    } else {
                        match beside {
                            Beside::Directory => removed_directory(&instance, BESIDE),
                            _ => removed(&instance, BESIDE),
                        }
                        dirtied(&instance, BESIDE).await;
                        lore_revision::file::stage::stage(
                            instance.repository.clone(),
                            &instance.write_token,
                            LoreArray::from_vec(vec![LoreString::from(
                                &instance.path.join(BESIDE),
                            )]),
                            StageOptions::default(),
                        )
                        .await
                        .unwrap_or_else(|error| panic!("{case}: staging the mark: {error}"));
                    }
                    test_commit(&instance, "Cleared").await;

                    scanned_at(&instance, &[""], case_change)
                        .await
                        .unwrap_or_else(|error| panic!("{case}: the stage: {error}"));
                    let tree = next_tree(&instance.repository).await;
                    let children = live_folded_children(&instance, &tree).await;
                    let names: Vec<&str> = children.iter().map(|(name, _)| name.as_str()).collect();
                    assert_eq!(names, [MOUNT], "{case}");
                    assert!(children[0].1.is_link(), "{case}: the mount is no link");
                    assert!(
                        instance.path.join(LINKED_FILE).is_file(),
                        "{case}: the mount left the disk"
                    );
                })
                .await;
            }
        }
    }
}

/// Makes current a revision holding `In/b.txt` and two nodes of one folded name, the directory
/// `Out` holding `a.txt` and `out`, a file where `file` says and otherwise a directory, the child a
/// listing of the root finds first. The working tree holds `Out/a.txt`, an edit to `In/b.txt` and
/// the rule `/Out/` in `rules`, a path below it. Answers a scanned stage of `target`, a path of the
/// working tree, under `case_change`, through a context reading the filter the working tree holds.
async fn staged_beside_excluded_pair(
    instance: &TestRepository,
    file: bool,
    rules: &Path,
    target: &Path,
    case_change: StageCaseChange,
) -> (Arc<RepositoryContext>, Result<Hash, StageError>) {
    committed(instance, &["Out/a.txt", "In/b.txt"]).await;
    let tree = next_tree(&instance.repository).await;
    tree.node_add(
        instance.repository.clone(),
        ROOT_NODE,
        Node {
            flags: if file {
                NodeFlags::File
            } else {
                NodeFlags::empty()
            }
            .bits(),
            name_hash: hash_string("out"),
            ..Default::default()
        },
        "out",
    )
    .await
    .expect("adding the node beside Out");
    store_as_staged(&instance.repository, &tree).await;
    made_current(instance).await;
    test_file_write(&instance.path.join("In/b.txt"), b"edited");
    test_file_write(&instance.path.join(rules), b"/Out/\n");
    let repository = Arc::new(
        instance
            .repository
            .to_filter_context(load_filter(&instance.path).expect("the filter")),
    );
    let staged = lore_revision::file::stage::stage(
        repository.clone(),
        &instance.write_token,
        LoreArray::from_vec(vec![LoreString::from(&instance.path.join(target))]),
        StageOptions {
            scan: true,
            case_change,
            ..Default::default()
        },
    )
    .await;
    (repository, staged)
}

/// Whether `state` holds `Out` and `out` not marked deleted, neither staged.
async fn pair_left_alone(instance: &TestRepository, state: &State) -> bool {
    let mut pair = folded_children(instance, state, "out").await;
    pair.sort_by(|a, b| a.0.cmp(&b.0));
    pair.iter()
        .map(|(name, _)| name.as_str())
        .eq(["Out", "out"])
        && pair
            .iter()
            .all(|(_, node)| !node.is_staged() && !node.is_deleted())
}

/// A revision holding the directories `Out` and `out`, two nodes of one folded name the view
/// excludes, with `Out` alone on disk, and an edit to `In/b.txt`: a scanned stage of the working
/// tree succeeds under every case option, stages the edit and leaves both directories unstaged.
#[tokio::test]
async fn a_stage_leaves_alone_a_pair_the_view_excludes() {
    for case_change in [
        StageCaseChange::Error,
        StageCaseChange::Keep,
        StageCaseChange::Rename,
    ] {
        with_instance(|instance| async move {
            let (repository, staged) = staged_beside_excluded_pair(
                &instance,
                false,
                &Path::new(DOT_LORE).join(VIEW_FILTER),
                Path::new(""),
                case_change,
            )
            .await;
            staged.unwrap_or_else(|error| panic!("{case_change:?}: the stage: {error}"));
            let tree = next_tree(&repository).await;
            let edited = node_id_at(&instance, &tree, "In/b.txt").await;
            assert!(
                tree.node(repository.clone(), edited)
                    .await
                    .expect("the edited file")
                    .is_staged(),
                "{case_change:?}: the edit was not staged"
            );
            assert!(
                pair_left_alone(&instance, &tree).await,
                "{case_change:?}: the pair was staged"
            );
        })
        .await;
    }
}

/// A revision holding the directory `Out` and the file `out`, with the directory `Out` on disk,
/// which an ignore rule naming directories excludes, so its exclusion would stage the delete of the
/// file: a scanned stage of the working tree, or of `Out` named, fails as invalid arguments under
/// every case option, and stages nothing for the pair.
#[tokio::test]
async fn a_stage_replacing_a_node_of_a_pair_an_ignore_rule_excludes_fails() {
    for target in ["", "Out"] {
        for case_change in [
            StageCaseChange::Error,
            StageCaseChange::Keep,
            StageCaseChange::Rename,
        ] {
            with_instance(|instance| async move {
                let (repository, staged) = staged_beside_excluded_pair(
                    &instance,
                    true,
                    Path::new(DOT_LOREIGNORE),
                    Path::new(target),
                    case_change,
                )
                .await;
                match staged {
                    Err(error) => assert!(
                        error.is_invalid_arguments(),
                        "{target:?}, {case_change:?}: {error}"
                    ),
                    Ok(_) => panic!("{target:?}, {case_change:?}: the stage succeeded"),
                }
                let tree = next_tree(&repository).await;
                assert!(
                    pair_left_alone(&instance, &tree).await,
                    "{target:?}, {case_change:?}: the pair was staged"
                );
            })
            .await;
        }
    }
}
