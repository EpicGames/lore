// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The file dependencies a merge, a cherry-pick, a revert and a diverged sync's merge leave: each names the files it named on the branch it comes from, whatever
//! node IDs they have there, is listed by both its files, and is merged with what the other branch
//! made of it since the base revision.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use lore_base::test_util::TempFile;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::branch::merge::MergeError;
use lore_revision::commit::test_util::count_second_parent_diffs_in;
use lore_revision::commit::test_util::second_parent_diffs;
use lore_revision::dependency::DEPENDENCIES_KEY;
use lore_revision::dependency::DEPENDENCY_INLINE_THRESHOLD;
use lore_revision::dependency::DEPENDENTS_KEY;
use lore_revision::dependency::DependencyData;
use lore_revision::dependency::add::add_file_dependencies;
use lore_revision::dependency::load_dependency_data;
use lore_revision::dependency::remove::remove_file_dependencies;
use lore_revision::dependency::store_dependency_data;
use lore_revision::metadata::METADATA_MAX_SIZE;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataType;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeID;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_revision::state::counterpart_test_util::count_file_diffs_in;
use lore_revision::state::counterpart_test_util::file_diffs;
use lore_revision::state::look_at_hand;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::MERGE_RESOLUTIONS;
use super::instance::RESOLUTION_NAMES;
use super::instance::cherry_pick;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::current;
use super::instance::exclude;
use super::instance::merge_branch;
use super::instance::node_id_at;
use super::instance::paths_and_ids;
use super::instance::remove;
use super::instance::revert;
use super::instance::revision_state;
use super::instance::run;
use super::instance::stage;
use super::instance::stage_move;
use super::instance::start_merge;
use super::instance::switch_to;
use super::instance::try_merge_branch;
use super::instance::write;
use crate::helper::drop_fragment;
use crate::helper::next_tree;
use crate::helper::store_as_staged;
use crate::paged_remote::counted_stores_over;

/// The files every fixture starts from, each holding its own path.
const TREE: [&str; 5] = ["a.txt", "b.txt", "c.txt", "Dir/d.txt", "Dir/e.txt"];

/// A dependency: the file that depends, the file it depends on, and the dependency's tags.
type Edge = (&'static str, &'static str, &'static [&'static str]);

/// What a revision changes.
#[derive(Clone, Copy, Debug, Default)]
struct Step {
    edits: &'static [Edit],
    adds: &'static [Edge],
    /// The dependencies it removes, or takes the tags given from.
    removes: &'static [Edge],
}

/// Applies `edges` to the staged revision with the command `remove` names, else as
/// `lore file dependency add` does.
pub(super) async fn depend(instance: &Instance, edges: &[Edge], remove: bool) {
    for (file, on, tags) in edges {
        let (file, on) = (instance.path.join(file), instance.path.join(on));
        let on = [(on.to_str().expect("UTF-8"), *tags)];
        let sources = [(file.to_str().expect("UTF-8"), on.as_slice())];
        let (repository, token) = (instance.repository.clone(), &instance.write_token);
        if remove {
            remove_file_dependencies(repository, token, &sources)
                .await
                .map(drop)
        } else {
            add_file_dependencies(repository, token, &sources, true)
                .await
                .map(drop)
        }
        .expect("Failed to change the dependencies");
    }
}

/// Commits `step` on the current branch, answering the revision.
async fn commit_step(instance: &Instance, step: Step, message: &str) -> Hash {
    for edit in step.edits {
        match *edit {
            Edit::Move(from, to) => stage_move(instance, from, to).await,
            Edit::Write(path, content) => write(instance, path, content),
            Edit::Delete(path) => remove(instance, path),
            _ => unreachable!("no step makes {edit:?}"),
        }
    }
    stage(instance, &instance.path).await;
    depend(instance, step.adds, false).await;
    depend(instance, step.removes, true).await;
    commit(instance, message).await.expect("Failed to commit")
}

/// The dependencies `state` holds under `key` in the list of `node`, the file at `path`, each
/// written `file -> file it depends on [tags]`. Every entry names a node in use, by its path, and no
/// two the same path.
async fn listed(
    instance: &Instance,
    state: &State,
    (path, node): (&str, NodeID),
    key: &str,
) -> Vec<String> {
    let repository = &instance.repository;
    let data = load_dependency_data(repository.clone(), state, node, key)
        .await
        .expect("Failed to read the dependencies");
    assert!(
        data.entries.is_sorted_by(|a, b| a.node < b.node),
        "{path}: {data:?}"
    );
    let mut edges = Vec::new();
    for entry in data.iter() {
        let other = state
            .node(repository.clone(), entry.node)
            .await
            .expect("Failed to read a node");
        assert!(!other.is_discarded(), "{path} names a freed node: {data:?}");
        let other = state
            .node_path(repository.clone(), entry.node)
            .await
            .expect("Failed to read a path");
        let (file, on) = if key == DEPENDENCIES_KEY {
            (path, other.as_str())
        } else {
            (other.as_str(), path)
        };
        let edge = format!("{file} -> {on} [{}]", entry.tags.join(" "));
        assert!(
            !edges.contains(&edge),
            "{path} lists a file twice: {data:?}"
        );
        edges.push(edge);
    }
    edges
}

/// The dependencies `revision` holds, each written as [`listed`] writes it, those of a file staged
/// for deletion left out. Asserts that both files of each list it alike.
async fn dependencies(instance: &Instance, revision: Hash) -> BTreeSet<String> {
    let state = revision_state(instance, revision).await;
    let (mut from, mut to) = (BTreeSet::new(), BTreeSet::new());
    for (path, id, node) in paths_and_ids(instance, revision, |_| true).await {
        if node.is_deleted() {
            continue;
        }
        from.extend(listed(instance, &state, (&path, id), DEPENDENCIES_KEY).await);
        to.extend(listed(instance, &state, (&path, id), DEPENDENTS_KEY).await);
    }
    assert_eq!(from, to, "the two files of a dependency list it alike");
    from
}

/// A way to bring one revision's change onto another line of history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// `lore branch merge` of the branch into the main branch.
    Merge,
    /// The same with everything below `Dir` left out of the view.
    MergeOutOfView,
    /// `lore revision cherry-pick` of the branch's revision.
    CherryPick,
    /// The same with everything below `Dir` left out of the view.
    CherryPickOutOfView,
    /// The merge a diverged sync runs and commits ([`start_diverged_sync`]).
    DivergedSync,
}

const WAYS: [Way; 5] = [
    Way::Merge,
    Way::MergeOutOfView,
    Way::CherryPick,
    Way::CherryPickOutOfView,
    Way::DivergedSync,
];

/// Commits `base` on the main branch, `source` on a branch from it and `target` on the main branch,
/// brings `source` onto `target` in each of [`WAYS`], and asserts that each leaves the dependencies
/// `expected`.
async fn assert_brings(
    name: &str,
    [base, source, target]: [Step; 3],
    expected: &'static [&'static str],
) {
    let source: &'static [Step] = vec![source].leak();
    for way in WAYS {
        assert_brings_by(way, name, (base, source, target), expected).await;
    }
}

