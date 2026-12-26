// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! `lore branch merge`, the fast-forward merge, `lore revision cherry-pick` and `lore revision
//! revert` of a change against a rename the branch merged into made with the file renumbered to
//! another node ID, so that only the file's ID ties the two halves of the rename. A test point of
//! committing (`commit::test_util`) renumbers the file, or an earlier merge stores it anew.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::cancellation::test_util;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::merge::MergeError;
use lore_revision::change::FileAction;
use lore_revision::change::Flags;
use lore_revision::change::NodeChange;
use lore_revision::commit::test_util::RenumberTarget;
use lore_revision::commit::test_util::Renumbering;
use lore_revision::commit::test_util::arm_renumbering;
use lore_revision::commit::test_util::take_renumbered;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreFileAction;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::relay::EventDispatcher;
use lore_revision::revision::SOURCE_FILTER_THRESHOLD;
use lore_revision::revision::cherry_pick::cherry_pick_resolve_mine_boxed;
use lore_revision::revision::cherry_pick::cherry_pick_resolve_theirs_boxed;
use lore_revision::revision::cherry_pick::cherry_pick_restart_boxed;
use lore_revision::revision::diff3_collect;
use lore_revision::revision::revert::revert_resolve_mine_boxed;
use lore_revision::revision::revert::revert_resolve_theirs_boxed;
use lore_revision::revision::revert::revert_restart_boxed;
use lore_revision::revision::test_util::count_extra_walk_changes;
use lore_revision::revision::test_util::take_extra_walk_changes;
use lore_revision::runtime::Cancellation;
use lore_revision::util::path::RelativePath;

use super::fast_forward_merge::fast_forward_merge;
use super::fast_forward_merge::recorded_outside_wide;
use super::instance::Edit;
use super::instance::Instance;
use super::instance::cherry_pick;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::delta;
use super::instance::exclude;
use super::instance::merge_branch;
use super::instance::named;
use super::instance::node_at;
use super::instance::node_id_at;
use super::instance::revision_state;
use super::instance::run;
use super::instance::switch_to;
use super::instance::try_cherry_pick;
use super::instance::try_merge_branch;
use super::instance::try_revert;
use super::instance::working_tree;
use super::instance::write;
use super::instance::write_wide;
use super::merge_deletions::delta_entries;
use super::merge_moves::Conflicted;
use super::merge_moves::Side;
use super::merge_moves::assert_conflicted;
use super::merge_moves::held_among;
use super::merge_moves::nodes;
use super::merge_moves::try_resolve_plainly;
use super::merge_moves::try_resolve_to;
use crate::helper::cancellable_test_execution;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 4] = ["Dir/a.txt", "Dir/b.txt", "Dir/Sub/c.txt", "Top.txt"];

/// The slots a renumbering of the renamed file takes: one of its block, another block's and a new
/// block's.
const TARGETS: [RenumberTarget; 3] = [
    RenumberTarget::SameBlock,
    RenumberTarget::OtherBlock,
    RenumberTarget::FreshBlock,
];

/// The renumbering of the file main renames to `path`, or changes at `path`, into a slot `to`
/// names. Into another block, a renumbering of `Top.txt` into a new block comes first, so the tree
/// holds a block beside the file's.
fn renaming(path: &str, to: RenumberTarget) -> Vec<Renumbering> {
    let renamed = Renumbering {
        path: path.into(),
        to,
    };
    if to != RenumberTarget::OtherBlock {
        return vec![renamed];
    }
    vec![
        Renumbering {
            path: "Top.txt".into(),
            to: RenumberTarget::FreshBlock,
        },
        renamed,
    ]
}

/// Commits `feature` on a branch of that name made on the first revision, then `main` on the main
/// branch with `renumberings` armed, each of which a block gives a slot. Answers the first
/// revision, the feature's and main's.
async fn branches(
    instance: &Instance,
    feature: &[Edit],
    main: &[Edit],
    renumberings: Vec<Renumbering>,
) -> (Hash, Hash, Hash) {
    let first = current(instance).await;
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, feature, "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let main = commit_renumbered(instance, main, "Main", renumberings).await;
    (first, feature, main)
}

/// Commits `edits` as [`commit_edits`] does with `renumberings` armed, and checks that a block gave
/// each a slot. Answers the revision.
async fn commit_renumbered(
    instance: &Instance,
    edits: &[Edit],
    message: &str,
    renumberings: Vec<Renumbering>,
) -> Hash {
    let count = renumberings.len();
    arm_renumbering(instance.repository.id, renumberings);
    let revision = commit_edits(instance, edits, message).await;
    let renumbered = take_renumbered(instance.repository.id);
    assert_eq!(renumbered.len(), count);
    assert!(
        renumbered.iter().all(|done| done.to.is_some()),
        "{renumbered:?}"
    );
    revision
}

/// What a merge, a cherry-pick or a revert left: whether it committed, the working tree, and, where
/// it left its revision staged, the paths the staged revision marks as in conflict and the files it
/// holds, and the staged flags of each node it stages, by path, those of nodes at one path in
/// order of their bits.
#[derive(Clone, Debug, PartialEq)]
struct Outcome {
    committed: bool,
    tree: BTreeMap<String, Vec<u8>>,
    staged: Option<(Vec<String>, Vec<String>)>,
    staged_flags: BTreeMap<String, Vec<NodeFlags>>,
}

/// What the instance holds once a command that started on `before` ended, as [`Outcome`] says.
async fn outcome(instance: &Instance, before: Hash) -> Outcome {
    let (staged, staged_flags) =
        match lore_revision::instance::load_staged_revision(&instance.repository)
            .await
            .expect("Failed to load the staged revision")
        {
            Some(revision) => {
                let nodes = nodes(instance, revision).await;
                (Some(held_among(&nodes)), staged_flags(&nodes))
            }
            None => (None, BTreeMap::new()),
        };
    Outcome {
        committed: current(instance).await != before,
        tree: working_tree(&instance.path),
        staged,
        staged_flags,
    }
}

/// The staged flags of each of `nodes`, each a node with its path, that carries any, by path,
/// those of nodes at one path in order of their bits.
fn staged_flags(nodes: &[(String, Node)]) -> BTreeMap<String, Vec<NodeFlags>> {
    let mut by_path: BTreeMap<String, Vec<NodeFlags>> = BTreeMap::new();
    for (path, node) in nodes {
        let flags = NodeFlags::from_bits_retain(node.flags) & NodeFlags::StagedBits;
        if !flags.is_empty() {
            by_path.entry(path.clone()).or_default().push(flags);
        }
    }
    for flags in by_path.values_mut() {
        flags.sort_by_key(NodeFlags::bits);
    }
    by_path
}

/// Runs `case` on an instance holding [`TREE`] with no renumbering, and again with the renumbering
/// of the file at `renumbered` into each of `targets`, as [`renaming`] arms it, each run on an
/// instance of its own named for `name`. Answers what the run with no renumbering leaves, and what
/// each renumbered run leaves with the slot it took.
async fn renumbered_runs<F, Fut, Left>(
    name: &'static str,
    renumbered: &'static str,
    targets: &'static [RenumberTarget],
    case: F,
) -> (Left, Vec<(RenumberTarget, Left)>)
where
    F: FnOnce(Instance, Vec<Renumbering>) -> Fut + Clone,
    Fut: Future<Output = Left>,
{
    let kept = run(name, &TREE, |instance| case.clone()(instance, Vec::new())).await;
    let mut runs = Vec::with_capacity(targets.len());
    for &to in targets {
        let case = case.clone();
        let left = run(name, &TREE, move |instance| {
            case(instance, renaming(renumbered, to))
        })
        .await;
        runs.push((to, left));
    }
    (kept, runs)
}

/// Runs `case` as [`renumbered_runs`] does, checks that each renumbered run leaves what the run
/// with no renumbering leaves, and answers what that one leaves.
async fn renumbered_as_kept<F, Fut, Left>(
    name: &'static str,
    renumbered: &'static str,
    targets: &'static [RenumberTarget],
    case: F,
) -> Left
where
    F: FnOnce(Instance, Vec<Renumbering>) -> Fut + Clone,
    Fut: Future<Output = Left>,
    Left: std::fmt::Debug + PartialEq,
{
    let (kept, runs) = renumbered_runs(name, renumbered, targets, case).await;
    assert_each_left(&runs, &kept, &format!("{name} {renumbered}"));
    kept
}

/// Commits `feature` and `main` as [`branches`] does, merges the feature branch into main, and
/// answers what the merge left.
async fn merged(
    instance: Instance,
    feature: &[Edit],
    main: &[Edit],
    renumberings: Vec<Renumbering>,
) -> Outcome {
    let (_, _, before) = branches(&instance, feature, main, renumberings).await;
    let merged = try_merge_branch(&instance, "feature").await;
    assert!(merged.is_ok(), "{merged:?}");
    outcome(&instance, before).await
}

/// The working tree [`TREE`] with `Dir/a.txt` at `Dir/z.txt` holding `content`.
fn renamed_tree(content: &str) -> BTreeMap<String, Vec<u8>> {
    TREE.iter()
        .map(|path| match *path {
            "Dir/a.txt" => ("Dir/z.txt".to_string(), content.as_bytes().to_vec()),
            path => (path.to_string(), path.as_bytes().to_vec()),
        })
        .collect()
}

/// An edit merged into a branch that renamed the file and renumbered it into any slot follows the
/// rename, with no conflict, as it does where the file kept its node ID.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_follows_a_rename_whose_file_took_another_node_id() {
    for to in TARGETS {
        run(
            "an_edit_follows_a_rename_whose_file_took_another_node_id",
            &TREE,
            move |instance| async move {
                branches(
                    &instance,
                    &[Edit::Write("Dir/a.txt", "edited")],
                    &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                    renaming("Dir/z.txt", to),
                )
                .await;
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{to:?}: the merge commits"
                );
                assert_eq!(
                    working_tree(&instance.path),
                    renamed_tree("edited"),
                    "{to:?}"
                );
            },
        )
        .await;
    }
}

/// An edit merged into a branch that renamed a file it got from an earlier merge of the same
/// branch follows the rename with no conflict, whether the earlier merge stored the file under the
/// node ID the merged branch gave it or, where the branch merged into first added a file of its
/// own, under another. The second merge's base is the revision the earlier one merged, so in the
/// second case the base holds the file at one node ID and the branch merged into at another, with
/// no test point armed.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_follows_a_rename_of_a_file_an_earlier_merge_stored_under_another_node_id() {
    const ADDS: [Edit; 1] = [Edit::Write("Dir/g.txt", "main")];
    const EDITS: [Edit; 1] = [Edit::Write("Top.txt", "main")];
    for (main, renumbered) in [(&EDITS, false), (&ADDS, true)] {
        run(
            "an_edit_follows_a_rename_of_a_file_an_earlier_merge_stored_under_another_node_id",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let added =
                    commit_edits(&instance, &[Edit::Write("Dir/f.txt", "added")], "Add").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_edits(&instance, main, "Main").await;
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{main:?}: the first merge commits"
                );
                switch_to(&instance, "feature").await;
                commit_edits(&instance, &[Edit::Write("Dir/f.txt", "edited")], "Edit").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let renamed = commit_edits(
                    &instance,
                    &[Edit::Move("Dir/f.txt", "Dir/z.txt")],
                    "Rename",
                )
                .await;
                let base = node_id_at(&instance, added, "Dir/f.txt")
                    .await
                    .expect("the merged branch's file");
                let target = node_id_at(&instance, renamed, "Dir/z.txt")
                    .await
                    .expect("the renamed file");
                assert_eq!(
                    base != target,
                    renumbered,
                    "{main:?}: the base holds the file at {base}, the branch merged into at {target}"
                );
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{main:?}: the merge commits"
                );
                let mut expected: BTreeMap<String, Vec<u8>> = TREE
                    .iter()
                    .map(|path| (path.to_string(), path.as_bytes().to_vec()))
                    .collect();
                let [Edit::Write(path, content)] = *main else {
                    unreachable!("main writes one file");
                };
                expected.insert(path.to_string(), content.as_bytes().to_vec());
                expected.insert("Dir/z.txt".to_string(), b"edited".to_vec());
                assert_eq!(working_tree(&instance.path), expected, "{main:?}");
            },
        )
        .await;
    }
}

