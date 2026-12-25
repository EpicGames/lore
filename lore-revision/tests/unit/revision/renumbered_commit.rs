// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The commit's test point that renumbers nodes a test armed: the revision holds each at its new
//! ID with its file ID, its delta names a changed node by its new ID and a deletion by its ID in
//! the first parent, and the next revision's history points at the new ID.

use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::change::FileAction;
use lore_revision::change::Flags;
use lore_revision::commit::test_util::RenumberTarget;
use lore_revision::commit::test_util::Renumbering;
use lore_revision::commit::test_util::arm_renumbering;
use lore_revision::commit::test_util::take_renumbered;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeDelta;

use super::instance::Edit;
use super::instance::Instance;
use super::instance::commit;
use super::instance::commit_edits;
use super::instance::current;
use super::instance::first_parent_history;
use super::instance::node_at;
use super::instance::node_id_at;
use super::instance::revision_state;
use super::instance::run;
use super::instance::stage;
use super::instance::stage_and_commit;
use super::instance::sync_to;
use super::instance::with_flags;
use super::instance::write;

/// The entries of the delta of `revision`, each its node, its action and its flags.
async fn delta(instance: &Instance, revision: Hash) -> Vec<(u32, u16, u16)> {
    revision_state(instance, revision)
        .await
        .delta_block(instance.repository.clone())
        .await
        .expect("the delta")
        .to_aligned::<NodeDelta>()
        .as_type_slice::<NodeDelta>()
        .iter()
        .map(|entry| (entry.node, entry.action, entry.flags))
        .collect()
}

/// The files the fixture starts from, each holding its own path.
const TREE: [&str; 4] = ["Dir/a.txt", "Dir/b.txt", "Dir/Sub/c.txt", "Top.txt"];

/// How many files [`commit_fill`] adds: more than the first node block holds.
const FILL: usize = BLOCK_NODE_COUNT + 8;

/// Commits [`FILL`] files below `Fill`, which fill the first node block, answering the revision.
async fn commit_fill(instance: &Instance) -> Hash {
    for index in 0..FILL {
        let path = format!("Fill/f{index:03}");
        write(instance, &path, &path);
    }
    stage_and_commit(instance, &instance.path, "Fill").await
}