/// [`assert_brings`] by `way` alone, with a branch of a revision for each of `source`, of which a
/// cherry-pick brings the last.
async fn assert_brings_by(
    way: Way,
    name: &str,
    (base, source, target): (Step, &'static [Step], Step),
    expected: &'static [&'static str],
) {
    assert_brings_onto(way, name, (base, source, vec![target].leak()), expected).await;
}

/// [`assert_brings_by`] onto a main branch of a revision for each of `target` after `base`.
async fn assert_brings_onto(
    way: Way,
    name: &str,
    (base, source, target): (Step, &'static [Step], &'static [Step]),
    expected: &'static [&'static str],
) {
    run(name, &TREE, move |mut instance| async move {
        commit_step(&instance, base, "Base").await;
        create_branch(&instance, "feature").await;
        for &step in source {
            commit_step(&instance, step, "Source").await;
        }
        let source = current(&instance).await;
        switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
        for &step in target {
            commit_step(&instance, step, "Target").await;
        }
        let merged = bring(way, &mut instance, source).await;
        assert_eq!(
            dependencies(&instance, merged).await,
            expected.iter().map(ToString::to_string).collect(),
            "{way:?}"
        );
    })
    .await;
}

/// Brings `source`, the latest revision of the branch `feature`, onto the current revision of the main
/// branch in `way`, and answers the revision made.
async fn bring(way: Way, instance: &mut Instance, source: Hash) -> Hash {
    if matches!(way, Way::MergeOutOfView | Way::CherryPickOutOfView) {
        exclude(instance, "Dir");
    }
    match way {
        Way::Merge | Way::MergeOutOfView => {
            assert!(merge_branch(instance, "feature").await, "{way:?}");
            current(instance).await
        }
        Way::CherryPick | Way::CherryPickOutOfView => cherry_pick(instance, source, "Pick").await,
        Way::DivergedSync => {
            start_diverged_sync(instance, source).await;
            commit(instance, "Sync").await.expect("Failed to commit")
        }
    }
}

/// Merges `fetched`, a revision fetched as the latest of the main branch, with the current revision
/// as a sync of divergent history does, and leaves the merge staged. The merge is built on the
/// current revision, its second parent.
async fn start_diverged_sync(instance: &Instance, fetched: Hash) {
    let local = current(instance).await;
    let store = async |previous, latest, status| {
        let repository = instance.repository.clone();
        branch::store_latest(repository, instance.main, previous, latest, status)
            .await
            .expect("Failed to store a latest");
    };
    store(local, fetched, BranchLatestStatus::Convergent).await;
    start_merge(instance, branch::DEFAULT_DEFAULT_NAME, true)
        .await
        .expect("Failed to merge");
    store(fetched, local, BranchLatestStatus::Divergent).await;
}

/// An edit no dependency is part of, for a revision that needs a change.
const EDIT_C: Step = Step {
    edits: &[Edit::Write("c.txt", "c")],
    adds: &[],
    removes: &[],
};

/// Files a revision adds, taking the node IDs the other branch gives the files it adds.
const ADD_OTHERS: Step = Step {
    edits: &[
        Edit::Write("t1.txt", "1"),
        Edit::Write("t2.txt", "2"),
        Edit::Write("Dir/t3.txt", "3"),
        Edit::Write("Dir/t4.txt", "4"),
    ],
    adds: &[("t2.txt", "t1.txt", &["own"])],
    removes: &[],
};

/// Files the merged branch adds depend on each other after the merge as before it, though the
/// target gave the node IDs they had to files of its own, at each end in view and out of it.
#[tokio::test(flavor = "multi_thread")]
async fn files_the_merged_branch_adds_depend_on_each_other() {
    assert_brings(
        "files_the_merged_branch_adds_depend_on_each_other",
        [
            EDIT_C,
            Step {
                edits: &[
                    Edit::Write("s1.txt", "1"),
                    Edit::Write("Dir/s2.txt", "2"),
                    Edit::Write("Dir/s3.txt", "3"),
                ],
                adds: &[
                    ("s1.txt", "Dir/s2.txt", &["x", "y"]),
                    ("Dir/s2.txt", "Dir/s3.txt", &[]),
                    ("Dir/s3.txt", "a.txt", &["z"]),
                    ("b.txt", "s1.txt", &[]),
                    ("Dir/s3.txt", "Dir", &["directory"]),
                ],
                removes: &[],
            },
            ADD_OTHERS,
        ],
        &[
            "Dir/s2.txt -> Dir/s3.txt []",
            "Dir/s3.txt -> Dir [directory]",
            "Dir/s3.txt -> a.txt [z]",
            "b.txt -> s1.txt []",
            "s1.txt -> Dir/s2.txt [x y]",
            "t2.txt -> t1.txt [own]",
        ],
    )
    .await;
}

/// A dependency the merged branch adds with an edit of one of its files is listed by both,
/// whichever it edited.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_of_one_edited_file_is_listed_by_both() {
    for edited in [
        &[Edit::Write("a.txt", "edited")],
        &[Edit::Write("Dir/d.txt", "edited")],
    ] {
        assert_brings(
            "a_dependency_of_one_edited_file_is_listed_by_both",
            [
                EDIT_C,
                Step {
                    edits: edited,
                    adds: &[("a.txt", "Dir/d.txt", &["x"])],
                    removes: &[],
                },
                ADD_OTHERS,
            ],
            &["a.txt -> Dir/d.txt [x]", "t2.txt -> t1.txt [own]"],
        )
        .await;
    }
}

/// What each branch made of the dependencies of a file the merged branch edits is merged: what
/// either added is added, what either removed is removed, and what neither changed stays.
#[tokio::test(flavor = "multi_thread")]
async fn both_branches_changes_of_one_files_dependencies_are_merged() {
    assert_brings(
        "both_branches_changes_of_one_files_dependencies_are_merged",
        [
            Step {
                adds: &[
                    ("a.txt", "b.txt", &["kept"]),
                    ("a.txt", "Dir/d.txt", &["source removes"]),
                    ("Dir/e.txt", "a.txt", &["target removes"]),
                ],
                ..EDIT_C
            },
            Step {
                edits: &[Edit::Write("a.txt", "edited"), Edit::Write("s1.txt", "1")],
                adds: &[("a.txt", "s1.txt", &["source"])],
                removes: &[("a.txt", "Dir/d.txt", &[])],
            },
            Step {
                adds: &[
                    ("t2.txt", "t1.txt", &["own"]),
                    ("t1.txt", "a.txt", &["target"]),
                ],
                removes: &[("Dir/e.txt", "a.txt", &[])],
                ..ADD_OTHERS
            },
        ],
        &[
            "a.txt -> b.txt [kept]",
            "a.txt -> s1.txt [source]",
            "t1.txt -> a.txt [target]",
            "t2.txt -> t1.txt [own]",
        ],
    )
    .await;
}