/// An edit merged into a branch that renamed the file, renumbered it, and gave its old node ID to
/// another file follows the renamed file, and leaves the file that took the ID as it is.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_follows_the_renamed_file_and_not_the_file_holding_its_old_node_id() {
    run(
        "an_edit_follows_the_renamed_file_and_not_the_file_holding_its_old_node_id",
        &TREE,
        |instance| async move {
            let (first, _, main) = branches(
                &instance,
                &[Edit::Write("Dir/a.txt", "edited")],
                &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                vec![
                    Renumbering {
                        path: "Dir/z.txt".into(),
                        to: RenumberTarget::FreshBlock,
                    },
                    Renumbering {
                        path: "Dir/b.txt".into(),
                        to: RenumberTarget::BlockLeftBy(0),
                    },
                ],
            )
            .await;
            assert_eq!(
                node_id_at(&instance, main, "Dir/b.txt")
                    .await
                    .expect("b.txt"),
                node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("a.txt"),
                "b.txt took the old node ID of a.txt"
            );
            assert!(
                merge_branch(&instance, "feature").await,
                "the merge commits"
            );
            assert_eq!(working_tree(&instance.path), renamed_tree("edited"));
        },
    )
    .await;
}

/// A delete merged into a branch that renamed the file, or renamed and edited it, and renumbered it
/// conflicts where the rename put the file, as it does where the file kept its node ID: the merge
/// stages the conflict, and the base's copy beside the file holds the base's content.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_conflicts_with_a_rename_whose_file_took_another_node_id() {
    const RENAMED: Conflicted = Conflicted {
        conflict: "Dir/z.txt",
        tree: &[
            ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
            ("Dir/b.txt", "Dir/b.txt"),
            ("Dir/z.txt", "Dir/a.txt"),
            ("Dir/z.txt~base", "Dir/a.txt"),
            ("Top.txt", "Top.txt"),
        ],
        staged: &["Dir/Sub/c.txt", "Dir/b.txt", "Dir/z.txt", "Top.txt"],
    };
    const EDITED: Conflicted = Conflicted {
        conflict: "Dir/z.txt",
        tree: &[
            ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
            ("Dir/b.txt", "Dir/b.txt"),
            ("Dir/z.txt", "main"),
            ("Dir/z.txt~base", "Dir/a.txt"),
            ("Top.txt", "Top.txt"),
        ],
        staged: &["Dir/Sub/c.txt", "Dir/b.txt", "Dir/z.txt", "Top.txt"],
    };
    for to in TARGETS {
        for (main, expected) in [
            (&[Edit::Move("Dir/a.txt", "Dir/z.txt")][..], &RENAMED),
            (
                &[
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/z.txt", "main"),
                ][..],
                &EDITED,
            ),
        ] {
            run(
                "a_delete_conflicts_with_a_rename_whose_file_took_another_node_id",
                &TREE,
                move |instance| async move {
                    branches(
                        &instance,
                        &[Edit::Delete("Dir/a.txt")],
                        main,
                        renaming("Dir/z.txt", to),
                    )
                    .await;
                    let context = format!("{to:?} {main:?}");
                    let merged = try_merge_branch(&instance, "feature").await;
                    assert!(merged.is_ok(), "{context}: {merged:?}");
                    assert_conflicted(&instance, expected, &context).await;
                },
            )
            .await;
        }
    }
}

/// A rename and edit merged into a branch that made the same rename, renumbering the file, merges
/// as one move with the edit and no conflict, as it does where the file kept its node ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_alike_merges_with_a_rename_whose_file_took_another_node_id() {
    let kept = renumbered_as_kept(
        "a_rename_alike_merges_with_a_rename_whose_file_took_another_node_id",
        "Dir/z.txt",
        &TARGETS,
        |instance, renumberings| async move {
            merged(
                instance,
                &[
                    Edit::Move("Dir/a.txt", "Dir/z.txt"),
                    Edit::Write("Dir/z.txt", "edited"),
                ],
                &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                renumberings,
            )
            .await
        },
    )
    .await;
    assert!(kept.committed, "the merge commits: {kept:?}");
    assert_eq!(kept.tree, renamed_tree("edited"));
}

/// A rename merged into a branch that renamed the file to another name, renumbering it, conflicts
/// and keeps both names, as it does where the file kept its node ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_elsewhere_conflicts_with_a_rename_whose_file_took_another_node_id() {
    const EXPECTED: Conflicted = Conflicted {
        conflict: "Dir/z.txt",
        tree: &[
            ("Dir/Sub/c.txt", "Dir/Sub/c.txt"),
            ("Dir/b.txt", "Dir/b.txt"),
            ("Dir/y.txt", "Dir/a.txt"),
            ("Dir/z.txt", "Dir/a.txt"),
            ("Top.txt", "Top.txt"),
        ],
        staged: &[
            "Dir/Sub/c.txt",
            "Dir/b.txt",
            "Dir/y.txt",
            "Dir/z.txt",
            "Top.txt",
        ],
    };
    renumbered_as_kept(
        "a_rename_elsewhere_conflicts_with_a_rename_whose_file_took_another_node_id",
        "Dir/y.txt",
        &TARGETS,
        |instance, renumberings| async move {
            let (_, _, before) = branches(
                &instance,
                &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                &[Edit::Move("Dir/a.txt", "Dir/y.txt")],
                renumberings,
            )
            .await;
            let merged = try_merge_branch(&instance, "feature").await;
            assert!(merged.is_ok(), "{merged:?}");
            assert_conflicted(&instance, &EXPECTED, "a rename elsewhere").await;
            outcome(&instance, before).await
        },
    )
    .await;
}

/// The fast-forward merge of an edit onto a branch that renamed the file and renumbered it holds no
/// conflict, and stores the edit at the renamed path.
#[tokio::test(flavor = "multi_thread")]
async fn a_fast_forward_merge_of_an_edit_follows_a_rename_whose_file_took_another_node_id() {
    for to in TARGETS {
        run(
            "a_fast_forward_merge_of_an_edit_follows_a_rename_whose_file_took_another_node_id",
            &TREE,
            move |instance| async move {
                let (first, feature, main) = branches(
                    &instance,
                    &[Edit::Write("Dir/a.txt", "edited")],
                    &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                    renaming("Dir/z.txt", to),
                )
                .await;
                let merged = fast_forward_merge(&instance, first, feature, main, &[]).await;
                let state = revision_state(&instance, merged).await;
                let node = state
                    .find_node_link(instance.repository.clone(), "Dir/z.txt")
                    .await
                    .expect("the renamed file")
                    .node;
                let edited = node_at(&instance, feature, "Dir/a.txt").await;
                let held = state
                    .node(instance.repository.clone(), node)
                    .await
                    .expect("the node");
                assert_eq!(held.address.hash, edited.address.hash, "{to:?}");
            },
        )
        .await;
    }
}

/// A rename merged into a branch that renamed another file to the same path, and renumbered it,
/// merges as it does where that file kept its node ID, also where the branch put a new file where
/// that file stood or deleted the directory the file left. The merge commits or stages alike,
/// records alike at the path, and leaves the same working tree.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_onto_the_path_of_a_renumbered_rename_merges_as_without_renumbering() {
    for main in [
        &[Edit::Move("Dir/a.txt", "Dir/y.txt")][..],
        &[
            Edit::Move("Dir/a.txt", "Dir/y.txt"),
            Edit::Write("Dir/a.txt", "another"),
        ],
        &[
            Edit::Move("Dir/Sub/c.txt", "Dir/y.txt"),
            Edit::Delete("Dir/Sub"),
        ],
    ] {
        renumbered_as_kept(
            "a_rename_onto_the_path_of_a_renumbered_rename_merges_as_without_renumbering",
            "Dir/y.txt",
            &[RenumberTarget::FreshBlock],
            move |instance, renumberings| async move {
                branches(
                    &instance,
                    &[Edit::Move("Dir/b.txt", "Dir/y.txt")],
                    main,
                    renumberings,
                )
                .await;
                let before = current(&instance).await;
                let merged = try_merge_branch(&instance, "feature").await;
                assert!(merged.is_ok(), "{main:?}: {merged:?}");
                let staged = lore_revision::instance::load_staged_revision(&instance.repository)
                    .await
                    .expect("Failed to load the staged revision");
                let at_path = if let Some(staged) = staged {
                    let node = node_at(&instance, staged, "Dir/y.txt").await;
                    (
                        Some((
                            node.is_staged_move(),
                            node.is_staged_add(),
                            node.is_staged_merge_conflict(),
                        )),
                        None,
                    )
                } else {
                    let merged = current(&instance).await;
                    let node = node_id_at(&instance, merged, "Dir/y.txt")
                        .await
                        .expect("y.txt");
                    let actions: Vec<u16> = delta(&instance, merged)
                        .await
                        .into_iter()
                        .filter(|entry| entry.0 == node)
                        .map(|entry| entry.1)
                        .collect();
                    (None, Some((merged != before, actions)))
                };
                (at_path, working_tree(&instance.path))
            },
        )
        .await;
    }
}

/// An edit merged into a branch that renamed the file's directory and renumbered the file below it
/// into any slot follows the rename, with no conflict, as it does where the file kept its node ID.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_follows_a_directory_rename_whose_file_took_another_node_id() {
    for to in TARGETS {
        run(
            "an_edit_follows_a_directory_rename_whose_file_took_another_node_id",
            &TREE,
            move |instance| async move {
                branches(
                    &instance,
                    &[Edit::Write("Dir/Sub/c.txt", "edited")],
                    &[Edit::Move("Dir/Sub", "Dir/Zub")],
                    renaming("Dir/Zub/c.txt", to),
                )
                .await;
                assert!(
                    merge_branch(&instance, "feature").await,
                    "{to:?}: the merge commits"
                );
                let expected: BTreeMap<String, Vec<u8>> = TREE
                    .iter()
                    .map(|path| match *path {
                        "Dir/Sub/c.txt" => ("Dir/Zub/c.txt".to_string(), b"edited".to_vec()),
                        path => (path.to_string(), path.as_bytes().to_vec()),
                    })
                    .collect();
                assert_eq!(working_tree(&instance.path), expected, "{to:?}");
            },
        )
        .await;
    }
}

/// Edits of a file and of the file at the path the branch merged into moved it onto, replacing
/// that file, merged into the branch with the moved file renumbered, conflict at both paths as
/// they do where the file kept its node ID, and leave the same working tree: as the source changed
/// both ends of the move, its delete joins where the file stood either way.
#[tokio::test(flavor = "multi_thread")]
async fn edits_at_both_ends_of_a_renumbered_move_conflict_as_without_renumbering() {
    let kept = renumbered_as_kept(
        "edits_at_both_ends_of_a_renumbered_move_conflict_as_without_renumbering",
        "Dir/b.txt",
        &TARGETS,
        |instance, renumberings| async move {
            merged(
                instance,
                &[
                    Edit::Write("Dir/a.txt", "edited"),
                    Edit::Write("Dir/b.txt", "feature"),
                ],
                &[
                    Edit::Delete("Dir/b.txt"),
                    Edit::Move("Dir/a.txt", "Dir/b.txt"),
                ],
                renumberings,
            )
            .await
        },
    )
    .await;
    assert!(!kept.committed, "the merge conflicts: {kept:?}");
    let conflicts = kept.staged.map(|(conflicts, _)| conflicts);
    assert_eq!(
        conflicts,
        Some(vec!["Dir/a.txt".to_string(), "Dir/b.txt".to_string()])
    );
}