/// A commit armed to renumber an edited file into a new block, an unchanged file in its own block
/// and a directory into another block holds each at its new ID, each file with its file ID and the
/// directory with its children, records the edit under the edited file's new ID and a deletion
/// under the deleted file's ID in the first parent, and records nothing for a node that only
/// changed its ID. The history the commit weaves names each file's ID in the first parent, and
/// the next revision's history of the edited file points at its new ID in that revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_renumbers_the_armed_nodes_and_its_delta_names_their_new_ids() {
    run(
        "a_commit_renumbers_the_armed_nodes_and_its_delta_names_their_new_ids",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let (edited, unchanged, deleted, directory) = (
                node_id_at(&instance, first, "Dir/a.txt")
                    .await
                    .expect("a.txt"),
                node_id_at(&instance, first, "Top.txt")
                    .await
                    .expect("Top.txt"),
                node_id_at(&instance, first, "Dir/b.txt")
                    .await
                    .expect("b.txt"),
                node_id_at(&instance, first, "Dir/Sub").await.expect("Sub"),
            );
            let file_ids = [
                node_at(&instance, first, "Dir/a.txt").await.address.context,
                node_at(&instance, first, "Top.txt").await.address.context,
            ];
            arm_renumbering(
                instance.repository.id,
                vec![
                    Renumbering {
                        path: "Dir/a.txt".into(),
                        to: RenumberTarget::FreshBlock,
                    },
                    Renumbering {
                        path: "Top.txt".into(),
                        to: RenumberTarget::SameBlock,
                    },
                    Renumbering {
                        path: "Dir/Sub".into(),
                        to: RenumberTarget::FreshBlock,
                    },
                ],
            );
            let second = commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "edited"),
                    Edit::Delete("Dir/b.txt"),
                ],
                "Renumber",
            )
            .await;

            let renumbered = take_renumbered(instance.repository.id);
            assert_eq!(renumbered.len(), 3);
            assert!(
                renumbered.iter().all(|done| done.to.is_some()),
                "{renumbered:?}"
            );
            let (edited_now, unchanged_now, directory_now) = (
                node_id_at(&instance, second, "Dir/a.txt")
                    .await
                    .expect("a.txt"),
                node_id_at(&instance, second, "Top.txt")
                    .await
                    .expect("Top.txt"),
                node_id_at(&instance, second, "Dir/Sub").await.expect("Sub"),
            );
            assert_ne!(edited_now, edited);
            assert_ne!(unchanged_now, unchanged);
            assert_ne!(directory_now, directory);
            assert_eq!(NodeBlock::index(unchanged_now), NodeBlock::index(unchanged));
            assert_eq!(
                NodeBlock::index(directory_now),
                NodeBlock::index(edited_now),
                "the second renumbering into a new block takes the block the first added"
            );
            assert_eq!(
                [
                    node_at(&instance, second, "Dir/a.txt")
                        .await
                        .address
                        .context,
                    node_at(&instance, second, "Top.txt").await.address.context,
                ],
                file_ids
            );
            assert_eq!(
                node_at(&instance, second, "Dir/Sub/c.txt").await.parent,
                directory_now
            );

            let delta = delta(&instance, second).await;
            assert!(
                delta.contains(&(edited_now, FileAction::Keep as u16, Flags::Modify.bits())),
                "{delta:?}"
            );
            assert!(
                delta.contains(&(deleted, FileAction::Delete as u16, 0)),
                "{delta:?}"
            );
            for node in [unchanged_now, unchanged, directory, directory_now] {
                assert!(
                    delta.iter().all(|entry| entry.0 != node),
                    "{node} in {delta:?}"
                );
            }
            assert!(
                delta
                    .iter()
                    .all(|entry| entry.0 != edited || entry.1 == FileAction::Delete as u16),
                "{delta:?}"
            );

            assert_eq!(
                first_parent_history(&instance, second, "Dir/a.txt").await,
                (first, edited),
                "the weave writes the edited file's history record before the renumbering moves it"
            );
            assert_eq!(
                first_parent_history(&instance, second, "Top.txt").await,
                (first, unchanged)
            );

            let third = commit_edits(&instance, &[Edit::Write("Top.txt", "edited")], "Next").await;
            let edited_then = node_id_at(&instance, third, "Dir/a.txt")
                .await
                .expect("a.txt");
            assert_eq!(edited_then, edited_now, "the next revision keeps the ID");
            assert_eq!(
                first_parent_history(&instance, third, "Dir/a.txt").await,
                (second, edited_now)
            );
        },
    )
    .await;
}