/// The dependencies each branch adds with the same edit of a file are all kept.
#[tokio::test(flavor = "multi_thread")]
async fn the_dependencies_both_branches_add_with_the_same_edit_are_kept() {
    let edit = [Edit::Write("a.txt", "edited")].as_slice();
    assert_brings(
        "the_dependencies_both_branches_add_with_the_same_edit_are_kept",
        [
            EDIT_C,
            Step {
                edits: edit,
                adds: &[
                    ("a.txt", "b.txt", &["source"]),
                    ("Dir/d.txt", "a.txt", &["both", "source"]),
                ],
                removes: &[],
            },
            Step {
                edits: edit,
                adds: &[
                    ("Dir/e.txt", "a.txt", &["target"]),
                    ("Dir/d.txt", "a.txt", &["both", "target"]),
                ],
                removes: &[],
            },
        ],
        &[
            "Dir/d.txt -> a.txt [both source target]",
            "Dir/e.txt -> a.txt [target]",
            "a.txt -> b.txt [source]",
        ],
    )
    .await;
}

/// Tags are merged as dependencies are, and a dependency one branch removed and the other changed
/// the tags of stays, with the tags it was changed to.
#[tokio::test(flavor = "multi_thread")]
async fn both_branches_changes_of_a_dependencys_tags_are_merged() {
    assert_brings(
        "both_branches_changes_of_a_dependencys_tags_are_merged",
        [
            Step {
                adds: &[
                    ("a.txt", "b.txt", &["1", "2", "3"]),
                    ("a.txt", "Dir/d.txt", &["1", "2"]),
                    ("Dir/e.txt", "a.txt", &["1", "2"]),
                ],
                ..EDIT_C
            },
            Step {
                edits: &[Edit::Write("a.txt", "edited")],
                adds: &[
                    ("a.txt", "b.txt", &["source"]),
                    ("Dir/e.txt", "a.txt", &["source"]),
                ],
                removes: &[
                    ("a.txt", "b.txt", &["1"]),
                    ("a.txt", "Dir/d.txt", &[]),
                    ("Dir/e.txt", "a.txt", &["1"]),
                ],
            },
            Step {
                edits: &[Edit::Write("t1.txt", "1")],
                adds: &[
                    ("a.txt", "b.txt", &["target"]),
                    ("a.txt", "Dir/d.txt", &["target"]),
                ],
                removes: &[("a.txt", "b.txt", &["2"]), ("Dir/e.txt", "a.txt", &[])],
            },
        ],
        &[
            "Dir/e.txt -> a.txt [2 source]",
            "a.txt -> Dir/d.txt [1 2 target]",
            "a.txt -> b.txt [3 source target]",
        ],
    )
    .await;
}

/// A dependency whose other file the target deleted is dropped, whatever file took the node ID the
/// deleted one had, and both ways round.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_on_a_file_the_target_deleted_is_dropped() {
    assert_brings(
        "a_dependency_on_a_file_the_target_deleted_is_dropped",
        [
            EDIT_C,
            Step {
                edits: &[Edit::Write("s1.txt", "1"), Edit::Write("Dir/s2.txt", "2")],
                adds: &[
                    ("s1.txt", "b.txt", &[]),
                    ("b.txt", "Dir/s2.txt", &[]),
                    ("s1.txt", "Dir/s2.txt", &["kept"]),
                ],
                removes: &[],
            },
            Step {
                edits: &[Edit::Delete("b.txt"), Edit::Write("t1.txt", "1")],
                adds: &[],
                removes: &[],
            },
        ],
        &["s1.txt -> Dir/s2.txt [kept]"],
    )
    .await;
}

/// A dependency the target added on a file the merged branch deleted, or of one, is dropped from the
/// lists of the other file, which that branch changed too: in view and out of it, and where everything
/// in a directory is deleted.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_the_target_added_on_a_deleted_file_is_dropped() {
    const NAME: &str = "a_dependency_the_target_added_on_a_deleted_file_is_dropped";
    const KEPT: &[&str] = &["a.txt -> Out/f.txt [kept]"];
    let base = Step {
        edits: &[Edit::Write("Out/f.txt", "1"), Edit::Write("Out/g.txt", "2")],
        adds: &[],
        removes: &[],
    };
    let source = Step {
        edits: &[
            Edit::Write("a.txt", "source"),
            Edit::Write("Out/f.txt", "source"),
            Edit::Delete("b.txt"),
            Edit::Delete("Out/g.txt"),
            Edit::Delete("Dir/d.txt"),
            Edit::Delete("Dir/e.txt"),
        ],
        adds: &[],
        removes: &[],
    };
    let target = Step {
        edits: &[Edit::Write("t1.txt", "1")],
        adds: &[
            ("a.txt", "b.txt", &["on a deleted file"]),
            ("Out/g.txt", "a.txt", &["of a deleted file"]),
            ("a.txt", "Dir/d.txt", &["in a deleted directory"]),
            ("Dir/e.txt", "Out/f.txt", &["of one there"]),
            ("Out/f.txt", "Out/g.txt", &["beside it"]),
            ("a.txt", "Out/f.txt", &["kept"]),
        ],
        removes: &[],
    };
    assert_brings(NAME, [base, source, target], KEPT).await;
}

/// A dependency on a file the target deleted before the merge, or of one, which that delete left in the
/// other file's list, goes where the merged branch changed that file too: no file the merge adds has
/// it, though one takes the node the deleted file had. So whether the target added the dependency or
/// the base revision has it. What the added file has stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_on_a_file_the_target_deleted_before_is_dropped() {
    const NAME: &str = "a_dependency_on_a_file_the_target_deleted_before_is_dropped";
    const KEPT: &[&str] = &["a.txt -> Dir/d.txt [kept]", "added.txt -> a.txt [added]"];
    const LINKS: &[Edge] = &[
        ("a.txt", "b.txt", &["on"]),
        ("Dir/e.txt", "a.txt", &["of"]),
        ("a.txt", "Dir/d.txt", &["kept"]),
    ];
    let source = Step {
        edits: &[
            Edit::Write("a.txt", "source"),
            Edit::Write("added.txt", "source"),
            Edit::Write("Dir/added.txt", "source"),
        ],
        adds: &[("added.txt", "a.txt", &["added"])],
        removes: &[],
    };
    let deleted = Step {
        edits: &[Edit::Delete("b.txt"), Edit::Delete("Dir/e.txt")],
        adds: &[],
        removes: &[],
    };
    let edit = |edits| Step {
        edits,
        adds: &[],
        removes: &[],
    };
    let linking = |step| Step {
        adds: LINKS,
        ..step
    };
    let base = edit(&[Edit::Write("k.txt", "base")]);
    let target = edit(&[Edit::Write("k.txt", "target")]);
    for (base, target) in [(base, linking(target)), (linking(base), target)] {
        let steps: &'static [Step] = vec![target, deleted].leak();
        for way in WAYS {
            let source: &'static [Step] = vec![source].leak();
            assert_brings_onto(way, NAME, (base, source, steps), KEPT).await;
        }
    }
}