/// What a merge, a cherry-pick or a revert left once it stopped at a conflict, and, once each
/// conflict was resolved as mine and the result committed: the staged flags the resolves left, as
/// [`staged_flags`] gives them, the delta entries of the file at a path, each as its action and
/// flags, the working tree, and the history of the file at the path.
#[derive(Clone, Debug, PartialEq)]
struct ResolvedAsMine {
    staged: Outcome,
    resolved_flags: BTreeMap<String, Vec<NodeFlags>>,
    recorded: Vec<(u16, u16)>,
    tree: BTreeMap<String, Vec<u8>>,
    history: Vec<HistoryEntry>,
}

/// An entry of a file's history: the path, the action, the path the file was moved from, empty for
/// another action, and the number of the revision.
type HistoryEntry = (String, LoreFileAction, String, u64);

/// A command that stops at a conflict, which a test resolves as mine.
#[derive(Clone, Copy, Debug)]
enum Stopping {
    /// The merge of the feature branch into the current one.
    Merge,
    /// The cherry-pick of the revision.
    CherryPick(Hash),
    /// The revert of the revision.
    Revert(Hash),
}

/// Runs `command` on the current branch, which held `before`, resolves each of `conflicts` as
/// mine, commits, and answers what it left and recorded at `path`, as [`ResolvedAsMine`] says.
async fn resolved_as_mine(
    instance: &Instance,
    before: Hash,
    command: Stopping,
    conflicts: &[&str],
    path: &str,
) -> ResolvedAsMine {
    let stopped = match command {
        Stopping::Merge => try_merge_branch(instance, "feature").await,
        Stopping::CherryPick(revision) => try_cherry_pick(instance, revision, "Pick").await,
        Stopping::Revert(revision) => try_revert(instance, revision).await,
    };
    assert!(stopped.is_ok(), "{command:?}: {stopped:?}");
    let staged = outcome(instance, before).await;
    for conflict in conflicts {
        let (repository, token, paths) = (
            instance.repository.clone(),
            &instance.write_token,
            named(instance, conflict),
        );
        match command {
            Stopping::Merge => branch::merge::merge_resolve_mine(repository, token, paths).await,
            Stopping::CherryPick(_) => {
                cherry_pick_resolve_mine_boxed(repository, token, paths).await
            }
            Stopping::Revert(_) => revert_resolve_mine_boxed(repository, token, paths).await,
        }
        .expect("Failed to resolve as mine");
    }
    let resolved = lore_revision::instance::load_staged_revision(&instance.repository)
        .await
        .expect("Failed to load the staged revision")
        .expect("the resolves leave the revision staged");
    let resolved_flags = staged_flags(&nodes(instance, resolved).await);
    let committed = commit(instance, "Resolved")
        .await
        .expect("the resolved command commits");
    let node = node_id_at(instance, committed, path)
        .await
        .expect("the revision holds the path");
    let recorded = delta(instance, committed)
        .await
        .into_iter()
        .filter(|(entry, ..)| *entry == node)
        .map(|(_, action, flags)| (action, flags))
        .collect();
    ResolvedAsMine {
        staged,
        resolved_flags,
        recorded,
        tree: working_tree(&instance.path),
        history: file_history(instance, committed, path).await,
    }
}

/// The history of the file at `path` in `revision`, as [`crate::helper::file_history`] reads it.
async fn file_history(instance: &Instance, revision: Hash, path: &str) -> Vec<HistoryEntry> {
    crate::helper::file_history(&instance.repository, &instance.path.join(path), revision)
        .await
        .into_iter()
        .map(|entry| {
            (
                entry.path.to_string(),
                entry.action,
                entry.from_path.to_string(),
                entry.revision_number,
            )
        })
        .collect()
}

/// Checks that `kept`, a run with the file's node ID kept, leaves the file unmoved at `path`, where
/// the current branch already holds it and the add the run merges pairs with nothing: the run
/// stages the file there unmoved, and modified once resolved as mine, records it as kept with an
/// edit and the merge flag, and lists it first in the file's history as kept.
fn assert_unmoved(kept: &ResolvedAsMine, path: &str) {
    for (flags, modified) in [
        (&kept.staged.staged_flags, false),
        (&kept.resolved_flags, true),
    ] {
        let Some([flags]) = flags.get(path).map(Vec::as_slice) else {
            panic!("{path}: one node staged at the path: {kept:?}");
        };
        assert!(!flags.contains(NodeFlags::StagedMove), "{path}: {flags:?}");
        assert_eq!(
            flags.contains(NodeFlags::StagedModify),
            modified,
            "{path}: {flags:?}"
        );
    }
    assert_eq!(
        kept.recorded,
        [(
            FileAction::Keep as u16,
            (Flags::Modify | Flags::Merge).bits()
        )],
        "{path}"
    );
    let Some((_, action, from, _)) = kept.history.first() else {
        panic!("{path}: no history");
    };
    assert_eq!(
        (*action, from.as_str()),
        (LoreFileAction::Keep, ""),
        "{path}"
    );
}

/// Checks that each of `renumbered`, a run with the file renumbered into the slot it names, left
/// `expected`.
fn assert_each_left<Left: std::fmt::Debug + PartialEq>(
    renumbered: &[(RenumberTarget, Left)],
    expected: &Left,
    context: &str,
) {
    for (to, left) in renumbered {
        assert_eq!(left, expected, "{context} {to:?}: renumbered against kept");
    }
}

/// What each renumbered run of a command leaves where `kept`, the run with the node ID kept, left
/// its revision staged with `conflicts`: `kept` itself. Checks that `kept` stopped at `conflicts`,
/// and, unless `pairs`, the add at `path` pairing among the halves set aside, that it leaves the
/// file unmoved at `path` ([`assert_unmoved`]).
fn expected_of(
    kept: &ResolvedAsMine,
    conflicts: &[&str],
    pairs: bool,
    path: &str,
    context: &str,
) -> ResolvedAsMine {
    assert!(!kept.staged.committed, "{context}: {kept:?}");
    assert_eq!(
        kept.staged
            .staged
            .as_ref()
            .map(|(staged, _)| staged.as_slice()),
        Some(
            conflicts
                .iter()
                .map(|path| path.to_string())
                .collect::<Vec<_>>()
                .as_slice()
        ),
        "{context}: {kept:?}"
    );
    if !pairs {
        assert_unmoved(kept, path);
    }
    kept.clone()
}

/// `left` with its working trees, staged files and staged flags narrowed to the paths that start
/// with one of `prefixes`, for runs that differ elsewhere. The conflicts stay whole.
fn at_paths(mut left: ResolvedAsMine, prefixes: &[&str]) -> ResolvedAsMine {
    let kept = |path: &String| prefixes.iter().any(|prefix| path.starts_with(prefix));
    left.staged.tree.retain(|path, _| kept(path));
    left.staged.staged_flags.retain(|path, _| kept(path));
    if let Some((_, files)) = &mut left.staged.staged {
        files.retain(kept);
    }
    left.resolved_flags.retain(|path, _| kept(path));
    left.tree.retain(|path, _| kept(path));
    left
}

/// The add at the renamed path, on the merged branch.
const ADD_AT_THE_RENAMED_PATH: &[Edit] = &[Edit::Write("Dir/z.txt", "feature")];

/// The rename of `Dir/a.txt` to the added path, on the branch merged into.
const RENAME_TO_THE_ADDED_PATH: &[Edit] = &[Edit::Move("Dir/a.txt", "Dir/z.txt")];

