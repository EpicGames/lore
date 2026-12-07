// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! Which revision each side of a 3-way diff's changes and conflicts holds its node in, as the
//! flags of each change mark it.

use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::change::FileAction;
use lore_revision::change::Flags;
use lore_revision::change::NodeChange;
use lore_revision::change::NodeChangeState;
use lore_revision::node::INVALID_NODE;
use lore_revision::revision::DiffResult;
use lore_revision::revision::Joined;
use lore_revision::revision::LinkSettlement;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit_edits;
use super::instance::create_branch;
use super::instance::node_id_at;
use super::instance::run;
use super::instance::switch_to;

const LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n8\nnine\nten\n";
const FIRST_EDITED: &str = "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n8\nnine\nten\n";
const LAST_EDITED: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n8\nnine\nTEN\n";

/// The 3-way diff of the branch `feature` into the main branch, with auto-resolve where
/// `auto_resolve` says, of `feature_edits` and `main_commits`, each committed in turn, made on a
/// base holding `a.txt` and `d/a.txt`.
async fn diff(
    instance: &Instance,
    feature_edits: &[Edit],
    main_commits: &[&[Edit]],
    auto_resolve: bool,
) -> DiffResult {
    commit_edits(
        instance,
        &[Edit::Write("a.txt", LINES), Edit::Write("d/a.txt", LINES)],
        "Base",
    )
    .await;
    create_branch(instance, "feature").await;
    let feature = commit_edits(instance, feature_edits, "Feature").await;
    switch_to(instance, branch::DEFAULT_DEFAULT_NAME).await;
    let mut main = Hash::default();
    for edits in main_commits {
        main = commit_edits(instance, edits, "Main").await;
    }
    let id = async |name: &str| {
        branch::resolve(instance.repository.clone(), name)
            .await
            .expect("the branch")
            .id
    };
    let diff = branch::diff3_collect(
        instance.repository.clone(),
        id("feature").await,
        feature,
        id(branch::DEFAULT_DEFAULT_NAME).await,
        main,
        None,
        false,
        auto_resolve,
    )
    .await
    .expect("the branch diff");
    assert_sides_in_their_revisions(&diff).await;
    diff
}

/// Asserts that each side of each change and conflict of `diff` that holds a node holds it in the
/// revision its change's flags name: a `from` side in the target revision where `FromTarget`
/// marks it and in the base otherwise, a `to` side in the target revision where `ToTarget` marks
/// it and in the source otherwise. A directory delete whose `from` side `FromTarget` marks names
/// the node the target revision holds at the directory's path.
async fn assert_sides_in_their_revisions(diff: &DiffResult) {
    let in_revision = |side: &NodeChangeState, revision: Hash, change: &NodeChange| {
        assert!(
            side.mapping.node == INVALID_NODE || side.mapping.state.revision() == revision,
            "{change:#?}"
        );
    };
    let changes = diff.changes.iter().chain(
        diff.conflicts
            .iter()
            .flat_map(|(source, target)| [source, target]),
    );
    for change in changes {
        let marked = |bit: Flags, target: Hash, otherwise: Hash| {
            if change.flags.contains(bit) {
                target
            } else {
                otherwise
            }
        };
        in_revision(
            &change.from,
            marked(Flags::FromTarget, diff.target, diff.base),
            change,
        );
        in_revision(
            &change.to,
            marked(Flags::ToTarget, diff.target, diff.source),
            change,
        );
        if change.action == FileAction::Delete
            && change.from.flags.is_directory()
            && change.flags.contains(Flags::FromTarget)
        {
            let from = &change.from.mapping;
            let held = from
                .state
                .find_node_link(from.repository.clone(), from.path.as_str())
                .await
                .expect("the deleted directory");
            assert_eq!(held.node, from.node, "{change:#?}");
        }
    }
}

/// The flags of the side bits on the change of `diff` at `path`.
fn sides_of(diff: &DiffResult, path: &str) -> Flags {
    diff.changes
        .iter()
        .find(|change| change.path().as_str() == path)
        .unwrap_or_else(|| panic!("no change at {path}: {:#?}", diff.changes))
        .flags
        & (Flags::FromTarget | Flags::ToTarget)
}

