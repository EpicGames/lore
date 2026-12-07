// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! The 3-way diff of a folder `shared` that each side replaced with a link, or changed below.

use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_revision::change::NodeChange;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::DiffItem;
use lore_revision::revision::LinkSettlement;
use lore_revision::revision::MergesAcross;
use lore_revision::revision::diff3_with_source_cap;
use lore_revision::state::State;
use lore_revision::util::collect_stream::collect_stream_with_summary;
use lore_storage::hash::hash_string;

use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::in_memory;
use crate::helper::in_memory::add;
use crate::helper::in_memory::branch_id;
use crate::helper::in_memory::directory;
use crate::helper::in_memory::file;
use crate::helper::in_memory::link_node;
use crate::helper::in_memory::linked_revision;

/// How one side changes the base.
#[derive(Debug, Clone, Copy)]
enum Side {
    /// Puts a link to the repository at the pin at `shared`, in place of the folder where the
    /// base holds it.
    Link(RepositoryId, Hash),
    /// Deletes `shared/a.txt`.
    DeleteA,
    /// Moves `shared/a.txt` to `a.txt`, then replaces `shared` with a link to the repository at
    /// the pin.
    MoveOutAndLink(RepositoryId, Hash),
    /// Changes the content of `shared/a.txt` and adds `shared/c.txt`.
    ChangeAAddC,
    /// Moves `shared` to `moved`.
    MoveFolder,
    /// Puts a file in place of the folder at `shared`.
    FileInPlace,
}

async fn node_at(repository: &Arc<RepositoryContext>, state: &State, path: &str) -> NodeID {
    state
        .find_node_link(repository.clone(), path)
        .await
        .expect("resolving the path")
        .node
}

/// Puts `node` at `shared`, in place of the folder where `state` holds one.
async fn replace_shared(repository: &Arc<RepositoryContext>, state: &State, node: Node) {
    if let Ok(folder) = state.find_node_link(repository.clone(), "shared").await
        && folder.is_valid()
    {
        state
            .node_delete(repository.clone(), folder.node)
            .await
            .expect("deleting the folder");
    }
    add(state, repository.clone(), ROOT_NODE, node, "shared").await;
}

async fn move_node(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    path: &str,
    name: &str,
) {
    let node = node_at(repository, state, path).await;
    let permit = state.moves_permit().await.expect("the moves permit");
    state
        .node_move_staged(
            repository.clone(),
            node,
            ROOT_NODE,
            (name, hash_string(name)),
            &permit,
            false,
        )
        .await
        .expect("moving the node");
}

async fn commit_side(repository: &Arc<RepositoryContext>, base: Hash, side: Side) -> Hash {
    let state = in_memory::revision_state(repository, base).await;
    match side {
        Side::Link(linked, pin) => {
            replace_shared(repository, &state, link_node("shared", linked, pin)).await;
        }
        Side::DeleteA => {
            let a = node_at(repository, &state, "shared/a.txt").await;
            state
                .node_delete(repository.clone(), a)
                .await
                .expect("deleting the file");
        }
        Side::ChangeAAddC => {
            let a = node_at(repository, &state, "shared/a.txt").await;
            let changed = Address::zero_context_hash(Hash::from_u64(0x77));
            in_memory::modify(&state, repository, a, changed, NodeFlags::StagedModify).await;
            let shared = node_at(repository, &state, "shared").await;
            add(&state, repository.clone(), shared, file("c.txt"), "c.txt").await;
        }
        Side::MoveOutAndLink(linked, pin) => {
            move_node(repository, &state, "shared/a.txt", "a.txt").await;
            replace_shared(repository, &state, link_node("shared", linked, pin)).await;
        }
        Side::MoveFolder => move_node(repository, &state, "shared", "moved").await,
        Side::FileInPlace => replace_shared(repository, &state, file("shared")).await,
    }
    in_memory::commit(repository, &state, base, branch_id()).await
}

/// The changes and the conflicts of a 3-way diff, each as its action and path.
type Summary = (Vec<String>, Vec<String>);

/// The 3-way diff, which includes the changes both sides make alike and leaves two links to
/// `settlement`, of the sides `sides` gives, reading the linked repositories it makes, on a base
/// holding `shared/a.txt` and `shared/b.txt` where `folder` says and nothing at `shared` otherwise.
async fn diff(
    folder: bool,
    settlement: LinkSettlement,
    sides: impl AsyncFnOnce(&Arc<RepositoryContext>) -> (Side, Side),
) -> Summary {
    let (summary, carried) = diff_carrying(folder, settlement, sides).await;
    assert_eq!(carried, Vec::<String>::new(), "no folder is carried");
    summary
}