/// A dependency follows a file the target moved, whose node ID is the one it has on the merged
/// branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_follows_a_file_the_target_moved() {
    assert_brings(
        "a_dependency_follows_a_file_the_target_moved",
        [
            EDIT_C,
            Step {
                edits: &[Edit::Write("a.txt", "edited")],
                adds: &[("a.txt", "b.txt", &["x"])],
                removes: &[],
            },
            Step {
                edits: &[Edit::Move("b.txt", "moved.txt")],
                adds: &[],
                removes: &[],
            },
        ],
        &["a.txt -> moved.txt [x]"],
    )
    .await;
}

/// What the merged branch made of the dependencies of a file it edited is merged where the target
/// moved the file, to a new path or to one it freed.
#[tokio::test(flavor = "multi_thread")]
async fn the_dependencies_of_a_file_the_target_moved_are_merged() {
    let base = Step {
        edits: &[Edit::Write("n.txt", "n")],
        adds: &[
            ("a.txt", "b.txt", &["base"]),
            ("c.txt", "a.txt", &["base"]),
            ("n.txt", "b.txt", &["of n"]),
        ],
        removes: &[],
    };
    let source = Step {
        edits: &[Edit::Write("a.txt", "edited")],
        adds: &[
            ("a.txt", "Dir/e.txt", &["source"]),
            ("b.txt", "a.txt", &["source"]),
        ],
        removes: &[("a.txt", "b.txt", &[])],
    };
    let to_new_path = Step {
        edits: &[Edit::Move("a.txt", "Dir/moved.txt")],
        adds: &[("Dir/moved.txt", "Dir/d.txt", &["target"])],
        removes: &[],
    };
    assert_brings(
        "the_dependencies_of_a_file_the_target_moved_are_merged",
        [base, source, to_new_path],
        &[
            "Dir/moved.txt -> Dir/d.txt [target]",
            "Dir/moved.txt -> Dir/e.txt [source]",
            "b.txt -> Dir/moved.txt [source]",
            "c.txt -> Dir/moved.txt [base]",
            "n.txt -> b.txt [of n]",
        ],
    )
    .await;
    let onto_another = [
        Step {
            edits: &[Edit::Delete("n.txt")],
            adds: &[],
            removes: &[("n.txt", "b.txt", &[])],
        },
        Step {
            edits: &[Edit::Move("a.txt", "n.txt")],
            adds: &[("n.txt", "Dir/d.txt", &["target"])],
            removes: &[],
        },
    ];
    for way in WAYS {
        assert_brings_onto(
            way,
            "the_dependencies_of_a_file_the_target_moved_are_merged",
            (base, vec![source].leak(), onto_another.to_vec().leak()),
            &[
                "b.txt -> n.txt [source]",
                "c.txt -> n.txt [base]",
                "n.txt -> Dir/d.txt [target]",
                "n.txt -> Dir/e.txt [source]",
            ],
        )
        .await;
    }
}

/// The dependencies of `a.txt` on two files, each with a tag three quarters of the size a list is
/// stored inline up to.
fn long_dependencies() -> [&'static [Edge]; 2] {
    ["b.txt", "Dir/d.txt"].map(|on| {
        let tag: &'static str = on
            .repeat(DEPENDENCY_INLINE_THRESHOLD * 3 / 4 / on.len())
            .leak();
        let tags: &'static [&'static str] = vec![tag].leak();
        let edges: &'static [Edge] = vec![("a.txt", on, tags)].leak();
        edges
    })
}

/// A list a merge makes longer than what is stored inline, and one it makes shorter than that, list
/// the files both branches left in them.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_carries_a_list_across_the_size_stored_inline() {
    let [on_b, on_d] = long_dependencies();
    let edit = [Edit::Write("a.txt", "edited")].as_slice();
    let grows = [
        EDIT_C,
        Step {
            edits: edit,
            adds: on_b,
            removes: &[],
        },
        Step {
            adds: on_d,
            ..ADD_OTHERS
        },
    ];
    let shrinks = [
        Step {
            adds: vec![on_b[0], on_d[0]].leak(),
            ..EDIT_C
        },
        Step {
            edits: edit,
            adds: &[],
            removes: on_b,
        },
        Step {
            adds: &[],
            ..ADD_OTHERS
        },
    ];
    for ([base, source, target], stored, expected) in [
        (grows, MetadataType::Address, vec![on_b[0], on_d[0]]),
        (shrinks, MetadataType::Binary, vec![on_d[0]]),
    ] {
        run(
            "a_merge_carries_a_list_across_the_size_stored_inline",
            &TREE,
            move |instance| async move {
                commit_step(&instance, base, "Base").await;
                create_branch(&instance, "feature").await;
                switch_to(&instance, "feature").await;
                commit_step(&instance, source, "Source").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_step(&instance, target, "Target").await;
                assert!(merge_branch(&instance, "feature").await);

                let merged = current(&instance).await;
                let (_, stored_as) = metadata(&instance, merged, "a.txt")
                    .await
                    .get_typed(DEPENDENCIES_KEY)
                    .expect("the list");
                assert_eq!(stored_as, stored);
                assert_eq!(
                    dependencies(&instance, merged).await,
                    expected
                        .iter()
                        .map(|(file, on, tags)| format!("{file} -> {on} [{}]", tags.join(" ")))
                        .collect()
                );
            },
        )
        .await;
    }
}

/// The step of a revision that edits `a.txt`.
fn edit_a(content: &'static str, adds: &'static [Edge], removes: &'static [Edge]) -> Step {
    Step {
        edits: vec![Edit::Write("a.txt", content)].leak(),
        adds,
        removes,
    }
}

/// A file with a value of the user's own under the key of a dependency list merges as any other,
/// and keeps the value.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_under_the_key_of_a_list_is_no_list() {
    // A binary value is read from the file it names, and stored by its address.
    let file = TempFile::with_contents("no-list-", b"no list");
    let file: &'static str = file.path().to_str().expect("UTF-8").to_string().leak();
    for (value, value_type) in [
        ("curl, zlib", MetadataType::String),
        (file, MetadataType::Binary),
    ] {
        run(
            "a_value_under_the_key_of_a_list_is_no_list",
            &TREE,
            move |instance| async move {
                set_metadata(&instance, "a.txt", (DEPENDENCIES_KEY, value), value_type).await;
                let base = commit_step(&instance, EDIT_C, "Base").await;
                create_branch(&instance, "feature").await;
                let source = Step {
                    edits: &[Edit::Write("a.txt", "source")],
                    adds: &[("b.txt", "a.txt", &["source"])],
                    removes: &[],
                };
                commit_step(&instance, source, "Source").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                commit_step(&instance, ADD_OTHERS, "Target").await;
                assert!(merge_branch(&instance, "feature").await);

                let merged = current(&instance).await;
                let held = metadata(&instance, merged, "a.txt").await;
                let held = held.get_typed(DEPENDENCIES_KEY).expect("the value");
                let set = metadata(&instance, base, "a.txt").await;
                assert_eq!(held, set.get_typed(DEPENDENCIES_KEY).expect("the value"));
                let state = revision_state(&instance, merged).await;
                for (path, key, edge) in [
                    ("b.txt", DEPENDENCIES_KEY, "b.txt -> a.txt [source]"),
                    ("a.txt", DEPENDENTS_KEY, "b.txt -> a.txt [source]"),
                ] {
                    let node = node_id_at(&instance, merged, path).await.expect("a node");
                    assert_eq!(listed(&instance, &state, (path, node), key).await, [edge]);
                }
            },
        )
        .await;
    }
}