/// The source branch's own change stands on the base and its own revision, and the join marks
/// each of the target branch's changes as one on the target's revision.
#[tokio::test]
async fn each_branch_s_own_change_stands_on_its_revisions() {
    run("diff3_sides_own_changes", &["seed.txt"], async |instance| {
        let diff = diff(
            &instance,
            &[Edit::Write("a.txt", FIRST_EDITED)],
            &[&[Edit::Write("d/a.txt", FIRST_EDITED)]],
            false,
        )
        .await;
        assert_eq!(sides_of(&diff, "a.txt"), Flags::None);

        let [state_base, state_target] = [diff.base, diff.target].map(|revision| {
            let repository = instance.repository.clone();
            async move {
                lore_revision::state::State::deserialize(repository, revision)
                    .await
                    .expect("the revision")
            }
        });
        let target_changes = lore_revision::state::diff_collect(
            instance.repository.clone(),
            state_base.await,
            instance.repository.clone(),
            state_target.await,
            None,
            lore_revision::filter::FilterMode::Full,
        )
        .await
        .expect("the target branch's changes");
        let mut joined = Joined::new(0, LinkSettlement::Tree);
        for change in target_changes {
            joined
                .join(&[], change, Err(0), false)
                .await
                .expect("the join");
        }
        assert!(!joined.target_changes.is_empty());
        assert!(
            joined
                .target_changes
                .iter()
                .all(|change| change.flags.contains(Flags::ToTarget)),
            "{:#?}",
            joined.target_changes
        );
    })
    .await;
}

/// The source branch's edit of a file the target branch moves, or moves alike, stands on the
/// target's node where the move put the file, and on the source's own content.
#[tokio::test]
async fn an_edit_following_a_move_stands_on_the_target_s_node() {
    for (name, feature_edits) in [
        (
            "diff3_sides_followed_move",
            &[Edit::Write("a.txt", FIRST_EDITED)][..],
        ),
        (
            "diff3_sides_same_move",
            &[
                Edit::Write("a.txt", FIRST_EDITED),
                Edit::Move("a.txt", "b.txt"),
            ][..],
        ),
    ] {
        run(name, &["seed.txt"], async move |instance| {
            let diff = diff(
                &instance,
                feature_edits,
                &[&[Edit::Move("a.txt", "b.txt")]],
                false,
            )
            .await;
            assert_eq!(sides_of(&diff, "b.txt"), Flags::FromTarget, "{name}");
        })
        .await;
    }
}

/// The source branch's delete of a file the target branch moves conflicts on the target's node
/// where the move put the file, and the target's side of the conflict stands on its revision.
#[tokio::test]
async fn a_delete_of_a_moved_file_conflicts_on_the_target_s_node() {
    run(
        "diff3_sides_moved_delete",
        &["seed.txt"],
        async |instance| {
            let diff = diff(
                &instance,
                &[Edit::Delete("a.txt")],
                &[&[Edit::Move("a.txt", "b.txt")]],
                true,
            )
            .await;
            let [(source, target)] = &diff.conflicts[..] else {
                panic!("{diff:#?}");
            };
            assert_eq!(source.flags, Flags::Conflict | Flags::FromTarget);
            assert_eq!(target.flags, Flags::Conflict | Flags::ToTarget);
        },
    )
    .await;
}

/// The source branch's move of a file the target branch edits in place stands on the target's
/// node at both ends, holding the target's content.
#[tokio::test]
async fn a_move_of_a_file_the_target_edits_stands_on_the_target_s_node() {
    run(
        "diff3_sides_moved_edited",
        &["seed.txt"],
        async |instance| {
            let diff = diff(
                &instance,
                &[Edit::Move("a.txt", "b.txt")],
                &[&[Edit::Write("a.txt", FIRST_EDITED)]],
                false,
            )
            .await;
            assert_eq!(
                sides_of(&diff, "b.txt"),
                Flags::FromTarget | Flags::ToTarget
            );
        },
    )
    .await;
}