/// A commit armed to renumber an added file, a file moved to another directory and a renamed
/// directory records each one's change under its new ID, the add as an add and each move as a
/// move, and the renamed directory's child names its new ID. The moved file takes the slot the
/// added file left, and the commit records the add under the added file's new ID and the move
/// under that slot's, and no change under an ID a renumbered node left that no other took.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_records_an_add_and_moves_of_renumbered_nodes_under_their_new_ids() {
    run(
        "a_commit_records_an_add_and_moves_of_renumbered_nodes_under_their_new_ids",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let (moved_file, moved_directory) = (
                node_id_at(&instance, first, "Top.txt")
                    .await
                    .expect("Top.txt"),
                node_id_at(&instance, first, "Dir/Sub").await.expect("Sub"),
            );
            arm_renumbering(
                instance.repository.id,
                vec![
                    Renumbering {
                        path: "Dir/new.txt".into(),
                        to: RenumberTarget::FreshBlock,
                    },
                    Renumbering {
                        path: "Dir/Top.txt".into(),
                        to: RenumberTarget::SameBlock,
                    },
                    Renumbering {
                        path: "Dir/Moved".into(),
                        to: RenumberTarget::FreshBlock,
                    },
                ],
            );
            let second = commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/new.txt", "new"),
                    Edit::Move("Top.txt", "Dir/Top.txt"),
                    Edit::Move("Dir/Sub", "Dir/Moved"),
                ],
                "Renumber",
            )
            .await;

            let renumbered = take_renumbered(instance.repository.id);
            let now = [
                node_id_at(&instance, second, "Dir/new.txt")
                    .await
                    .expect("new.txt"),
                node_id_at(&instance, second, "Dir/Top.txt")
                    .await
                    .expect("Top.txt"),
                node_id_at(&instance, second, "Dir/Moved")
                    .await
                    .expect("Moved"),
            ];
            assert_eq!(
                renumbered.iter().map(|done| done.to).collect::<Vec<_>>(),
                now.map(Some),
                "{renumbered:?}"
            );
            assert_eq!(renumbered[1].from, moved_file);
            assert_eq!(renumbered[2].from, moved_directory);
            assert_eq!(
                now[1], renumbered[0].from,
                "the moved file takes the slot the added file left"
            );
            assert!(
                renumbered.iter().all(|done| done.to != Some(done.from)),
                "{renumbered:?}"
            );
            assert_eq!(
                node_at(&instance, second, "Dir/Moved/c.txt").await.parent,
                now[2]
            );

            let delta = delta(&instance, second).await;
            let actions = |node| {
                delta
                    .iter()
                    .filter(|entry| entry.0 == node)
                    .map(|entry| entry.1)
                    .collect::<Vec<_>>()
            };
            assert_eq!(actions(now[0]), [FileAction::Add as u16], "{delta:?}");
            assert_eq!(actions(now[1]), [FileAction::Move as u16], "{delta:?}");
            assert_eq!(actions(now[2]), [FileAction::Move as u16], "{delta:?}");
            for done in renumbered.iter().filter(|done| !now.contains(&done.from)) {
                assert!(actions(done.from).is_empty(), "{} in {delta:?}", done.from);
            }
        },
    )
    .await;
}

/// A commit armed to renumber a node twice, and another node into the slot the first left,
/// records each node's change under its last ID, so one ID names the second node's change, and
/// takes the slot each target names: the slot left, another block's, and a given block's.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_renumbering_a_node_twice_records_its_change_under_its_last_id() {
    run(
        "a_commit_renumbering_a_node_twice_records_its_change_under_its_last_id",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let left = node_id_at(&instance, first, "Dir/a.txt")
                .await
                .expect("a.txt");
            arm_renumbering(
                instance.repository.id,
                vec![
                    Renumbering {
                        path: "Dir/a.txt".into(),
                        to: RenumberTarget::FreshBlock,
                    },
                    Renumbering {
                        path: "Dir/b.txt".into(),
                        to: RenumberTarget::BlockLeftBy(0),
                    },
                    Renumbering {
                        path: "Dir/a.txt".into(),
                        to: RenumberTarget::OtherBlock,
                    },
                    Renumbering {
                        path: "Top.txt".into(),
                        to: RenumberTarget::Block(0),
                    },
                ],
            );
            let second = commit_edits(
                &instance,
                &[
                    Edit::Write("Dir/a.txt", "edited"),
                    Edit::Write("Dir/b.txt", "edited"),
                ],
                "Renumber",
            )
            .await;

            let renumbered = take_renumbered(instance.repository.id);
            assert!(
                renumbered.iter().all(|done| done.to.is_some()),
                "{renumbered:?}"
            );
            let (a, b) = (
                node_id_at(&instance, second, "Dir/a.txt")
                    .await
                    .expect("a.txt"),
                node_id_at(&instance, second, "Dir/b.txt")
                    .await
                    .expect("b.txt"),
            );
            assert_eq!(b, left, "b takes the slot a left");
            assert_eq!(Some(a), renumbered[2].to);
            assert_ne!(
                NodeBlock::index(a),
                NodeBlock::index(renumbered[0].to.expect("moved"))
            );
            assert_eq!(renumbered[3].to.map(NodeBlock::index), Some(0));

            let delta = delta(&instance, second).await;
            for node in [a, b] {
                assert!(
                    delta.contains(&(node, FileAction::Keep as u16, Flags::Modify.bits())),
                    "{node} in {delta:?}"
                );
            }
            let first_move = renumbered[0].to.expect("moved");
            assert!(
                delta.iter().all(|entry| entry.0 != first_move),
                "{first_move} in {delta:?}"
            );
        },
    )
    .await;
}