/// A file the target put at a path both branches spell anew, in place of the file the merged branch
/// respelled, takes none of that file's dependencies.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_put_at_a_path_both_branches_respelled_has_no_dependency_of_the_other() {
    let base = Step {
        adds: &[("c.txt", "Dir/d.txt", &["base"])],
        ..EDIT_C
    };
    let source = Step {
        edits: &[Edit::Move("Dir/d.txt", "Dir/D.TXT")],
        ..Step::default()
    };
    let removed = Step {
        edits: &[Edit::Delete("Dir/d.txt")],
        adds: &[],
        removes: &[("c.txt", "Dir/d.txt", &[])],
    };
    let puts: [&'static [Edit]; 2] = [
        &[Edit::Write("Dir/D.TXT", "new")],
        &[Edit::Move("a.txt", "Dir/D.TXT")],
    ];
    for put in puts {
        let put = Step {
            edits: put,
            ..Step::default()
        };
        for way in WAYS {
            assert_brings_onto(
                way,
                "a_file_put_at_a_path_both_branches_respelled_has_no_dependency_of_the_other",
                (base, vec![source].leak(), vec![removed, put].leak()),
                &[],
            )
            .await;
        }
    }
}

/// A merge gives a file its dependencies where its other custom metadata leaves no room for a list:
/// it stores the list apart. One whose metadata has no room for that either fails, naming the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_with_no_room_in_its_metadata_has_its_dependencies_apart() {
    for (room, fits) in [(120, true), (40, false)] {
        run(
            "a_file_with_no_room_in_its_metadata_has_its_dependencies_apart",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                write(&instance, "a.txt", "source");
                stage(&instance, &instance.path).await;
                set_owner(&instance, "a.txt", &"x".repeat(METADATA_MAX_SIZE - room)).await;
                commit(&instance, "Source").await.expect("Failed to commit");
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let others = [
                    "b.txt",
                    "Dir/d.txt",
                    "Dir/e.txt",
                    "o1.txt",
                    "o2.txt",
                    "o3.txt",
                ];
                let edits = others.map(|path| Edit::Write(path, "target"));
                let adds = others.map(|path| ("a.txt", path, ["target"].as_slice()));
                let target = Step {
                    edits: Vec::from(edits).leak(),
                    adds: Vec::from(adds).leak(),
                    removes: &[],
                };
                commit_step(&instance, target, "Target").await;
                let merged = try_merge_branch(&instance, "feature").await;
                if fits {
                    let merged = merged.expect("Failed to merge");
                    assert_eq!(dependencies(&instance, merged).await.len(), others.len());
                } else {
                    let error = merged.expect_err("no room");
                    assert!(error.is_oversized(), "{error:?}");
                }
            },
        )
        .await;
    }
}

/// A search for the files of one node block in another tree reads the names in the block once, however
/// many of the files it looks for at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_for_the_files_of_a_block_reads_their_names_once() {
    run(
        "a_search_for_the_files_of_a_block_reads_their_names_once",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let paths: Vec<String> = (0..20).map(|file| format!("new{file}.txt")).collect();
            for path in &paths {
                write(&instance, path, "source");
            }
            stage(&instance, &instance.path).await;
            let source = commit(&instance, "Source").await.expect("Failed to commit");
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let target = current(&instance).await;
            let mut nodes = Vec::new();
            for path in &paths {
                nodes.push(node_id_at(&instance, source, path).await.expect("a file"));
            }

            let of = &instance.repository;
            let mutable = of.mutable_store.clone();
            let (_, store) = counted_stores_over(of.immutable_store.clone(), mutable.clone());
            let repository = Arc::new(RepositoryContext::new_server_context(
                store.clone(),
                mutable,
                of.id,
                allow_all_repositories(),
            ));
            let load = async |revision| {
                let tree = State::deserialize(repository.clone(), revision).await;
                tree.expect("Failed to read a tree")
            };
            let (source, target) = (load(source).await, load(target).await);
            let block = NodeBlock::index(nodes[0]);
            assert!(nodes.iter().all(|&node| NodeBlock::index(node) == block));
            let block = source.block(repository.clone(), block).await;
            let names = block
                .expect("Failed to read a node block")
                .name_table_hash();
            store.hold_reads_of([names]);
            let search = look_at_hand(&repository, (&source, &target), nodes);
            let mut search = std::pin::pin!(search);
            let reads = async {
                while store.most_held() == 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::select! {
                _ = &mut search => panic!("the search waits for the names"),
                read = tokio::time::timeout(Duration::from_secs(30), reads) => {
                    read.expect("the search reads the names");
                }
            }
            // Every search that starts with the first has started by its next poll.
            assert!(futures::poll!(&mut search).is_pending());
            assert_eq!(store.most_held(), 1);

            store.release_reads();
            let at_hand = search.await.expect("Failed to look for the files");
            assert!(at_hand.found.is_empty());
        },
    )
    .await;
}

/// A merge compares the merged branch's tree with the merged one at most once for a file the target
/// deleted, however the branch changed the dependency on it.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_file_is_looked_for_in_whole_trees_once() {
    let linked = Step {
        adds: &[("a.txt", "b.txt", &["base"])],
        ..EDIT_C
    };
    let edited = Step {
        edits: &[Edit::Write("a.txt", "source")],
        adds: &[],
        removes: &[],
    };
    let adds = Step {
        adds: &[("a.txt", "b.txt", &["source"])],
        ..edited
    };
    let removes = Step {
        removes: &[("a.txt", "b.txt", &[])],
        ..edited
    };
    let of_two = Step {
        adds: &[("a.txt", "d.txt", &["source"])],
        removes: &[("a.txt", "b.txt", &[])],
        ..edited
    };
    for (base, source) in [
        (EDIT_C, adds),
        (linked, adds),
        (linked, removes),
        (linked, of_two),
    ] {
        run(
            "a_deleted_file_is_looked_for_in_whole_trees_once",
            &TREE,
            move |instance| async move {
                commit_edits(&instance, &[Edit::Write("d.txt", "d")], "First").await;
                commit_step(&instance, base, "Base").await;
                create_branch(&instance, "feature").await;
                commit_step(&instance, source, "Source").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let deleted = [
                    Edit::Delete("b.txt"),
                    Edit::Delete("d.txt"),
                    Edit::Write("Dir/e.txt", "target"),
                ];
                commit_edits(&instance, &deleted, "Target").await;
                let repository = instance.repository.id;
                count_file_diffs_in(repository);
                count_second_parent_diffs_in(repository);
                assert!(merge_branch(&instance, "feature").await);
                // The history weave of the commit looks for files too, and an offline client makes the
                // merge twice, first on a tree of its own.
                let diffs = file_diffs(repository) - second_parent_diffs(repository);
                assert!(diffs <= 2, "{source:?}: {diffs}");
            },
        )
        .await;
    }
}