/// The source branch's change of a file's executable bit, where the target branch edits the file,
/// stands on the target's node at both ends.
#[cfg(unix)]
#[tokio::test]
async fn a_mode_change_of_a_file_the_target_edits_stands_on_the_target_s_node() {
    run("diff3_sides_mode", &["seed.txt"], async |instance| {
        let diff = diff(
            &instance,
            &[Edit::Chmod("a.txt", true)],
            &[&[Edit::Write("a.txt", FIRST_EDITED)]],
            false,
        )
        .await;
        assert_eq!(
            sides_of(&diff, "a.txt"),
            Flags::FromTarget | Flags::ToTarget
        );
    })
    .await;
}

/// Two edits of one line conflict, the target's side on its revision, and with auto-resolve two
/// edits of other lines resolve to a change on the target's revision.
#[tokio::test]
async fn a_conflict_s_target_side_stands_on_its_revision_resolved_or_not() {
    for (name, feature_edit, main_edit, auto_resolve) in [
        ("diff3_sides_conflict", "ONE!\n", FIRST_EDITED, false),
        ("diff3_sides_resolved", FIRST_EDITED, LAST_EDITED, true),
    ] {
        run(name, &["seed.txt"], async move |instance| {
            let diff = diff(
                &instance,
                &[Edit::Write("a.txt", feature_edit)],
                &[&[Edit::Write("a.txt", main_edit)]],
                auto_resolve,
            )
            .await;
            if auto_resolve {
                assert!(diff.conflicts.is_empty(), "{diff:#?}");
                assert_eq!(sides_of(&diff, "a.txt"), Flags::ToTarget);
            } else {
                let [(source, target)] = &diff.conflicts[..] else {
                    panic!("{diff:#?}");
                };
                assert_eq!(source.flags, Flags::Conflict);
                assert_eq!(target.flags, Flags::Conflict | Flags::ToTarget);
            }
        })
        .await;
    }
}

/// A directory the source branch deletes after moving its file out, where the target branch edits
/// the file, is deleted from the target's tree.
#[tokio::test]
async fn a_directory_delete_takes_its_from_side_from_the_target() {
    run(
        "diff3_sides_directory_delete",
        &["seed.txt"],
        async |instance| {
            let diff = diff(
                &instance,
                &[Edit::Move("d/a.txt", "moved.txt"), Edit::Delete("d")],
                &[&[Edit::Write("d/a.txt", FIRST_EDITED)]],
                false,
            )
            .await;
            assert_eq!(sides_of(&diff, "d"), Flags::FromTarget);
        },
    )
    .await;
}

/// A directory the source branch deletes after moving its file out, where the target branch edits
/// the file after deleting the directory and making it again, is deleted from the target's tree,
/// as the node the target's tree holds at its path, where the base's node ID names another file in
/// the target's tree.
#[tokio::test]
async fn a_directory_delete_from_the_target_names_the_target_s_node() {
    run(
        "diff3_sides_directory_made_again",
        &["seed.txt"],
        async |instance| {
            let diff = diff(
                &instance,
                &[Edit::Move("d/a.txt", "moved.txt"), Edit::Delete("d")],
                &[
                    &[
                        Edit::Write("x/keep.txt", LINES),
                        Edit::Move("d/a.txt", "x/a.txt"),
                        Edit::Delete("d"),
                    ],
                    &[Edit::Write("f.txt", LINES)],
                    &[
                        Edit::Move("x", "d"),
                        Edit::Delete("d/keep.txt"),
                        Edit::Write("d/a.txt", FIRST_EDITED),
                    ],
                ],
                false,
            )
            .await;
            let at = async |revision: Hash, path: &str| {
                node_id_at(&instance, revision, path)
                    .await
                    .expect("the path")
            };
            assert_eq!(at(diff.base, "d").await, at(diff.target, "f.txt").await);
            assert_eq!(sides_of(&diff, "d"), Flags::FromTarget);
        },
    )
    .await;
}