/// A file added on the merged branch by `feature` at the path the branch merged into renamed a
/// file to by `main`, and renumbered it, merges as it does where the file kept its node ID: it
/// conflicts at `conflicts` where that merge does, and, resolved as mine and committed, leaves the
/// same working tree. `pairs` says whether `feature` also edits the old path: the halves then pair
/// among those set aside, and the merge stages, records and lists the file in its history alike.
/// Without that edit the add pairs with nothing, and the two runs leave all of it alike, the file
/// unmoved at its path ([`assert_unmoved`]). `beside_feature` writes what the merged branch
/// commits beside `feature`, such as the files of [`write_wide`], which keep the target's walk from
/// being narrowed to the merged branch's paths. The instances' directory names start with `name`.
async fn assert_add_at_a_renumbered_rename(
    name: &'static str,
    feature: &'static [Edit],
    conflicts: &'static [&'static str],
    main: &'static [Edit],
    pairs: bool,
    beside_feature: fn(&Instance),
) {
    let (kept, renumbered) = renumbered_runs(
        name,
        "Dir/z.txt",
        &TARGETS,
        move |instance, renumberings| async move {
            create_branch(&instance, "feature").await;
            beside_feature(&instance);
            commit_edits(&instance, feature, "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let before = commit_renumbered(&instance, main, "Main", renumberings).await;
            resolved_as_mine(&instance, before, Stopping::Merge, conflicts, "Dir/z.txt").await
        },
    )
    .await;
    let context = format!("{name}: {feature:?} {main:?}");
    let expected = expected_of(&kept, conflicts, pairs, "Dir/z.txt", &context);
    assert_each_left(&renumbered, &expected, &context);
}

/// A file added on the merged branch at the path the branch merged into renamed a file to, and
/// renumbered it, merges as it does where the file kept its node ID
/// ([`assert_add_at_a_renumbered_rename`]).
#[tokio::test(flavor = "multi_thread")]
async fn an_add_at_the_path_of_a_renumbered_rename_merges_as_without_renumbering() {
    assert_add_at_a_renumbered_rename(
        "an_add_at_the_path_of_a_renumbered_rename_merges_as_without_renumbering",
        ADD_AT_THE_RENAMED_PATH,
        &["Dir/z.txt"],
        RENAME_TO_THE_ADDED_PATH,
        false,
        |_| {},
    )
    .await;
}

/// The merged branch's add at the renamed path and edit of the old path.
const ADD_AND_EDIT_OF_THE_OLD_PATH: &[Edit] = &[
    Edit::Write("Dir/z.txt", "feature"),
    Edit::Write("Dir/a.txt", "edited"),
];

/// An add at the path of a renumbered rename, with an edit of the old path on the merged branch,
/// pairs the halves and merges as it does where the file kept its node ID
/// ([`assert_add_at_a_renumbered_rename`]).
#[tokio::test(flavor = "multi_thread")]
async fn an_add_and_an_edit_of_the_old_path_merge_against_a_renumbered_rename_as_without_renumbering()
 {
    assert_add_at_a_renumbered_rename(
        "an_add_and_an_edit_of_the_old_path_merge_against_a_renumbered_rename_as_without_renumbering",
        ADD_AND_EDIT_OF_THE_OLD_PATH,
        &["Dir/a.txt", "Dir/z.txt"],
        RENAME_TO_THE_ADDED_PATH,
        true,
        |_| {},
    )
    .await;
}

/// An add at the path of a renumbered rename, with an edit of the old path on the merged branch,
/// pairs the halves and merges as it does where the file kept its node ID also in a merge wide
/// enough that the target's walk is not narrowed to the merged branch's paths
/// ([`assert_add_at_a_renumbered_rename`]).
#[tokio::test(flavor = "multi_thread")]
async fn a_wide_merge_of_an_add_and_an_edit_against_a_renumbered_rename_merges_as_without_renumbering()
 {
    assert_add_at_a_renumbered_rename(
        "a_wide_merge_of_an_add_and_an_edit_against_a_renumbered_rename_merges_as_without_renumbering",
        ADD_AND_EDIT_OF_THE_OLD_PATH,
        &["Dir/a.txt", "Dir/z.txt"],
        RENAME_TO_THE_ADDED_PATH,
        true,
        |instance| write_wide(instance, SOURCE_FILTER_THRESHOLD),
    )
    .await;
}

/// An add at the path of a renumbered rename merges as it does where the file kept its node ID
/// where the branch merged into wrote another file at the old path
/// ([`assert_add_at_a_renumbered_rename`]).
#[tokio::test(flavor = "multi_thread")]
async fn an_add_at_a_renumbered_rename_beside_a_new_file_at_the_old_path_merges_as_without_renumbering()
 {
    assert_add_at_a_renumbered_rename(
        "an_add_at_a_renumbered_rename_beside_a_new_file_at_the_old_path_merges_as_without_renumbering",
        ADD_AT_THE_RENAMED_PATH,
        &["Dir/z.txt"],
        &[
            Edit::Move("Dir/a.txt", "Dir/z.txt"),
            Edit::Write("Dir/a.txt", "another"),
        ],
        false,
        |_| {},
    )
    .await;
}

/// An add at the path of a renumbered rename merges as it does where the file kept its node ID
/// where the branch merged into moved the file out of a directory it deleted
/// ([`assert_add_at_a_renumbered_rename`]).
#[tokio::test(flavor = "multi_thread")]
async fn an_add_at_a_renumbered_rename_out_of_a_deleted_directory_merges_as_without_renumbering() {
    assert_add_at_a_renumbered_rename(
        "an_add_at_a_renumbered_rename_out_of_a_deleted_directory_merges_as_without_renumbering",
        ADD_AT_THE_RENAMED_PATH,
        &["Dir/z.txt"],
        &[
            Edit::Move("Dir/Sub/c.txt", "Dir/z.txt"),
            Edit::Delete("Dir/Sub"),
        ],
        false,
        |_| {},
    )
    .await;
}

/// A file added on the merged branch at the path at which the branch merged into holds a file an
/// earlier merge brought in from a third branch, which moved it there from where the base holds it,
/// conflicts as it does where that merge kept the file's node ID, also where the branch merged into
/// first added a file of its own, so the merge stored the file under another node ID, with no test
/// point armed. Where the merged branch also edits the file at its old path, the halves pair among
/// those set aside, and the merge, resolved as mine and committed, stages, records and lists the
/// file in its history alike. Without that edit the add pairs with nothing, and the two runs leave
/// all of it alike, the file unmoved at its path ([`assert_unmoved`]).
#[tokio::test(flavor = "multi_thread")]
async fn an_add_at_the_path_of_a_file_an_earlier_merge_stored_under_another_node_id_merges_as_without_renumbering()
 {
    const ADDS: [Edit; 1] = [Edit::Write("Dir/g.txt", "main")];
    const EDITS: [Edit; 1] = [Edit::Write("Top.txt", "main")];
    const ADD: &[Edit] = &[Edit::Write("Dir/z.txt", "feature")];
    const ADD_AND_EDIT: &[Edit] = &[
        Edit::Write("Dir/z.txt", "feature"),
        Edit::Write("Dir/f.txt", "edited"),
    ];
    for (feature, conflicts, pairs) in [
        (ADD, &["Dir/z.txt"][..], false),
        (ADD_AND_EDIT, &["Dir/f.txt", "Dir/z.txt"], true),
    ] {
        let mut outcomes = Vec::new();
        for (main, renumbered) in [(&EDITS, false), (&ADDS, true)] {
            let left = run(
                "an_add_at_the_path_of_a_file_an_earlier_merge_stored_under_another_node_id_merges_as_without_renumbering",
                &TREE,
                move |instance| async move {
                    create_branch(&instance, "other").await;
                    let added =
                        commit_edits(&instance, &[Edit::Write("Dir/f.txt", "added")], "Add").await;
                    create_branch(&instance, "feature").await;
                    commit_edits(&instance, feature, "Feature").await;
                    switch_to(&instance, "other").await;
                    commit_edits(&instance, &[Edit::Move("Dir/f.txt", "Dir/z.txt")], "Rename")
                        .await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    commit_edits(&instance, main, "Main").await;
                    assert!(
                        merge_branch(&instance, "other").await,
                        "{main:?}: the earlier merge commits"
                    );
                    let before = current(&instance).await;
                    let base = node_id_at(&instance, added, "Dir/f.txt")
                        .await
                        .expect("the third branch's file");
                    let target = node_id_at(&instance, before, "Dir/z.txt")
                        .await
                        .expect("the merged file");
                    assert_eq!(
                        base != target,
                        renumbered,
                        "{main:?}: the base holds the file at {base}, the branch merged into at {target}"
                    );
                    let left =
                        resolved_as_mine(&instance, before, Stopping::Merge, conflicts, "Dir/z.txt")
                            .await;
                    at_paths(left, &["Dir/f.txt", "Dir/z.txt"])
                },
            )
            .await;
            outcomes.push(left);
        }
        let context = format!("{feature:?}");
        let expected = expected_of(&outcomes[0], conflicts, pairs, "Dir/z.txt", &context);
        assert_eq!(outcomes[1], expected, "{context}: renumbered against kept");
    }
}

/// A file a cherry-picked revision adds at the path at which the current branch holds a file that
/// the picked revision's parent holds at another path picks as it does where the parent holds the
/// file under the current branch's node ID, also where an earlier merge stored it under another,
/// with no test point armed: main adds `Dir/f.txt`; the feature branch, made before, adds a file of
/// its own, so its merge of main stores the file under another node ID, or edits one, so the merge
/// keeps it, renames the file to `Dir/q.txt`, and adds a new `Dir/f.txt`, which main cherry-picks.
/// It conflicts where the cherry-pick with the node ID kept does. Where the picked revision also
/// edits `Dir/q.txt`, the halves pair among those set aside, and the cherry-pick, resolved as mine
/// and committed, stages, records and lists the file in its history alike. Without that edit the
/// add pairs with nothing, and the two runs leave all of it alike, the file unmoved at its path
/// ([`assert_unmoved`]), also where main edits the file after the feature branch merged it.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_picked_add_at_the_path_of_a_file_an_earlier_merge_stored_under_another_node_id_picks_as_without_renumbering()
 {
    const ADDS: [Edit; 1] = [Edit::Write("Dir/g.txt", "feature")];
    const EDITS: [Edit; 1] = [Edit::Write("Top.txt", "feature")];
    const ADD: &[Edit] = &[Edit::Write("Dir/f.txt", "picked")];
    const ADD_AND_EDIT: &[Edit] = &[
        Edit::Write("Dir/f.txt", "picked"),
        Edit::Write("Dir/q.txt", "edited"),
    ];
    for (picked, edited, conflicts, pairs) in [
        (ADD, false, &["Dir/f.txt"][..], false),
        (ADD, true, &["Dir/f.txt"], false),
        (ADD_AND_EDIT, false, &["Dir/f.txt", "Dir/q.txt"], true),
    ] {
        let mut outcomes = Vec::new();
        for (first, renumbered) in [(&EDITS, false), (&ADDS, true)] {
            let left = run(
                "a_cherry_picked_add_at_the_path_of_a_file_an_earlier_merge_stored_under_another_node_id_picks_as_without_renumbering",
                &TREE,
                move |instance| async move {
                    create_branch(&instance, "feature").await;
                    commit_edits(&instance, first, "First").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let added =
                        commit_edits(&instance, &[Edit::Write("Dir/f.txt", "main")], "Add").await;
                    switch_to(&instance, "feature").await;
                    assert!(
                        merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await,
                        "{first:?}: the earlier merge commits"
                    );
                    let merged = current(&instance).await;
                    let on_main = node_id_at(&instance, added, "Dir/f.txt")
                        .await
                        .expect("main's file");
                    let on_feature = node_id_at(&instance, merged, "Dir/f.txt")
                        .await
                        .expect("the merged file");
                    assert_eq!(
                        on_main != on_feature,
                        renumbered,
                        "{first:?}: main holds the file at {on_main}, the feature branch at {on_feature}"
                    );
                    commit_edits(&instance, &[Edit::Move("Dir/f.txt", "Dir/q.txt")], "Rename")
                        .await;
                    let pick = commit_edits(&instance, picked, "Add again").await;
                    switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                    let before = if edited {
                        commit_edits(&instance, &[Edit::Write("Dir/f.txt", "edited")], "Edit")
                            .await
                    } else {
                        current(&instance).await
                    };
                    let left = resolved_as_mine(
                        &instance,
                        before,
                        Stopping::CherryPick(pick),
                        conflicts,
                        "Dir/f.txt",
                    )
                    .await;
                    at_paths(left, &["Dir/f.txt", "Dir/q.txt"])
                },
            )
            .await;
            outcomes.push(left);
        }
        let context = format!("{picked:?} main edits after the merge {edited}");
        let expected = expected_of(&outcomes[0], conflicts, pairs, "Dir/f.txt", &context);
        assert_eq!(outcomes[1], expected, "{context}: renumbered against kept");
    }
}

/// A revert of a delete onto a branch that then renamed another file to the deleted path, and
/// renumbered it, adds the deleted file back against the rename as it does where the file kept its
/// node ID: it conflicts where that revert does. Where the reverted revision also edited the
/// renamed file at its old path, the halves pair among those set aside, and the revert, resolved as
/// mine and committed, stages, records and lists the file in its history alike. Without that edit
/// the add pairs with nothing, and the two runs leave all of it alike, the file unmoved at its path
/// ([`assert_unmoved`]).
#[tokio::test(flavor = "multi_thread")]
async fn a_reverted_delete_at_the_path_of_a_renumbered_rename_reverts_as_without_renumbering() {
    const DELETE: &[Edit] = &[Edit::Delete("Dir/b.txt")];
    const DELETE_AND_EDIT: &[Edit] = &[
        Edit::Delete("Dir/b.txt"),
        Edit::Write("Dir/a.txt", "edited"),
    ];
    for (reverted, conflicts, pairs) in [
        (DELETE, &["Dir/b.txt"][..], false),
        (DELETE_AND_EDIT, &["Dir/a.txt", "Dir/b.txt"], true),
    ] {
        let (kept, renumbered) = renumbered_runs(
            "a_reverted_delete_at_the_path_of_a_renumbered_rename_reverts_as_without_renumbering",
            "Dir/b.txt",
            &TARGETS,
            move |instance, renumberings| async move {
                let deleted = commit_edits(&instance, reverted, "Delete").await;
                let before = commit_renumbered(
                    &instance,
                    &[Edit::Move("Dir/a.txt", "Dir/b.txt")],
                    "Rename",
                    renumberings,
                )
                .await;
                resolved_as_mine(
                    &instance,
                    before,
                    Stopping::Revert(deleted),
                    conflicts,
                    "Dir/b.txt",
                )
                .await
            },
        )
        .await;
        let context = format!("{reverted:?}");
        let expected = expected_of(&kept, conflicts, pairs, "Dir/b.txt", &context);
        assert_each_left(&renumbered, &expected, &context);
    }
}

/// The search for the other half of a half set aside, where the branch merged into renamed a file
/// the merged branch edited and renumbered it, checks for a cancel before it pairs the halves set
/// aside, once the extra walk found the other half, and before it joins the half: the sites in
/// `revision.rs` at which the diff checks and the same diff with the file's node ID kept doesn't,
/// each once. The 3-way diff stopped at each of those checks fails as cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn the_search_for_a_half_set_aside_stops_at_each_of_its_cancel_checks() {
    let kept_sites = Arc::new(parking_lot::Mutex::new(Vec::new()));
    for renumberings in [
        Vec::new(),
        renaming("Dir/z.txt", RenumberTarget::FreshBlock),
    ] {
        let kept_sites = kept_sites.clone();
        run(
            "the_search_for_a_half_set_aside_stops_at_each_of_its_cancel_checks",
            &TREE,
            move |instance| async move {
                let renumbered = !renumberings.is_empty();
                let (first, feature, main) = branches(
                    &instance,
                    &[Edit::Write("Dir/a.txt", "edited")],
                    &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                    renumberings,
                )
                .await;
                let diff_in_call = async |call| {
                    LORE_CONTEXT
                        .scope(
                            cancellable_test_execution(call),
                            diff3_collect(instance.repository.clone(), first, feature, main, None, false),
                        )
                        .await
                };
                let call = Cancellation::new();
                let counting = test_util::start_sweep(&call, 0);
                let counted = diff_in_call(call).await;
                test_util::end_sweep(&counting);
                assert!(counted.is_ok(), "{counted:?}");
                let sites: Vec<_> = counting
                    .sites()
                    .into_iter()
                    .filter(|site| {
                        Path::new(site.file()).ends_with(Path::new("src").join("revision.rs"))
                    })
                    .collect();
                if !renumbered {
                    *kept_sites.lock() = sites;
                    return;
                }
                let kept = kept_sites.lock().clone();
                let mut added: Vec<_> = sites
                    .iter()
                    .copied()
                    .filter(|site| !kept.contains(site))
                    .collect();
                added.sort_unstable_by_key(|site| site.line());
                let checked = added.len();
                added.dedup();
                assert_eq!(
                    (added.len(), checked),
                    (3, 3),
                    "a check before the pairing, after the walk found the other half and before the join, each once: {added:?}"
                );
                for site in added {
                    let call = Cancellation::new();
                    let stopping = test_util::start_sweep_at(&call, site);
                    let stopped = diff_in_call(call).await;
                    test_util::end_sweep(&stopping);
                    assert!(
                        stopped.as_ref().is_err_and(|err| err.is_cancelled()),
                        "{site}: {stopped:?}"
                    );
                    assert_eq!(stopping.stopped_at(), Some(site));
                }
            },
        )
        .await;
    }
}