/// A commit armed to renumber a node into a block that can give up no slot leaves the node where
/// it is and reports the renumbering left out.
#[tokio::test(flavor = "multi_thread")]
async fn a_renumbering_into_a_full_block_is_left_out() {
    run(
        "a_renumbering_into_a_full_block_is_left_out",
        &TREE,
        |instance| async move {
            let filled = commit_fill(&instance).await;
            let top = node_id_at(&instance, filled, "Top.txt")
                .await
                .expect("Top.txt");
            assert_eq!(NodeBlock::index(top), 0);
            arm_renumbering(
                instance.repository.id,
                vec![Renumbering {
                    path: "Top.txt".into(),
                    to: RenumberTarget::Block(0),
                }],
            );
            let next = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Next").await;

            let renumbered = take_renumbered(instance.repository.id);
            assert_eq!(renumbered.len(), 1);
            assert_eq!(renumbered[0].to, None);
            assert_eq!(
                node_id_at(&instance, next, "Top.txt")
                    .await
                    .expect("Top.txt"),
                top
            );
        },
    )
    .await;
}

/// A forced commit of changes staged on an earlier revision, a tree built on another revision than
/// its first parent, whose recorded delta isn't its staged changes, refuses a renumbering armed for
/// it as internal, and the same commit, the renumbering taken by the refusal, then succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn a_renumbering_armed_for_a_tree_built_on_another_revision_is_refused() {
    run(
        "a_renumbering_armed_for_a_tree_built_on_another_revision_is_refused",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let latest = commit_edits(&instance, &[Edit::Write("Top.txt", "later")], "Later").await;
            sync_to(&instance, first).await.expect("Failed to sync");
            write(&instance, "Dir/a.txt", "edited");
            stage(&instance, &instance.path).await;
            lore_revision::instance::store_current_anchor(&instance.repository, latest)
                .await
                .expect("Failed to move the current revision");
            arm_renumbering(
                instance.repository.id,
                vec![Renumbering {
                    path: "Dir/a.txt".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            );

            let committed = with_flags(|flags| flags.force = 1, commit(&instance, "Forced")).await;

            assert!(
                committed.as_ref().is_err_and(|error| error.is_internal()),
                "{committed:?}"
            );
            assert!(take_renumbered(instance.repository.id).is_empty());

            let again = with_flags(|flags| flags.force = 1, commit(&instance, "Forced")).await;
            assert!(again.is_ok(), "{again:?}");
            assert!(take_renumbered(instance.repository.id).is_empty());
        },
    )
    .await;
}

/// A commit armed to renumber a node that fails before it weaves the revision's history, as a
/// commit of nothing staged does, leaves the renumbering armed for the next commit, which
/// renumbers the node.
#[tokio::test(flavor = "multi_thread")]
async fn a_renumbering_stays_armed_through_a_commit_that_fails_before_it_weaves() {
    run(
        "a_renumbering_stays_armed_through_a_commit_that_fails_before_it_weaves",
        &TREE,
        |instance| async move {
            let first = current(&instance).await;
            let top = node_id_at(&instance, first, "Top.txt")
                .await
                .expect("Top.txt");
            arm_renumbering(
                instance.repository.id,
                vec![Renumbering {
                    path: "Top.txt".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            );

            let refused = commit(&instance, "Nothing").await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|error| error.is_nothing_staged()),
                "{refused:?}"
            );
            assert!(take_renumbered(instance.repository.id).is_empty());

            let next = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Next").await;
            let renumbered = take_renumbered(instance.repository.id);
            assert_eq!(renumbered.len(), 1);
            let moved = renumbered[0].to.expect("renumbered");
            assert_ne!(moved, top);
            assert_eq!(
                node_id_at(&instance, next, "Top.txt")
                    .await
                    .expect("Top.txt"),
                moved
            );
        },
    )
    .await;
}