/// A merge, its resolves and its commit run no diff of two whole trees to find the dependencies of a
/// file with no custom metadata, whatever they move onto each other, delete or restore.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_of_files_without_metadata_runs_no_diff_of_whole_trees() {
    let deletes_b = Step {
        edits: &[Edit::Delete("b.txt")],
        ..Step::default()
    };
    let edits = |edits| Step {
        edits,
        ..Step::default()
    };
    let moves_onto_b = [deletes_b, edits(&[Edit::Move("a.txt", "b.txt")])];
    let edits_a = [edits(&[Edit::Write("a.txt", "edited")])];
    let edits_b = [edits(&[Edit::Write("b.txt", "edited")])];
    let deletes_a = [edits(&[Edit::Delete("a.txt")])];
    let adds = [edits(&[Edit::Write("new.txt", "source")])];
    let moves_to_new = [edits(&[Edit::Move("a.txt", "new.txt")])];
    let adds_below = [edits(&[Edit::Write("new.txt/below.txt", "source")])];
    let resolved: &'static [&'static [usize]] = &[&[0], &[2]];
    let cases = [
        (moves_onto_b.to_vec(), edits_a.to_vec(), resolved),
        (moves_onto_b.to_vec(), edits_b.to_vec(), resolved),
        (moves_onto_b.to_vec(), deletes_a.to_vec(), resolved),
        (edits_a.to_vec(), deletes_a.to_vec(), &[&[0, 2]]),
        (edits_a.to_vec(), moves_onto_b.to_vec(), resolved),
        (adds.to_vec(), moves_to_new.to_vec(), resolved),
        (adds_below.to_vec(), adds.to_vec(), resolved),
    ];
    let runs = cases.iter().flat_map(|(source, target, resolved)| {
        let resolved = resolved.iter().copied();
        resolved.map(move |resolved| (source.clone(), target.clone(), resolved))
    });
    for (source, target, resolutions) in runs {
        run(
            "a_merge_of_files_without_metadata_runs_no_diff_of_whole_trees",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                for &step in &source {
                    commit_step(&instance, step, "Source").await;
                }
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                for &step in &target {
                    commit_step(&instance, step, "Target").await;
                }
                let repository = instance.repository.id;
                count_file_diffs_in(repository);
                count_second_parent_diffs_in(repository);
                let merged = merge_branch(&instance, "feature").await;
                assert_eq!(file_diffs(repository), 0, "the merge of {source:?}");
                for &resolution in resolutions.iter().filter(|_| !merged) {
                    MERGE_RESOLUTIONS[resolution](&instance, ".").await;
                    assert_eq!(
                        file_diffs(repository),
                        0,
                        "{source:?} onto {target:?} {}",
                        RESOLUTION_NAMES[resolution]
                    );
                }
                if !merged {
                    commit(&instance, "Merged").await.expect("Failed to commit");
                    // The history weave of the commit looks for files too.
                    assert_eq!(
                        file_diffs(repository),
                        second_parent_diffs(repository),
                        "the commit of {source:?} onto {target:?}, {resolutions:?}"
                    );
                }
            },
        )
        .await;
    }
}

/// A revert of an edit undoes what its revision made of the dependencies, in the lists of both
/// files, and leaves those a later revision added.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_undoes_what_the_revision_made_of_the_dependencies() {
    run(
        "a_revert_undoes_what_the_revision_made_of_the_dependencies",
        &TREE,
        |instance| async move {
            let base = edit_a("base", &[("a.txt", "b.txt", &["1", "2"])], &[]);
            commit_step(&instance, base, "Base").await;
            let step = edit_a(
                "edited",
                &[("a.txt", "Dir/d.txt", &[]), ("a.txt", "b.txt", &["3"])],
                &[("a.txt", "b.txt", &["1"])],
            );
            let reverted = commit_step(&instance, step, "Edit").await;
            commit_step(
                &instance,
                Step {
                    adds: &[("Dir/e.txt", "a.txt", &["later"])],
                    ..EDIT_C
                },
                "Later",
            )
            .await;
            let revision = revert(&instance, reverted).await;
            assert_eq!(
                dependencies(&instance, revision).await,
                [
                    "Dir/e.txt -> a.txt [later]".to_string(),
                    "a.txt -> b.txt [1 2]".to_string()
                ]
                .into()
            );
        },
    )
    .await;
}

/// A revert of a delete brings the file back with the dependencies it had, in the lists of both
/// files, though a file added since took its node ID.
#[tokio::test(flavor = "multi_thread")]
async fn a_revert_of_a_delete_brings_the_dependencies_back() {
    run(
        "a_revert_of_a_delete_brings_the_dependencies_back",
        &TREE,
        |instance| async move {
            let base = Step {
                adds: &[("a.txt", "b.txt", &["1"]), ("b.txt", "Dir/d.txt", &[])],
                ..EDIT_C
            };
            let base = commit_step(&instance, base, "Base").await;
            let delete = Step {
                edits: &[Edit::Delete("b.txt")],
                adds: &[],
                removes: &[("a.txt", "b.txt", &[]), ("b.txt", "Dir/d.txt", &[])],
            };
            let deleted = commit_step(&instance, delete, "Delete").await;
            let later = Step {
                edits: &[Edit::Write("z.txt", "z")],
                adds: &[("z.txt", "a.txt", &["later"])],
                removes: &[],
            };
            let later = commit_step(&instance, later, "Later").await;
            assert_eq!(
                node_id_at(&instance, later, "z.txt")
                    .await
                    .expect("the file"),
                node_id_at(&instance, base, "b.txt")
                    .await
                    .expect("the file")
            );
            let reverted = revert(&instance, deleted).await;
            assert_eq!(
                dependencies(&instance, reverted).await,
                [
                    "a.txt -> b.txt [1]".to_string(),
                    "b.txt -> Dir/d.txt []".to_string(),
                    "z.txt -> a.txt [later]".to_string()
                ]
                .into()
            );
        },
    )
    .await;
}