/// An add on both branches that pairs with no other half set aside runs no extra walk, whether the
/// branch merged into added the file and left it, edited it after adding it, or renamed another
/// file onto the add's path and renumbered it. Both branches also edit `Dir/a.txt`, so each diff
/// walks a file's history, and the 3-way diff of each checks for a cancel at the same sites in
/// `revision.rs`. A delete of a file the merged branch edited, set aside beside the plain add, runs
/// the extra walk to its end, and checks at one site more, after the walk, at which the diff stops
/// when cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn an_add_on_both_branches_runs_no_extra_walk() {
    /// A merge whose 3-way diff the test sweeps: its name, the feature branch's edits and main's,
    /// whether main renumbers the file it renames to `Dir/z.txt`, whether it edits `Dir/n.txt` in a
    /// later revision, and the number of conflicts.
    struct Case {
        name: &'static str,
        feature: &'static [Edit],
        main: &'static [Edit],
        renumbered: bool,
        edited: bool,
        conflicts: usize,
    }
    const ADD: &[Edit] = &[
        Edit::Write("Dir/n.txt", "feature"),
        Edit::Write("Dir/a.txt", "feature"),
    ];
    const ADD_ON_MAIN: &[Edit] = &[
        Edit::Write("Dir/n.txt", "main"),
        Edit::Write("Dir/a.txt", "main"),
    ];
    const CASES: [Case; 4] = [
        Case {
            name: "a plain add",
            feature: ADD,
            main: ADD_ON_MAIN,
            renumbered: false,
            edited: false,
            conflicts: 2,
        },
        Case {
            name: "an add edited after",
            feature: ADD,
            main: ADD_ON_MAIN,
            renumbered: false,
            edited: true,
            conflicts: 2,
        },
        Case {
            name: "an add against a renumbered rename",
            feature: &[
                Edit::Write("Dir/z.txt", "feature"),
                Edit::Write("Dir/a.txt", "feature"),
            ],
            main: &[
                Edit::Move("Dir/b.txt", "Dir/z.txt"),
                Edit::Write("Dir/a.txt", "main"),
            ],
            renumbered: true,
            edited: false,
            conflicts: 2,
        },
        Case {
            name: "a plain add and a delete",
            feature: &[
                Edit::Write("Dir/n.txt", "feature"),
                Edit::Write("Dir/a.txt", "feature"),
                Edit::Write("Dir/b.txt", "feature"),
            ],
            main: &[
                Edit::Write("Dir/n.txt", "main"),
                Edit::Write("Dir/a.txt", "main"),
                Edit::Delete("Dir/b.txt"),
            ],
            renumbered: false,
            edited: false,
            conflicts: 3,
        },
    ];
    let site_lists = Arc::new(parking_lot::Mutex::new(Vec::new()));
    for (index, case) in CASES.iter().enumerate() {
        let site_lists = site_lists.clone();
        run(
            "an_add_on_both_branches_runs_no_extra_walk",
            &TREE,
            move |instance| async move {
                let (first, feature, mut main) = branches(
                    &instance,
                    case.feature,
                    case.main,
                    if case.renumbered {
                        renaming("Dir/z.txt", RenumberTarget::FreshBlock)
                    } else {
                        Vec::new()
                    },
                )
                .await;
                if case.edited {
                    main = commit_edits(&instance, &[Edit::Write("Dir/n.txt", "edited")], "Edit")
                        .await;
                }
                let diff_in_call = async |call| {
                    LORE_CONTEXT
                        .scope(
                            cancellable_test_execution(call),
                            diff3_collect(
                                instance.repository.clone(),
                                first,
                                feature,
                                main,
                                None,
                                false,
                            ),
                        )
                        .await
                };
                let call = Cancellation::new();
                let counting = test_util::start_sweep(&call, 0);
                let diff = diff_in_call(call).await;
                test_util::end_sweep(&counting);
                let diff = diff.expect("the 3-way diff");
                assert_eq!(
                    diff.conflicts.len(),
                    case.conflicts,
                    "{}: {diff:?}",
                    case.name
                );
                let mut sites: Vec<_> = counting
                    .sites()
                    .into_iter()
                    .filter(|site| {
                        Path::new(site.file()).ends_with(Path::new("src").join("revision.rs"))
                    })
                    .collect();
                sites.sort_unstable_by_key(|site| site.line());
                sites.dedup();
                if index < CASES.len() - 1 {
                    site_lists.lock().push(sites);
                    return;
                }
                let adds = site_lists.lock().clone();
                for (other, add) in CASES.iter().zip(&adds).skip(1) {
                    assert_eq!(*add, adds[0], "{} against {}", other.name, CASES[0].name);
                }
                assert!(
                    adds[0].iter().all(|site| sites.contains(site)),
                    "the plain add's sites {:?} among those with a delete {sites:?}",
                    adds[0]
                );
                let added: Vec<_> = sites
                    .into_iter()
                    .filter(|site| !adds[0].contains(site))
                    .collect();
                let [walk_ended] = added[..] else {
                    panic!("the check after the extra walk alone: {added:?}");
                };
                let call = Cancellation::new();
                let stopping = test_util::start_sweep_at(&call, walk_ended);
                let stopped = diff_in_call(call).await;
                test_util::end_sweep(&stopping);
                assert!(
                    stopped.as_ref().is_err_and(|err| err.is_cancelled()),
                    "{walk_ended}: {stopped:?}"
                );
                assert_eq!(stopping.stopped_at(), Some(walk_ended));
            },
        )
        .await;
    }
}

/// The extra walk enters a directory the branch merged into deleted only where a half it searches
/// for is a delete. Main deletes `Deep`, which holds 64 directories with a file in each: the extra
/// walk of a 3-way diff that searches for the other half of a delete of a file the merged branch
/// edited, an add, takes one change more than where main keeps `Deep`, the directory as a whole,
/// and the walk that also searches for the other half of main's add at the path the merged branch
/// moved a file to, a delete, takes the directory and the 128 nodes below it more.
#[tokio::test(flavor = "multi_thread")]
async fn the_extra_walk_enters_a_deleted_directory_only_where_it_searches_for_a_delete() {
    const DEEP_DIRECTORIES: u64 = 64;
    const EDIT: Edit = Edit::Write("Dir/a.txt", "feature");
    const DELETE: Edit = Edit::Delete("Dir/a.txt");
    const MOVE: Edit = Edit::Move("Dir/b.txt", "Dir/n.txt");
    const ADD: Edit = Edit::Write("Dir/n.txt", "main");
    const DELETE_DEEP: Edit = Edit::Delete("Deep");
    let mut counts = [0u64; 4];
    for (count, (feature, main)) in counts.iter_mut().zip([
        (&[EDIT][..], &[DELETE][..]),
        (&[EDIT], &[DELETE, DELETE_DEEP]),
        (&[EDIT, MOVE], &[DELETE, ADD]),
        (&[EDIT, MOVE], &[DELETE, ADD, DELETE_DEEP]),
    ]) {
        *count = run(
            "the_extra_walk_enters_a_deleted_directory_only_where_it_searches_for_a_delete",
            &TREE,
            move |instance| async move {
                for index in 0..DEEP_DIRECTORIES {
                    write(&instance, &format!("Deep/{index}/file.txt"), "deep");
                }
                let first = commit_edits(&instance, &[], "Deep").await;
                let (_, feature_revision, main_revision) =
                    branches(&instance, feature, main, Vec::new()).await;
                count_extra_walk_changes(instance.repository.id);
                let diff = diff3_collect(
                    instance.repository.clone(),
                    first,
                    feature_revision,
                    main_revision,
                    None,
                    false,
                )
                .await;
                let taken = take_extra_walk_changes(instance.repository.id);
                assert!(diff.is_ok(), "{feature:?} {main:?}: {diff:?}");
                taken.expect("the count stays armed")
            },
        )
        .await;
    }
    let [
        add_wanted,
        add_wanted_deep,
        delete_wanted,
        delete_wanted_deep,
    ] = counts;
    assert_eq!(
        add_wanted_deep,
        add_wanted + 1,
        "an add wanted: {add_wanted} changes, {add_wanted_deep} with Deep deleted"
    );
    assert_eq!(
        delete_wanted_deep,
        delete_wanted + 1 + 2 * DEEP_DIRECTORIES,
        "a delete wanted: {delete_wanted} changes, {delete_wanted_deep} with Deep deleted"
    );
}

/// The extra walk stops once it found every half it searches for: of an edit merged into a branch
/// that renamed the file to `Dir/z.txt`, renumbered it and added 64 files beside it, the extra walk,
/// which finds the rename's add, takes fewer than the branch's 66 changes.
#[tokio::test(flavor = "multi_thread")]
async fn the_extra_walk_stops_once_it_found_every_half_it_searches_for() {
    const BESIDE: u64 = 64;
    let taken = run(
        "the_extra_walk_stops_once_it_found_every_half_it_searches_for",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            create_branch(&instance, "feature").await;
            let feature =
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "feature")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            for index in 0..BESIDE {
                write(&instance, &format!("Dir/added{index:02}.txt"), "added");
            }
            let main = commit_renumbered(
                &instance,
                &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                "Main",
                renaming("Dir/z.txt", RenumberTarget::FreshBlock),
            )
            .await;
            count_extra_walk_changes(instance.repository.id);
            let diff = diff3_collect(
                instance.repository.clone(),
                first,
                feature,
                main,
                None,
                false,
            )
            .await;
            let taken = take_extra_walk_changes(instance.repository.id);
            let diff = diff.expect("the 3-way diff");
            assert!(diff.conflicts.is_empty(), "{:?}", diff.conflicts);
            taken.expect("the count stays armed")
        },
    )
    .await;
    assert!(
        (1..BESIDE + 2).contains(&taken),
        "the extra walk takes {taken} of the branch's {} changes",
        BESIDE + 2
    );
}

/// Halves of several kinds set aside in one merge each keep their own answer, as where the renamed
/// file kept its node ID: in the order they are set aside, a delete of a file the merged branch
/// edited, which pairs with nothing, the delete of a file the merged branch edited and the branch
/// merged into renamed and renumbered, which the extra walk pairs with the rename's add, and a
/// plain add against an add, whose other half the extra walk doesn't search for. The edit follows
/// the rename, and the merge conflicts at the other two paths and, resolved as mine and committed,
/// stages, records and lists the renamed file in its history alike.
#[tokio::test(flavor = "multi_thread")]
async fn halves_of_several_kinds_set_aside_in_one_merge_merge_as_without_renumbering() {
    const CONFLICTS: [&str; 2] = ["Dir/a.txt", "Dir/n.txt"];
    let kept = renumbered_as_kept(
        "halves_of_several_kinds_set_aside_in_one_merge_merge_as_without_renumbering",
        "Dir/y.txt",
        &TARGETS,
        |instance, renumberings| async move {
            let (_, _, before) = branches(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "edited"),
                    Edit::Write("Dir/b.txt", "edited"),
                    Edit::Write("Dir/n.txt", "feature"),
                ],
                &[
                    Edit::Delete("Dir/a.txt"),
                    Edit::Move("Dir/b.txt", "Dir/y.txt"),
                    Edit::Write("Dir/n.txt", "main"),
                ],
                renumberings,
            )
            .await;
            resolved_as_mine(&instance, before, Stopping::Merge, &CONFLICTS, "Dir/y.txt").await
        },
    )
    .await;
    assert!(!kept.staged.committed, "{:?}", kept.staged);
    assert_eq!(
        kept.staged
            .staged
            .as_ref()
            .map(|(conflicts, _)| conflicts.as_slice()),
        Some(CONFLICTS.map(String::from).as_slice()),
        "{:?}",
        kept.staged
    );
    assert_eq!(
        kept.tree.get("Dir/y.txt").map(Vec::as_slice),
        Some(b"edited".as_slice()),
        "the edit follows the rename"
    );
}