/// [`diff`], with each folder it carries into a link as its mount, whether the source holds the
/// link, and the folder's changes.
async fn diff_carrying(
    folder: bool,
    settlement: LinkSettlement,
    sides: impl AsyncFnOnce(&Arc<RepositoryContext>) -> (Side, Side),
) -> (Summary, Vec<String>) {
    let (immutable, mutable, _execution) = test_store_create().await.expect("making test stores");
    let repository = in_memory::repository(immutable, mutable);
    let base_state = State::new();
    if folder {
        let shared = add(
            &base_state,
            repository.clone(),
            ROOT_NODE,
            directory("shared"),
            "shared",
        )
        .await;
        for name in ["a.txt", "b.txt"] {
            add(&base_state, repository.clone(), shared, file(name), name).await;
        }
    } else {
        add(
            &base_state,
            repository.clone(),
            ROOT_NODE,
            file("root.txt"),
            "root.txt",
        )
        .await;
    }
    let base = in_memory::commit(&repository, &base_state, Hash::default(), branch_id()).await;
    let (source, target) = sides(&repository).await;
    let source = commit_side(&repository, base, source).await;
    let target = commit_side(&repository, base, target).await;
    let (_, items) = collect_stream_with_summary(|tx| {
        diff3_with_source_cap(
            repository.clone(),
            base,
            source,
            target,
            None,
            true,
            None,
            None,
            None,
            MergesAcross::Unknown,
            settlement,
            tx,
        )
    })
    .await
    .expect("diffing the revisions");
    let (mut changes, mut conflicts, mut carried) = (Vec::new(), Vec::new(), Vec::new());
    for item in items {
        match item {
            DiffItem::Change(change) => changes.push(describe(&change)),
            DiffItem::Resolved(pair) => panic!("A resolved conflict: {pair:?}"),
            DiffItem::Conflict(pair) => {
                let (source, target) = *pair;
                conflicts.push(format!("{} | {}", describe(&source), describe(&target)));
            }
            DiffItem::CarriedFolder(folder) => {
                let mut below: Vec<String> = folder.changes.iter().map(describe).collect();
                below.sort();
                carried.push(format!(
                    "{} link on source {}: {}",
                    folder.mount,
                    folder.link_on_source,
                    below.join(", ")
                ));
            }
        }
    }
    changes.sort();
    ((changes, conflicts), carried)
}

fn describe(change: &NodeChange) -> String {
    format!("{:?} {:?} {}", change.action, change.flags, change.path())
}

fn new_repository() -> RepositoryId {
    RepositoryId::from(uuid::Uuid::now_v7())
}

/// The 3-way diff [`diff`] makes of links to one repository put at `shared` on both sides, at two
/// pins where `other_pin` says.
async fn same_repository(folder: bool, settlement: LinkSettlement, other_pin: bool) -> Summary {
    diff(folder, settlement, async |repository| {
        let linked = new_repository();
        let pin = linked_revision(repository, linked).await;
        let target_pin = if other_pin {
            linked_revision(repository, linked).await
        } else {
            pin
        };
        (Side::Link(linked, pin), Side::Link(linked, target_pin))
    })
    .await
}

/// Both sides putting a link to one repository in place of a folder, or where nothing stood,
/// diff with no change and no conflict in the tree where the links' rows settle them, at one pin
/// or at two.
#[tokio::test]
async fn the_same_repository_linked_on_both_sides_where_no_link_stood_leaves_the_rows_to_settle() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            for folder in [true, false] {
                for other_pin in [false, true] {
                    assert_eq!(
                        same_repository(folder, LinkSettlement::Rows, other_pin).await,
                        (vec![], vec![]),
                        "folder {folder}, other pin {other_pin}"
                    );
                }
            }
        })
        .await;
}

/// The conflict a 3-way diff reports for the mount `shared`.
const MOUNT_CONFLICT: &str =
    "Keep Flags(Merge | Conflict) shared | Keep Flags(Merge | Conflict | ToTarget) shared";

/// Where the tree settles two links, as for a push, a cherry-pick or a revert, links to one
/// repository at two pins conflict at the mount where they replaced a folder, and at the link
/// where nothing stood.
#[tokio::test]
async fn the_same_repository_linked_at_two_pins_conflicts_where_the_tree_settles_the_links() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            assert_eq!(
                same_repository(true, LinkSettlement::Tree, true).await,
                (vec![], vec![MOUNT_CONFLICT.to_string()]),
            );
            assert_eq!(
                same_repository(false, LinkSettlement::Tree, true).await,
                (
                    vec![],
                    vec![
                        "Add Flags(Merge | Conflict) shared | Add Flags(Merge | Conflict | ToTarget) shared"
                            .to_string()
                    ]
                ),
            );
        })
        .await;
}