/// A cherry-pick leaves out a dependency on a file the current branch doesn't hold, which an
/// earlier revision of the other branch added.
#[tokio::test(flavor = "multi_thread")]
async fn a_cherry_pick_leaves_out_a_dependency_on_a_file_it_does_not_bring() {
    run(
        "a_cherry_pick_leaves_out_a_dependency_on_a_file_it_does_not_bring",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            commit_edits(&instance, &[Edit::Write("s1.txt", "1")], "Add").await;
            let picked = Step {
                edits: &[Edit::Write("s2.txt", "2")],
                adds: &[("s2.txt", "s1.txt", &[]), ("s2.txt", "b.txt", &[])],
                removes: &[],
            };
            let picked = commit_step(&instance, picked, "Depend").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_step(&instance, ADD_OTHERS, "Target").await;
            let revision = cherry_pick(&instance, picked, "Pick").await;
            assert_eq!(
                dependencies(&instance, revision).await,
                [
                    "s2.txt -> b.txt []".to_string(),
                    "t2.txt -> t1.txt [own]".to_string()
                ]
                .into()
            );
        },
    )
    .await;
}

/// A dependency follows a file by its file ID alone: an earlier merge gave it another node ID on
/// the target, which then moved it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_follows_a_moved_file_with_another_node_id() {
    run(
        "a_dependency_follows_a_moved_file_with_another_node_id",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            commit_edits(
                &instance,
                &[Edit::Write("s1.txt", "1"), Edit::Write("s2.txt", "2")],
                "Add",
            )
            .await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            commit_step(&instance, ADD_OTHERS, "Target").await;
            assert!(merge_branch(&instance, "feature").await);
            commit_edits(&instance, &[Edit::Move("s2.txt", "Dir/moved.txt")], "Move").await;
            let moved = current(&instance).await;

            switch_to(&instance, "feature").await;
            let step = Step {
                edits: &[Edit::Write("s1.txt", "edited")],
                adds: &[("s1.txt", "s2.txt", &["x"])],
                removes: &[],
            };
            let source = commit_step(&instance, step, "Depend").await;
            assert_ne!(
                node_id_at(&instance, source, "s2.txt")
                    .await
                    .expect("the file"),
                node_id_at(&instance, moved, "Dir/moved.txt")
                    .await
                    .expect("the file")
            );
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            assert!(merge_branch(&instance, "feature").await);
            assert_eq!(
                dependencies(&instance, current(&instance).await).await,
                [
                    "s1.txt -> Dir/moved.txt [x]".to_string(),
                    "t2.txt -> t1.txt [own]".to_string()
                ]
                .into()
            );
        },
    )
    .await;
}

/// The rest of a file's custom metadata is the merged branch's where the merge takes the file's
/// change, beside the dependencies of both.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_leaves_the_other_custom_metadata_as_it_is() {
    run(
        "a_merge_leaves_the_other_custom_metadata_as_it_is",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            write(&instance, "a.txt", "source");
            stage(&instance, &instance.path).await;
            set_owner(&instance, "a.txt", "feature").await;
            depend(&instance, &[("a.txt", "b.txt", &["x"])], false).await;
            commit(&instance, "Source").await.expect("Failed to commit");
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            write(&instance, "c.txt", "target");
            stage(&instance, &instance.path).await;
            set_owner(&instance, "a.txt", "main").await;
            depend(&instance, &[("a.txt", "Dir/d.txt", &["y"])], false).await;
            commit(&instance, "Target").await.expect("Failed to commit");

            assert!(merge_branch(&instance, "feature").await);
            let merged = current(&instance).await;
            assert_eq!(
                metadata(&instance, merged, "a.txt")
                    .await
                    .get_string("owner")
                    .expect("the owner"),
                "feature"
            );
            assert_eq!(
                dependencies(&instance, merged).await,
                [
                    "a.txt -> Dir/d.txt [y]".to_string(),
                    "a.txt -> b.txt [x]".to_string()
                ]
                .into()
            );
        },
    )
    .await;
}

/// Lists `on` under `key` for the file at `path` of the staged revision, with no tags, by the node
/// ID it has in `revision`, as a client that copied a merged file's lists as they were left it, and
/// lists nothing else there.
async fn list_as_in(instance: &Instance, (path, on): (&str, &str), key: &str, revision: Hash) {
    let tree = next_tree(&instance.repository).await;
    let node = tree
        .find_node_link(instance.repository.clone(), path)
        .await
        .expect("Failed to find the file")
        .node;
    let mut list = DependencyData::new();
    list.add(
        node_id_at(instance, revision, on)
            .await
            .expect("Failed to find the other file"),
        &[],
    );
    store_dependency_data(instance.repository.clone(), &tree, node, key, &list)
        .await
        .expect("Failed to store the list");
    store_as_staged(&instance.repository, &tree).await;
}

/// A dependency a merge by an earlier client left on a branch under the main branch's node ID,
/// where it names another file, is no change of the branch: a merge back leaves the main branch's
/// own.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_an_earlier_merge_misnumbered_is_no_change() {
    run(
        "a_dependency_an_earlier_merge_misnumbered_is_no_change",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            commit_step(&instance, ADD_OTHERS, "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let main = Step {
                edits: &[Edit::Write("s1.txt", "1"), Edit::Write("s2.txt", "2")],
                adds: &[("s1.txt", "s2.txt", &[])],
                removes: &[],
            };
            let main = commit_step(&instance, main, "Main").await;

            switch_to(&instance, "feature").await;
            start_merge(&instance, branch::DEFAULT_DEFAULT_NAME, true)
                .await
                .expect("Failed to merge");
            list_as_in(&instance, ("s1.txt", "s2.txt"), DEPENDENCIES_KEY, main).await;
            list_as_in(&instance, ("s2.txt", "s1.txt"), DEPENDENTS_KEY, main).await;
            commit(&instance, "Merge").await.expect("Failed to commit");
            commit_edits(&instance, &[Edit::Write("s1.txt", "edited")], "Edit").await;

            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            assert!(merge_branch(&instance, "feature").await);
            assert_eq!(
                dependencies(&instance, current(&instance).await).await,
                [
                    "s1.txt -> s2.txt []".to_string(),
                    "t2.txt -> t1.txt [own]".to_string()
                ]
                .into()
            );
        },
    )
    .await;
}

/// A dependency a branch took from one file and gave another of the same node ID there is a change
/// of the branch, though its list holds the same node ID as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_dependency_moved_to_a_file_of_the_same_node_id_is_a_change() {
    run(
        "a_dependency_moved_to_a_file_of_the_same_node_id_is_a_change",
        &TREE,
        |instance| async move {
            create_branch(&instance, "feature").await;
            let feature = commit_edits(&instance, &[Edit::Write("s1.txt", "1")], "Feature").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let main = Step {
                edits: &[Edit::Write("a.txt", "main"), Edit::Write("t1.txt", "1")],
                adds: &[("a.txt", "t1.txt", &[])],
                removes: &[],
            };
            let main = commit_step(&instance, main, "Main").await;
            assert_eq!(
                node_id_at(&instance, feature, "s1.txt")
                    .await
                    .expect("the file"),
                node_id_at(&instance, main, "t1.txt")
                    .await
                    .expect("the file")
            );
            switch_to(&instance, "feature").await;
            assert!(merge_branch(&instance, branch::DEFAULT_DEFAULT_NAME).await);
            let swap = Step {
                edits: &[Edit::Write("a.txt", "feature")],
                adds: &[("a.txt", "s1.txt", &[])],
                removes: &[("a.txt", "t1.txt", &[])],
            };
            commit_step(&instance, swap, "Swap").await;

            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            assert!(merge_branch(&instance, "feature").await);
            assert_eq!(
                dependencies(&instance, current(&instance).await).await,
                ["a.txt -> s1.txt []".to_string()].into()
            );
        },
    )
    .await;
}