/// An edit cherry-picked onto a branch that renamed the file and renumbered it follows the rename,
/// with no conflict, as a merge of it does.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_picked_edit_follows_a_rename_whose_file_took_another_node_id() {
    run(
        "a_cherry_picked_edit_follows_a_rename_whose_file_took_another_node_id",
        &TREE,
        |instance| async move {
            let (_, edit, _) = branches(
                &instance,
                &[Edit::Write("Dir/a.txt", "edited")],
                &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                renaming("Dir/z.txt", RenumberTarget::FreshBlock),
            )
            .await;
            cherry_pick(&instance, edit, "Pick").await;
            assert_eq!(working_tree(&instance.path), renamed_tree("edited"));
        },
    )
    .await;
}

/// An edit, or a delete, of a file merged into a branch that moved the file onto the path of a
/// file it deleted, and renumbered it, merges as it does where the file kept its node ID: the
/// target's walk reports the path the file moved onto as kept with another file there, which pairs
/// with the delete at the path the file left by the file's ID. The edit follows the move, and the
/// merge commits it at the path the file moved onto; the delete conflicts with the move there, and
/// the merge stages the conflict.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_against_a_renumbered_move_onto_a_deleted_files_path_merges_as_without_renumbering()
 {
    type Case = ([Edit; 1], bool, &'static str, &'static [&'static str]);
    const CASES: [Case; 2] = [
        ([Edit::Write("Dir/a.txt", "edited")], true, "edited", &[]),
        (
            [Edit::Delete("Dir/a.txt")],
            false,
            "Dir/a.txt",
            &["Dir/b.txt"],
        ),
    ];
    for (feature, committed, b_txt, conflicts) in CASES {
        let kept = renumbered_as_kept(
            "a_change_against_a_renumbered_move_onto_a_deleted_files_path_merges_as_without_renumbering",
            "Dir/b.txt",
            &[RenumberTarget::FreshBlock],
            move |instance, renumberings| async move {
                merged(
                    instance,
                    &feature,
                    &[
                        Edit::Delete("Dir/b.txt"),
                        Edit::Move("Dir/a.txt", "Dir/b.txt"),
                    ],
                    renumberings,
                )
                .await
            },
        )
        .await;
        assert_eq!(kept.committed, committed, "{feature:?}: {kept:?}");
        assert_eq!(
            kept.tree.get("Dir/b.txt").map(Vec::as_slice),
            Some(b_txt.as_bytes()),
            "{feature:?}: {kept:?}"
        );
        assert_eq!(
            kept.staged
                .as_ref()
                .map_or(&[][..], |(staged, _)| staged.as_slice()),
            conflicts,
            "{feature:?}: {kept:?}"
        );
    }
}

/// A delete of a file merged into a branch that moved the file onto the path of a file of the same
/// content, which it deleted, and renumbered it, conflicts as it does where the file kept its node
/// ID, in a merge of a branch that adds [`SOURCE_FILTER_THRESHOLD`] files beside it in directories
/// of their own: with those directories, the merged branch's changes number more than the
/// threshold, so the target's walk is not narrowed to their paths. That walk reports the path the
/// file moved onto as kept with only its file ID changed, which the join leaves out, and the extra
/// walk pairs it with the delete by the file's ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_against_a_renumbered_move_onto_a_like_files_path_conflicts_in_a_wide_merge() {
    let kept = renumbered_as_kept(
        "a_delete_against_a_renumbered_move_onto_a_like_files_path_conflicts_in_a_wide_merge",
        "Dir/b.txt",
        &[RenumberTarget::FreshBlock],
        |instance, renumberings| async move {
            commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "alike"),
                    Edit::Write("Dir/b.txt", "alike"),
                ],
                "Alike",
            )
            .await;
            create_branch(&instance, "feature").await;
            write_wide(&instance, SOURCE_FILTER_THRESHOLD);
            commit_edits(&instance, &[Edit::Delete("Dir/a.txt")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let before = commit_renumbered(
                &instance,
                &[
                    Edit::Delete("Dir/b.txt"),
                    Edit::Move("Dir/a.txt", "Dir/b.txt"),
                ],
                "Main",
                renumberings,
            )
            .await;
            let merged = try_merge_branch(&instance, "feature").await;
            assert!(merged.is_ok(), "{merged:?}");
            let mut left = outcome(&instance, before).await;
            left.tree.retain(|path, _| path.starts_with("Dir/"));
            left
        },
    )
    .await;
    assert!(
        !kept.committed,
        "the delete conflicts with the move: {:?}",
        kept.staged
    );
}

/// An edit merged into a branch that renamed the file to a path the merged branch doesn't change,
/// and renumbered it, follows the rename with no conflict, in a merge of the edit alone and in one
/// of [`SOURCE_FILTER_THRESHOLD`] more files, whose 3-way diff walks the target unscoped and drops
/// the add at the new path, outside the merged branch's paths. In both, the extra walk covers the
/// diff's whole scope and finds the add by the file's ID, and both merges record the same outside
/// `Wide/`.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_follows_a_renumbered_rename_out_of_the_merged_branchs_paths_in_a_narrow_and_a_wide_merge()
 {
    let mut recorded = Vec::new();
    for wide in [false, true] {
        let (left, outside_wide) = run(
            "an_edit_follows_a_renumbered_rename_out_of_the_merged_branchs_paths_in_a_narrow_and_a_wide_merge",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                if wide {
                    write_wide(&instance, SOURCE_FILTER_THRESHOLD);
                }
                commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Feature").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let before = commit_renumbered(
                    &instance,
                    &[Edit::Move("Dir/a.txt", "Dir/z.txt")],
                    "Main",
                    renaming("Dir/z.txt", RenumberTarget::FreshBlock),
                )
                .await;
                let merged = try_merge_branch(&instance, "feature").await;
                assert!(merged.is_ok(), "wide {wide}: {merged:?}");
                let mut left = outcome(&instance, before).await;
                left.tree.retain(|path, _| !path.starts_with("Wide/"));
                let merged = current(&instance).await;
                let delta = delta(&instance, merged).await;
                (left, recorded_outside_wide(&instance, merged, &delta).await)
            },
        )
        .await;
        assert!(
            left.committed,
            "wide {wide}: {:?}",
            left.staged.map(|(conflicts, _)| conflicts)
        );
        assert_eq!(left.tree, renamed_tree("edited"), "wide {wide}");
        recorded.push(outside_wide);
    }
    assert_eq!(recorded[1], recorded[0], "wide against narrow");
}

/// Edits of one file on both branches, where one branch renamed the file, or its directory: the
/// feature branch's edits, main's, and the path of the file that main renumbers. Main renames the
/// file, or its directory, in the first two, and the feature branch renames it, or renames its
/// directory only in case, in the other two.
const EDITED_WHERE_ONE_RENAMED: [(&[Edit], &[Edit], &str); 4] = [
    (
        &[Edit::Write("Dir/a.txt", "feature")],
        &[
            Edit::Move("Dir/a.txt", "Dir/z.txt"),
            Edit::Write("Dir/z.txt", "main"),
        ],
        "Dir/z.txt",
    ),
    (
        &[Edit::Write("Dir/Sub/c.txt", "feature")],
        &[
            Edit::Move("Dir/Sub", "Dir/Zub"),
            Edit::Write("Dir/Zub/c.txt", "main"),
        ],
        "Dir/Zub/c.txt",
    ),
    (
        &[
            Edit::Move("Dir/a.txt", "Dir/z.txt"),
            Edit::Write("Dir/z.txt", "feature"),
        ],
        &[Edit::Write("Dir/a.txt", "main")],
        "Dir/a.txt",
    ),
    (
        &[
            Edit::Move("Dir/Sub", "Dir/sub"),
            Edit::Write("Dir/sub/c.txt", "feature"),
        ],
        &[Edit::Write("Dir/Sub/c.txt", "main")],
        "Dir/Sub/c.txt",
    ),
];

/// Edits of one file on both branches, where the branch merged into renamed the file, or its
/// directory, and renumbered it, conflict as they do where the file kept its node ID; and so do an
/// edit and a rename, or a case-only rename of the file's directory, merged into a branch that
/// edited the file and renumbered it.
#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_branches_conflict_as_without_renumbering_where_one_renamed() {
    for (feature, main, renumbered) in EDITED_WHERE_ONE_RENAMED {
        let kept = renumbered_as_kept(
            "edits_on_both_branches_conflict_as_without_renumbering_where_one_renamed",
            renumbered,
            &TARGETS,
            move |instance, renumberings| merged(instance, feature, main, renumberings),
        )
        .await;
        assert!(!kept.committed, "{feature:?} into {main:?}: {kept:?}");
        assert!(
            kept.staged
                .as_ref()
                .is_some_and(|(conflicts, _)| conflicts.len() == 1),
            "{feature:?} into {main:?}: {kept:?}"
        );
    }
}

/// What a merge left once its one conflict was resolved and the merge committed: the working tree,
/// the files the merge revision holds, the entries its delta records, sorted, as
/// [`delta_entries`] gives them, and the history of each file it holds, with its path.
#[derive(Debug, PartialEq)]
struct ResolvedConflict {
    tree: BTreeMap<String, Vec<u8>>,
    files: Vec<String>,
    recorded: Vec<(u16, String, u16, bool)>,
    histories: Vec<(String, Vec<HistoryEntry>)>,
}

/// Edits of one file on both branches, where one branch renamed the file, or the branch merged
/// into renamed its directory, to another name, and the branch merged into renumbered the file,
/// resolve as they do where the file kept its node ID: the resolve as mine, as theirs, or as the
/// working tree holds it after an edit by hand goes through, and, committed, the merge leaves the
/// same working tree and files, records the same delta, and lists the same history for each file.
#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_branches_resolve_as_without_renumbering_where_one_renamed() {
    for &(feature, main, renumbered) in &EDITED_WHERE_ONE_RENAMED[..3] {
        for side in [Some(Side::Mine), Some(Side::Theirs), None] {
            renumbered_as_kept(
                "edits_on_both_branches_resolve_as_without_renumbering_where_one_renamed",
                renumbered,
                &TARGETS,
                move |instance, renumberings| async move {
                    let (_, _, before) = branches(&instance, feature, main, renumberings).await;
                    let merged = try_merge_branch(&instance, "feature").await;
                    assert!(merged.is_ok(), "{merged:?}");
                    let (conflicts, _) = outcome(&instance, before)
                        .await
                        .staged
                        .expect("the merge stays pending");
                    let [conflict] = conflicts.as_slice() else {
                        panic!("{feature:?} into {main:?}: {conflicts:?}");
                    };
                    if let Some(side) = side {
                        try_resolve_to(&instance, &[conflict], side)
                            .await
                            .expect("the resolve goes through");
                    } else {
                        write(&instance, conflict, "by hand");
                        try_resolve_plainly(&instance, &[conflict])
                            .await
                            .expect("the resolve goes through");
                    }
                    let committed = commit(&instance, "Resolved")
                        .await
                        .expect("the resolved merge commits");
                    let held = nodes(&instance, committed).await;
                    let mut recorded = delta_entries(&instance, committed).await;
                    recorded.sort();
                    let mut histories = Vec::new();
                    for (path, node) in &held {
                        if node.is_file() {
                            let history = file_history(&instance, committed, path).await;
                            histories.push((path.clone(), history));
                        }
                    }
                    histories.sort_by(|(path, _), (other, _)| path.cmp(other));
                    ResolvedConflict {
                        tree: working_tree(&instance.path),
                        files: held_among(&held).1,
                        recorded,
                        histories,
                    }
                },
            )
            .await;
        }
    }
}