/// A renumbering into the block an earlier renumbering of the same commit leaves, where that one
/// was left out for want of a slot, takes a slot of the block the earlier one's node stands in.
#[tokio::test(flavor = "multi_thread")]
async fn a_renumbering_into_the_block_of_a_left_out_renumbering_takes_the_block_its_node_stands_in()
{
    run(
        "a_renumbering_into_the_block_of_a_left_out_renumbering_takes_the_block_its_node_stands_in",
        &TREE,
        |instance| async move {
            let filled = commit_fill(&instance).await;
            let mut standing = None;
            for index in (0..FILL).rev() {
                let path = format!("Fill/f{index:03}");
                let node = node_id_at(&instance, filled, &path)
                    .await
                    .expect("a filled file");
                if NodeBlock::index(node) != 0 {
                    standing = Some((path, node));
                    break;
                }
            }
            let (path, node) = standing.expect("a file past the first block");
            arm_renumbering(
                instance.repository.id,
                vec![
                    Renumbering {
                        path,
                        to: RenumberTarget::Block(0),
                    },
                    Renumbering {
                        path: "Top.txt".into(),
                        to: RenumberTarget::BlockLeftBy(0),
                    },
                ],
            );
            let next = commit_edits(&instance, &[Edit::Write("Dir/a.txt", "edited")], "Next").await;

            let renumbered = take_renumbered(instance.repository.id);
            assert_eq!(renumbered.len(), 2);
            assert_eq!(renumbered[0].to, None, "the first block is full");
            let moved = renumbered[1].to.expect("renumbered");
            assert_eq!(NodeBlock::index(moved), NodeBlock::index(node));
            assert_eq!(
                node_id_at(&instance, next, "Top.txt")
                    .await
                    .expect("Top.txt"),
                moved
            );
        },
    )
    .await;
}

/// A commit armed to renumber a path its tree doesn't hold, or into the block left by the
/// renumbering at its own index, which hasn't run, fails as internal and takes the renumbering, so
/// the same commit unarmed then succeeds; `take_renumbered` answers nothing for it, not what an
/// earlier armed commit renumbered.
#[tokio::test(flavor = "multi_thread")]
async fn a_renumbering_naming_what_the_commit_doesnt_hold_fails_the_commit() {
    run(
        "a_renumbering_naming_what_the_commit_doesnt_hold_fails_the_commit",
        &TREE,
        |instance| async move {
            arm_renumbering(
                instance.repository.id,
                vec![Renumbering {
                    path: "Top.txt".into(),
                    to: RenumberTarget::FreshBlock,
                }],
            );
            commit_edits(&instance, &[Edit::Write("Top.txt", "earlier")], "Earlier").await;
            write(&instance, "Dir/a.txt", "edited");
            stage(&instance, &instance.path).await;
            for renumbering in [
                Renumbering {
                    path: "Missing.txt".into(),
                    to: RenumberTarget::FreshBlock,
                },
                Renumbering {
                    path: "Top.txt".into(),
                    to: RenumberTarget::BlockLeftBy(0),
                },
            ] {
                arm_renumbering(instance.repository.id, vec![renumbering.clone()]);
                let committed = commit(&instance, "Armed").await;
                assert!(
                    committed.as_ref().is_err_and(|error| error.is_internal()),
                    "{renumbering:?}: {committed:?}"
                );
                assert!(
                    take_renumbered(instance.repository.id).is_empty(),
                    "{renumbering:?}"
                );
            }

            let committed = commit(&instance, "Unarmed").await;
            assert!(committed.is_ok(), "{committed:?}");
        },
    )
    .await;
}