/// A merge of an offline client that can't read a dependency list it merges fails before it changes
/// anything: a long list of the merged branch, or the metadata of a file the merge gives a dependency.
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_cannot_read_a_list_fails() {
    let [on_b, on_d] = long_dependencies();
    let adds: &'static [Edge] = vec![on_b[0], on_d[0]].leak();
    for of_other in [false, true] {
        run(
            "a_merge_that_cannot_read_a_list_fails",
            &TREE,
            move |instance| async move {
                create_branch(&instance, "feature").await;
                let source = Step {
                    edits: &[
                        Edit::Write("a.txt", "edited"),
                        Edit::Write("c.txt", "source"),
                    ],
                    adds,
                    removes: &[],
                };
                let source = commit_step(&instance, source, "Source").await;
                switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
                let target = Step {
                    edits: &[Edit::Write("Dir/e.txt", "target")],
                    adds: &[("b.txt", "Dir/e.txt", &["target"])],
                    removes: &[],
                };
                let target = commit_step(&instance, target, "Target").await;
                let lost = if of_other {
                    let tree = revision_state(&instance, target).await;
                    let node = node_id_at(&instance, target, "b.txt").await;
                    tree.file_metadata_hash(instance.repository.clone(), node.expect("b.txt"))
                        .await
                        .expect("Failed to read the metadata")
                } else {
                    let list = metadata(&instance, source, "a.txt").await;
                    let list = list.get_address(DEPENDENCIES_KEY);
                    list.expect("a list in the store").hash
                };
                drop_fragment(&instance.repository, lost).await;

                let merged = try_merge_branch(&instance, "feature").await;
                assert!(
                    merged.as_ref().is_err_and(|error| error.is_not_connected()),
                    "{merged:?}"
                );
                assert_eq!(
                    lore_revision::instance::load_staged_revision(&instance.repository)
                        .await
                        .expect("Failed to load the staged revision"),
                    None
                );
                let held = std::fs::read_to_string(instance.path.join("a.txt"));
                assert_eq!(held.expect("Failed to read a file"), "a.txt");
            },
        )
        .await;
    }
}

/// Drops the metadata of the file at `lost` in `revision` from the store, and asserts that `call`
/// then fails as an offline one, and leaves nothing staged and the working tree as it was.
async fn assert_refused_without(
    instance: &Instance,
    (revision, lost): (Hash, &str),
    case: &str,
    call: impl AsyncFnOnce() -> Result<Hash, MergeError>,
) {
    let tree = revision_state(instance, revision).await;
    let node = node_id_at(instance, revision, lost).await.expect(lost);
    let held = tree.file_metadata_hash(instance.repository.clone(), node);
    drop_fragment(&instance.repository, held.await.expect("the metadata")).await;
    let files = async || -> BTreeMap<String, String> {
        let paths = paths_and_ids(instance, revision, |_| true)
            .await
            .into_iter();
        let held = |path: String| {
            let content = std::fs::read_to_string(instance.path.join(&path));
            (path, content.unwrap_or_default())
        };
        paths.map(|(path, ..)| held(path)).collect()
    };
    let before = files().await;

    let answered = call().await;
    assert!(
        answered
            .as_ref()
            .is_err_and(|error| error.is_not_connected()),
        "{case}: {answered:?}"
    );
    let staged = lore_revision::instance::load_staged_revision(&instance.repository);
    assert_eq!(staged.await.expect("the staged revision"), None, "{case}");
    assert_eq!(files().await, before, "{case}");
}

/// An offline merge of a file added out of view fails before it changes anything where the store
/// lacks the metadata of a file it depends on.
#[tokio::test(flavor = "multi_thread")]
async fn an_offline_merge_of_a_file_added_out_of_view_changes_nothing() {
    run(
        "an_offline_merge_of_a_file_added_out_of_view_changes_nothing",
        &TREE,
        |mut instance| async move {
            let base = Step {
                adds: &[("a.txt", "b.txt", &["base"])],
                ..EDIT_C
            };
            commit_step(&instance, base, "Base").await;
            create_branch(&instance, "feature").await;
            let source = Step {
                edits: &[
                    Edit::Write("Dir/new.txt", "new"),
                    Edit::Write("Dir/d.txt", "source"),
                    Edit::Write("c.txt", "source"),
                ],
                adds: &[("Dir/new.txt", "b.txt", &["source"])],
                removes: &[],
            };
            commit_step(&instance, source, "Source").await;
            switch_to(&instance, branch::DEFAULT_DEFAULT_NAME).await;
            let edit = [Edit::Write("Dir/e.txt", "target")];
            let target = commit_edits(&instance, &edit, "Target").await;
            exclude(&mut instance, "Dir");
            let merge = async || try_merge_branch(&instance, "feature").await;
            assert_refused_without(&instance, (target, "b.txt"), "b.txt", merge).await;
        },
    )
    .await;
}

/// Sets the file metadata key `owner` of the staged file at `path`.
async fn set_owner(instance: &Instance, path: &str, owner: &str) {
    set_metadata(instance, path, ("owner", owner), MetadataType::String).await;
}

/// Sets a key of the custom metadata of the file at `path` to a value of the type `value_type` in
/// the staged revision.
async fn set_metadata(
    instance: &Instance,
    path: &str,
    (key, value): (&str, &str),
    value_type: MetadataType,
) {
    let path = instance.path.join(path);
    lore_revision::metadata::set::set_file(
        instance.repository.clone(),
        &instance.write_token,
        &[path.to_str().expect("UTF-8")],
        &[key.as_bytes()],
        &[value.as_bytes()],
        &[value_type],
        &[1],
    )
    .await
    .expect("Failed to set the file metadata");
}

/// The custom metadata of the file at `path` in `revision`.
async fn metadata(instance: &Instance, revision: Hash, path: &str) -> Metadata {
    let node = node_id_at(instance, revision, path)
        .await
        .expect("Failed to find the file");
    let hash = revision_state(instance, revision)
        .await
        .file_metadata_hash(instance.repository.clone(), node)
        .await
        .expect("Failed to read the file metadata");
    Metadata::deserialize(instance.repository.clone(), hash)
        .await
        .expect("Failed to read the metadata")
}