/// Edits of one file on both branches, where the branch merged into renamed the file, or its
/// directory, only in case and renumbered it, conflict as they do where the file kept its node ID,
/// and keep both spellings, which only a case-sensitive file system holds.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn edits_on_both_branches_conflict_as_without_renumbering_where_one_renamed_in_case() {
    type Case = (&'static [Edit], &'static [Edit], &'static str);
    const CASES: [Case; 2] = [
        (
            &[Edit::Write("Dir/a.txt", "feature")],
            &[
                Edit::Move("Dir/a.txt", "Dir/A.txt"),
                Edit::Write("Dir/A.txt", "main"),
            ],
            "Dir/A.txt",
        ),
        (
            &[Edit::Write("Dir/Sub/c.txt", "feature")],
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Write("Dir/sub/c.txt", "main"),
            ],
            "Dir/sub/c.txt",
        ),
    ];
    for (feature, main, renumbered) in CASES {
        let kept = renumbered_as_kept(
            "edits_on_both_branches_conflict_as_without_renumbering_where_one_renamed_in_case",
            renumbered,
            &TARGETS,
            move |instance, renumberings| merged(instance, feature, main, renumberings),
        )
        .await;
        assert!(!kept.committed, "{feature:?} into {main:?}: {kept:?}");
    }
}

/// An edit merged into a branch that renamed the file, or a directory above it, only in case and
/// renumbered the file follows the rename as it does where the file kept its node ID; and a
/// case-only rename of the file or a directory above it, alone or with an edit, merged into a
/// branch that edited the file, or changed nothing in it, and renumbered it, merges as it does
/// where the file kept its node ID.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_against_a_case_only_rename_merges_as_without_renumbering() {
    type Case = (&'static [Edit], &'static [Edit], &'static str);
    const CASES: [Case; 9] = [
        (
            &[Edit::Write("Dir/a.txt", "edited")],
            &[Edit::Move("Dir/a.txt", "Dir/A.txt")],
            "Dir/A.txt",
        ),
        (
            &[Edit::Write("Dir/Sub/c.txt", "edited")],
            &[Edit::Move("Dir/Sub", "Dir/sub")],
            "Dir/sub/c.txt",
        ),
        (
            &[Edit::Move("Dir/a.txt", "Dir/A.txt")],
            &[Edit::Write("Dir/a.txt", "edited")],
            "Dir/a.txt",
        ),
        (
            &[Edit::Move("Dir/Sub", "Dir/sub")],
            &[Edit::Write("Dir/Sub/c.txt", "edited")],
            "Dir/Sub/c.txt",
        ),
        (
            &[Edit::Move("Dir/Sub", "Dir/sub")],
            &[Edit::Write("Top.txt", "main")],
            "Dir/Sub/c.txt",
        ),
        (
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Write("Dir/sub/c.txt", "edited"),
            ],
            &[Edit::Write("Top.txt", "main")],
            "Dir/Sub/c.txt",
        ),
        (
            &[Edit::Write("Dir/Sub/c.txt", "edited")],
            &[Edit::Move("Dir", "dir")],
            "dir/Sub/c.txt",
        ),
        (
            &[Edit::Move("Dir", "dir")],
            &[Edit::Write("Dir/Sub/c.txt", "edited")],
            "Dir/Sub/c.txt",
        ),
        (
            &[Edit::Move("Dir", "dir"), Edit::Move("dir/Sub", "dir/sub")],
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Write("Dir/sub/c.txt", "main"),
            ],
            "Dir/sub/c.txt",
        ),
    ];
    for (feature, main, renumbered) in CASES {
        let kept = renumbered_as_kept(
            "an_edit_against_a_case_only_rename_merges_as_without_renumbering",
            renumbered,
            &TARGETS,
            move |instance, renumberings| merged(instance, feature, main, renumberings),
        )
        .await;
        assert!(kept.committed, "{feature:?} into {main:?}: {kept:?}");
    }
}

/// A delete or a replacement of a file below a case-only rename of its directory, merged into a
/// branch that edited the file and renumbered it, conflicts as it does where the file kept its
/// node ID; and so do a delete merged into a branch that renamed the directory only in case and
/// edited the renumbered file, and edits on both branches below the same case-only rename.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_below_a_case_only_rename_conflicts_as_without_renumbering() {
    type Case = (&'static [Edit], &'static [Edit], &'static str);
    const CASES: [Case; 5] = [
        (
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Delete("Dir/sub/c.txt"),
            ],
            &[Edit::Write("Dir/Sub/c.txt", "edited")],
            "Dir/Sub/c.txt",
        ),
        (
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Delete("Dir/sub/c.txt"),
                Edit::Write("Dir/sub/c.txt", "new"),
            ],
            &[Edit::Write("Dir/Sub/c.txt", "edited")],
            "Dir/Sub/c.txt",
        ),
        (
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Delete("Dir/sub/c.txt"),
                Edit::Move("Dir/a.txt", "Dir/sub/c.txt"),
            ],
            &[Edit::Write("Dir/Sub/c.txt", "edited")],
            "Dir/Sub/c.txt",
        ),
        (
            &[Edit::Delete("Dir/Sub/c.txt")],
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Write("Dir/sub/c.txt", "main"),
            ],
            "Dir/sub/c.txt",
        ),
        (
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Write("Dir/sub/c.txt", "feature"),
            ],
            &[
                Edit::Move("Dir/Sub", "Dir/sub"),
                Edit::Write("Dir/sub/c.txt", "main"),
            ],
            "Dir/sub/c.txt",
        ),
    ];
    for (feature, main, renumbered) in CASES {
        let kept = renumbered_as_kept(
            "a_change_below_a_case_only_rename_conflicts_as_without_renumbering",
            renumbered,
            &TARGETS,
            move |instance, renumberings| merged(instance, feature, main, renumberings),
        )
        .await;
        assert!(!kept.committed, "{feature:?} into {main:?}: {kept:?}");
        assert_eq!(
            kept.staged.map(|(conflicts, _)| conflicts),
            Some(vec!["Dir/sub/c.txt".to_string()]),
            "{feature:?} into {main:?}"
        );
    }
}

/// A revert of an edit onto a branch that later renamed the file, or its directory, to another
/// name or one differing only in case, and renumbered it, takes the edit back where the rename put
/// the file, as it does where the file kept its node ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_of_an_edit_follows_a_rename_whose_file_took_another_node_id() {
    const CASES: [(&str, Edit, &str); 4] = [
        (
            "Dir/a.txt",
            Edit::Move("Dir/a.txt", "Dir/z.txt"),
            "Dir/z.txt",
        ),
        (
            "Dir/a.txt",
            Edit::Move("Dir/a.txt", "Dir/A.txt"),
            "Dir/A.txt",
        ),
        (
            "Dir/Sub/c.txt",
            Edit::Move("Dir/Sub", "Dir/Zub"),
            "Dir/Zub/c.txt",
        ),
        (
            "Dir/Sub/c.txt",
            Edit::Move("Dir/Sub", "Dir/sub"),
            "Dir/sub/c.txt",
        ),
    ];
    for (edited, rename, renumbered) in CASES {
        let kept = renumbered_as_kept(
            "a_revert_of_an_edit_follows_a_rename_whose_file_took_another_node_id",
            renumbered,
            &TARGETS,
            move |instance, renumberings| async move {
                let edit = commit_edits(&instance, &[Edit::Write(edited, "edited")], "Edit").await;
                let before = commit_renumbered(&instance, &[rename], "Rename", renumberings).await;
                let reverted = try_revert(&instance, edit).await;
                assert!(reverted.is_ok(), "{reverted:?}");
                outcome(&instance, before).await
            },
        )
        .await;
        let Edit::Move(from, to) = rename else {
            unreachable!("each case renames");
        };
        let expected: BTreeMap<String, Vec<u8>> = TREE
            .iter()
            .map(|path| (path.to_string(), path.as_bytes().to_vec()))
            .collect();
        assert_eq!(
            kept,
            Outcome {
                committed: true,
                tree: super::instance::renamed(&expected, from, to),
                staged: None,
                staged_flags: BTreeMap::new(),
            },
            "{rename:?}"
        );
    }
}

/// A 3-way diff of one path, or under a view, finds the other half of a renumbered rename in them
/// alone, where the node ID kept finds it anywhere: of an edit against the rename of `Dir/a.txt` to
/// `Dir/Sub/z.txt`, the diff of `Dir` follows the rename as with the node ID kept, and the diff of
/// `Dir/a.txt`, or the diff with `Dir/Sub` out of view, conflicts with the delete at the old path.
/// Under the view, the extra walk reports no path the view leaves out: the diff sends as many
/// filter exclusions as with the node ID kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_diff_of_a_path_or_under_a_view_finds_the_other_half_of_a_renumbered_rename_in_them_alone()
 {
    let (kept, renumbered) = renumbered_runs(
        "a_diff_of_a_path_or_under_a_view_finds_the_other_half_of_a_renumbered_rename_in_them_alone",
        "Dir/Sub/z.txt",
        &[RenumberTarget::FreshBlock],
        |mut instance, renumberings| async move {
            let (first, feature, main) = branches(
                &instance,
                &[Edit::Write("Dir/a.txt", "edited")],
                &[Edit::Move("Dir/a.txt", "Dir/Sub/z.txt")],
                renumberings,
            )
            .await;
            let diff = async |instance: &Instance, path: Option<&str>| {
                let diff = diff3_collect(
                    instance.repository.clone(),
                    first,
                    feature,
                    main,
                    path.map(|path| {
                        RelativePath::new_from_initial_path(path).expect("a repository path")
                    }),
                    false,
                )
                .await
                .expect("the 3-way diff");
                let paths = |changes: &mut dyn Iterator<Item = &NodeChange>| {
                    changes.map(|change| change.path().to_string()).collect::<Vec<_>>()
                };
                (
                    paths(&mut diff.changes.iter()),
                    paths(&mut diff.conflicts.iter().map(|(_, target)| target)),
                )
            };
            let mut left = vec![
                diff(&instance, Some("Dir")).await,
                diff(&instance, Some("Dir/a.txt")).await,
            ];
            exclude(&mut instance, "Dir/Sub");
            let excluded = Arc::new(AtomicUsize::new(0));
            let counted = excluded.clone();
            let counting = Arc::new(ExecutionContext::new_client(
                LoreGlobalArgs::default().set_offline(),
                EventDispatcher::new(Some(Box::new(move |event: &LoreEvent| {
                    if matches!(event, LoreEvent::FilterExclude(_)) {
                        counted.fetch_add(1, Ordering::Relaxed);
                    }
                }))),
            ));
            left.push(
                LORE_CONTEXT
                    .scope(counting.clone(), async {
                        let under_view = diff(&instance, None).await;
                        counting.dispatcher.drain().await;
                        under_view
                    })
                    .await,
            );
            (left, excluded.load(Ordering::Relaxed))
        },
    )
    .await;
    let follows = (vec!["Dir/Sub/z.txt".to_string()], Vec::new());
    let conflicts = (Vec::new(), vec!["Dir/a.txt".to_string()]);
    assert_eq!(
        kept.0,
        [follows.clone(), follows.clone(), follows.clone()],
        "kept: the diff of Dir, of Dir/a.txt, and under the view"
    );
    assert!(
        kept.1 > 0,
        "the diff under the view sends filter exclusions"
    );
    assert_eq!(
        renumbered,
        [(
            RenumberTarget::FreshBlock,
            (vec![follows, conflicts.clone(), conflicts], kept.1)
        )],
        "renumbered: the diff of Dir, of Dir/a.txt, and under the view, and the filter exclusions"
    );
}