/// A folder one side replaced with a link conflicts at the mount where the diff settles rows only,
/// whichever side made which change, and leaves no change, but where the other side moved the
/// folder, which conflicts as the move does. Where the merge carries folders, the
/// changes the other side made below it alone, by a change and an add or by a delete, are left to
/// carry into the link, with nothing at or below the mount; a link to another repository, a file
/// moved out of the folder, the folder moved or a file put in its place diffs as where the diff
/// settles rows. The move out conflicts where it put the file too, where the source holds the link
/// alone.
#[tokio::test]
async fn a_folder_replaced_with_a_link_on_one_side_conflicts_at_the_mount_or_is_carried() {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let moved_out =
                "Delete Flags(Merge | Conflict | FromTarget) a.txt | Move Flags(Merge | Conflict | ToTarget) a.txt";
            // Each case with its conflicts besides the mount's and the changes the merge carries
            // into the link, where it carries them.
            let cases: [(&str, Sides, Besides<'_>, Option<&str>); 6] = [
                ("two repositories", TWO_REPOSITORIES, Some([&[], &[]]), None),
                (
                    "a delete below",
                    |first, _, pin, _| (Side::Link(first, pin), Side::DeleteA),
                    Some([&[], &[]]),
                    Some("Delete Flags(0x0) shared/a.txt"),
                ),
                (
                    "a change and an add below",
                    |first, _, pin, _| (Side::Link(first, pin), Side::ChangeAAddC),
                    Some([&[], &[]]),
                    Some("Add Flags(0x0) shared/c.txt, Keep Flags(Modify) shared/a.txt"),
                ),
                ("a file moved out", MOVED_OUT, Some([&[moved_out], &[]]), None),
                (
                    "the folder moved",
                    |first, _, pin, _| (Side::Link(first, pin), Side::MoveFolder),
                    None,
                    None,
                ),
                (
                    "a file in its place",
                    |first, _, pin, _| (Side::Link(first, pin), Side::FileInPlace),
                    Some([&[], &[]]),
                    None,
                ),
            ];
            for (case, sides, besides, carried) in cases {
                for swapped in [false, true] {
                    let rows = diff(true, LinkSettlement::Rows, sides_of(sides, swapped)).await;
                    if let Some(besides) = besides {
                        let mut conflicts: Vec<String> = besides[usize::from(swapped)]
                            .iter()
                            .map(|conflict| conflict.to_string())
                            .collect();
                        conflicts.push(MOUNT_CONFLICT.to_string());
                        assert_eq!(rows, (vec![], conflicts), "{case}, swapped {swapped}");
                    }
                    let carrying = match carried {
                        Some(carried) => (
                            (vec![], vec![]),
                            vec![format!("shared link on source {}: {carried}", !swapped)],
                        ),
                        None => (rows, vec![]),
                    };
                    assert_eq!(
                        diff_carrying(
                            true,
                            LinkSettlement::CarryingFolders,
                            sides_of(sides, swapped)
                        )
                        .await,
                        carrying,
                        "{case}, swapped {swapped}, carrying folders"
                    );
                }
            }
        })
        .await;
}

/// The conflicts a case leaves beside the mount's, as given and swapped, where they stand beside
/// the mount's alone.
type Besides<'a> = Option<[&'a [&'a str]; 2]>;

/// How the two sides change the base, given two repositories and a pin of each.
type Sides = fn(RepositoryId, RepositoryId, Hash, Hash) -> (Side, Side);

const TWO_REPOSITORIES: Sides = |first, second, first_pin, second_pin| {
    (Side::Link(first, first_pin), Side::Link(second, second_pin))
};

const MOVED_OUT: Sides =
    |first, _, pin, _| (Side::Link(first, pin), Side::MoveOutAndLink(first, pin));

/// `sides` as [`diff`] takes them, with two new repositories, swapped where `swapped` says.
fn sides_of(
    sides: Sides,
    swapped: bool,
) -> impl AsyncFnOnce(&Arc<RepositoryContext>) -> (Side, Side) {
    async move |repository: &Arc<RepositoryContext>| {
        let (first, second) = (new_repository(), new_repository());
        let first_pin = linked_revision(repository, first).await;
        let second_pin = linked_revision(repository, second).await;
        let (source, target) = sides(first, second, first_pin, second_pin);
        if swapped {
            (target, source)
        } else {
            (source, target)
        }
    }
}