/// What a run left at a path: its files and merge copies in the working tree, the staged flags of
/// the node there, and whether the staged revision marks it in conflict and holds a file there.
type PathState = (Vec<(String, Vec<u8>)>, Option<Vec<NodeFlags>>, bool, bool);

/// What `left` holds at `path`, as [`PathState`] says.
fn at_path(left: &Outcome, path: &str) -> PathState {
    let staged = left.staged.as_ref().expect("the command stays pending");
    (
        left.tree
            .iter()
            .filter(|(at, _)| at.starts_with(path))
            .map(|(at, content)| (at.clone(), content.clone()))
            .collect(),
        left.staged_flags.get(path).cloned(),
        staged.0.iter().any(|at| at == path),
        staged.1.iter().any(|at| at == path),
    )
}

/// Restarts the merge, the cherry-pick or the revert `stopping` names at `path`.
async fn restart(instance: &Instance, stopping: Stopping, path: &str) -> Result<(), MergeError> {
    let (repository, token, paths) = (
        instance.repository.clone(),
        &instance.write_token,
        named(instance, path),
    );
    match stopping {
        Stopping::Merge => Box::pin(branch::merge::merge_restart(repository, token, paths)).await,
        Stopping::CherryPick(_) => cherry_pick_restart_boxed(repository, token, paths).await,
        Stopping::Revert(_) => revert_restart_boxed(repository, token, paths).await,
    }
}

/// A restart at the old path of a rename whose file took another node ID, onto a path the view
/// leaves out, restarts as where the file kept its node ID, in a merge, a cherry-pick and a revert
/// of an edit of the file, each left pending by a conflict at `Top.txt`: restarting `Dir/a.txt`
/// under the view leaves the instance as the command left it, and a resolve of `Dir/a.txt` as
/// theirs after it leaves each file ID on one node of the staged revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_under_a_view_that_leaves_out_a_renumbered_renames_path_restarts_as_without_renumbering()
 {
    for command in ["merge", "cherry-pick", "revert"] {
        renumbered_as_kept(
            "a_restart_under_a_view_that_leaves_out_a_renumbered_renames_path_restarts_as_without_renumbering",
            "Dir/Sub/z.txt",
            &TARGETS,
            move |mut instance, renumberings| async move {
                const EDITS: [Edit; 2] = [
                    Edit::Write("Dir/a.txt", "edited"),
                    Edit::Write("Top.txt", "edited"),
                ];
                const RENAME: [Edit; 2] = [
                    Edit::Move("Dir/a.txt", "Dir/Sub/z.txt"),
                    Edit::Write("Top.txt", "renamed"),
                ];
                let (stopping, before) = if command == "revert" {
                    let reverted = commit_edits(&instance, &EDITS, "Edit").await;
                    let before = commit_renumbered(&instance, &RENAME, "Rename", renumberings).await;
                    (Stopping::Revert(reverted), before)
                } else {
                    let (_, feature, before) =
                        branches(&instance, &EDITS, &RENAME, renumberings).await;
                    match command {
                        "merge" => (Stopping::Merge, before),
                        _ => (Stopping::CherryPick(feature), before),
                    }
                };
                exclude(&mut instance, "Dir/Sub");
                let stopped = match stopping {
                    Stopping::Merge => try_merge_branch(&instance, "feature").await,
                    Stopping::CherryPick(revision) => {
                        try_cherry_pick(&instance, revision, "Pick").await
                    }
                    Stopping::Revert(revision) => try_revert(&instance, revision).await,
                };
                assert!(stopped.is_ok(), "{command}: {stopped:?}");
                let left = outcome(&instance, before).await;
                let restarted = restart(&instance, stopping, "Dir/a.txt").await;
                assert!(restarted.is_ok(), "{command}: {restarted:?}");
                assert_eq!(
                    outcome(&instance, before).await,
                    left,
                    "{command}: the restart leaves what the command left"
                );
                let (repository, token, paths) = (
                    instance.repository.clone(),
                    &instance.write_token,
                    named(&instance, "Dir/a.txt"),
                );
                let resolved = match stopping {
                    Stopping::Merge => {
                        branch::merge::merge_resolve_theirs(repository, token, paths).await
                    }
                    Stopping::CherryPick(_) => {
                        cherry_pick_resolve_theirs_boxed(repository, token, paths).await
                    }
                    Stopping::Revert(_) => revert_resolve_theirs_boxed(repository, token, paths).await,
                };
                let staged = lore_revision::instance::load_staged_revision(&instance.repository)
                    .await
                    .expect("Failed to load the staged revision")
                    .expect("the command stays pending");
                let mut file_ids: Vec<_> = nodes(&instance, staged)
                    .await
                    .into_iter()
                    .filter(|(_, node)| !node.address.context.is_zero())
                    .map(|(path, node)| (node.address.context, path))
                    .collect();
                file_ids.sort();
                assert!(
                    file_ids.windows(2).all(|pair| pair[0].0 != pair[1].0),
                    "{command}: each file ID on one node after the resolve: {file_ids:?}"
                );
                (left, resolved.is_ok(), outcome(&instance, before).await)
            },
        )
        .await;
    }
}

/// A restart under a view finds the conflicts the merge found where the merged branch moved
/// `Dir/a.txt` into `Dir/Sub`, which the view leaves out, and the branch merged into edited it. The
/// merge's diff grafts `Dir/Sub` where that branch left it as it was, and the edit conflicts with a
/// delete; it walks `Dir/Sub` where that branch changed it, and the edit follows the move. Where the
/// merge left the file in conflict, a resolve as mine, which would keep the file `Dir/Sub/x.txt`
/// holds as well, is refused, and with the file resolved as theirs, restarting `Dir/a.txt` leaves
/// that path as the merge left it, in the working tree and the staged revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_under_a_view_finds_the_conflicts_the_merge_found_for_a_move_out_of_the_view() {
    const FEATURE: [Edit; 2] = [
        Edit::Move("Dir/a.txt", "Dir/Sub/x.txt"),
        Edit::Write("Top.txt", "feature"),
    ];
    for (main, grafted) in [
        (
            &[
                Edit::Write("Dir/a.txt", "main"),
                Edit::Write("Top.txt", "main"),
            ][..],
            true,
        ),
        (
            &[
                Edit::Write("Dir/a.txt", "main"),
                Edit::Write("Dir/Sub/c.txt", "main"),
                Edit::Write("Top.txt", "main"),
            ],
            false,
        ),
    ] {
        run(
            "a_restart_under_a_view_finds_the_conflicts_the_merge_found_for_a_move_out_of_the_view",
            &TREE,
            move |mut instance| async move {
                let (_, _, before) = branches(&instance, &FEATURE, main, Vec::new()).await;
                exclude(&mut instance, "Dir/Sub");
                let merged = try_merge_branch(&instance, "feature").await;
                assert!(merged.is_ok(), "{main:?}: {merged:?}");
                let started = outcome(&instance, before).await;
                let conflicts = &started.staged.as_ref().expect("the merge stays pending").0;
                assert_eq!(
                    conflicts.iter().any(|path| path == "Dir/a.txt"),
                    grafted,
                    "{main:?}: the merge conflicts at Dir/a.txt where it grafts Dir/Sub"
                );
                if grafted {
                    let mine = branch::merge::merge_resolve_mine(
                        instance.repository.clone(),
                        &instance.write_token,
                        named(&instance, "Dir/a.txt"),
                    )
                    .await;
                    assert!(
                        mine.as_ref().is_err_and(|err| err.is_not_supported()),
                        "{main:?}: a resolve as mine keeping the file Dir/Sub/x.txt holds: {mine:?}"
                    );
                    branch::merge::merge_resolve_theirs(
                        instance.repository.clone(),
                        &instance.write_token,
                        named(&instance, "Dir/a.txt"),
                    )
                    .await
                    .expect("Failed to resolve as theirs");
                }
                if !grafted {
                    assert_eq!(
                        at_path(&started, "Dir/a.txt"),
                        (Vec::new(), None, false, false),
                        "{main:?}: the edit leaves Dir/a.txt"
                    );
                    assert!(
                        at_path(&started, "Dir/Sub/x.txt").3,
                        "{main:?}: the edit follows the move to Dir/Sub/x.txt"
                    );
                }
                let restarted = restart(&instance, Stopping::Merge, "Dir/a.txt").await;
                assert!(restarted.is_ok(), "{main:?}: {restarted:?}");
                assert_eq!(
                    at_path(&outcome(&instance, before).await, "Dir/a.txt"),
                    at_path(&started, "Dir/a.txt"),
                    "{main:?}: the restart leaves Dir/a.txt as the merge left it"
                );
            },
        )
        .await;
    }
}

/// A restart under a view finds the conflicts a cherry-pick or a revert found where the side it
/// takes moved a file into a directory the view leaves out: the cherry-pick of a move of
/// `Dir/a.txt` to `Dir/Sub/x.txt`, and the revert of a move of `Dir/Sub/c.txt` to `Dir/c.txt`, each
/// left pending by a conflict at `Top.txt`, carry the current branch's edit of the file to its path
/// out of view, and restarting the old path leaves that path as the command left it.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_under_a_view_finds_the_conflicts_a_cherry_pick_or_revert_found_for_a_move_out_of_the_view()
 {
    for command in ["cherry-pick", "revert"] {
        run(
            "a_restart_under_a_view_finds_the_conflicts_a_cherry_pick_or_revert_found_for_a_move_out_of_the_view",
            &TREE,
            move |mut instance| async move {
                let (stopping, path, moved_to, before) = if command == "revert" {
                    let reverted = commit_edits(
                        &instance,
                        &[
                            Edit::Move("Dir/Sub/c.txt", "Dir/c.txt"),
                            Edit::Write("Top.txt", "moved"),
                        ],
                        "Move",
                    )
                    .await;
                    let before = commit_edits(
                        &instance,
                        &[
                            Edit::Write("Dir/c.txt", "edited"),
                            Edit::Write("Top.txt", "edited"),
                        ],
                        "Edit",
                    )
                    .await;
                    (Stopping::Revert(reverted), "Dir/c.txt", "Dir/Sub/c.txt", before)
                } else {
                    let (_, picked, before) = branches(
                        &instance,
                        &[
                            Edit::Move("Dir/a.txt", "Dir/Sub/x.txt"),
                            Edit::Write("Top.txt", "picked"),
                        ],
                        &[
                            Edit::Write("Dir/a.txt", "edited"),
                            Edit::Write("Top.txt", "edited"),
                        ],
                        Vec::new(),
                    )
                    .await;
                    (Stopping::CherryPick(picked), "Dir/a.txt", "Dir/Sub/x.txt", before)
                };
                exclude(&mut instance, "Dir/Sub");
                let stopped = match stopping {
                    Stopping::CherryPick(revision) => {
                        try_cherry_pick(&instance, revision, "Pick").await
                    }
                    Stopping::Revert(revision) => try_revert(&instance, revision).await,
                    Stopping::Merge => unreachable!("no merge here"),
                };
                assert!(stopped.is_ok(), "{command}: {stopped:?}");
                let started = outcome(&instance, before).await;
                assert_eq!(
                    at_path(&started, path),
                    (Vec::new(), None, false, false),
                    "{command}: the edit leaves {path}"
                );
                assert!(
                    at_path(&started, moved_to).3,
                    "{command}: the edit follows the move to {moved_to}"
                );
                let restarted = restart(&instance, stopping, path).await;
                assert!(restarted.is_ok(), "{command}: {restarted:?}");
                assert_eq!(
                    at_path(&outcome(&instance, before).await, path),
                    at_path(&started, path),
                    "{command}: the restart leaves {path} as the command left it"
                );
            },
        )
        .await;
    }
}
