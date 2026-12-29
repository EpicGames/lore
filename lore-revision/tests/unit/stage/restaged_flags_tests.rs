// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The staged flags an existing node takes from a node of its type staged over it.

use lore_revision::node::Node;
use lore_revision::node::NodeFlags;
use lore_revision::stage::restaged_flags;

/// Staged by a merge as added.
const ADDED: NodeFlags = NodeFlags::StagedAdd.union(NodeFlags::StagedMerge);

/// Staged by a merge as moved.
const MOVED: NodeFlags = NodeFlags::StagedMove.union(NodeFlags::StagedMerge);

/// Staged by a merge with no action of its own.
const MERGED: NodeFlags = NodeFlags::StagedMerge;

/// Staged by a merge as deleted, taking their side of a conflict.
const DELETED: NodeFlags = NodeFlags::StagedDelete
    .union(NodeFlags::StagedMerge)
    .union(NodeFlags::StagedMergeTheirs);

/// Staged by a merge in conflict, with no action of its own.
const CONFLICTED: NodeFlags = NodeFlags::StagedMergeConflict;

/// Staged by a merge with a conflict resolved taking our side, with no action of its own.
const RESOLVED: NodeFlags = NodeFlags::StagedMergeResolved.union(NodeFlags::StagedMergeMine);

/// Staged by a merge as modified.
const MODIFIED: NodeFlags = NodeFlags::StagedModify.union(NodeFlags::StagedMerge);

/// Staged by a merge as copied.
const COPIED: NodeFlags = NodeFlags::StagedCopy.union(NodeFlags::StagedMerge);

/// The flags staged over each existing node of [`restaged_flags_keep_the_place_the_tree_holds`].
const STAGED: [NodeFlags; 8] = [
    ADDED, MOVED, MERGED, DELETED, CONFLICTED, RESOLVED, MODIFIED, COPIED,
];

/// What a node takes from each of [`STAGED`] where it takes them as they are.
const AS_STAGED: [NodeFlags; 8] = STAGED;

/// What a directory where the revision its tree is staged on holds it takes from each of
/// [`STAGED`]: everything but an add or a move.
const UNPLACED: [NodeFlags; 8] = [
    MERGED, MERGED, MERGED, DELETED, CONFLICTED, RESOLVED, MODIFIED, COPIED,
];

/// What a directory staged as added takes from each of [`STAGED`]: its add stays where they carry
/// no action.
const STILL_ADDED: [NodeFlags; 8] = [
    ADDED,
    MOVED,
    ADDED,
    DELETED,
    CONFLICTED.union(NodeFlags::StagedAdd),
    RESOLVED.union(NodeFlags::StagedAdd),
    MODIFIED,
    COPIED,
];

/// What a directory staged as moved takes from each of [`STAGED`]: its move stays where they carry
/// no action.
const STILL_MOVED: [NodeFlags; 8] = [
    ADDED,
    MOVED,
    MOVED,
    DELETED,
    CONFLICTED.union(NodeFlags::StagedMove),
    RESOLVED.union(NodeFlags::StagedMove),
    MODIFIED,
    COPIED,
];

/// A directory the tree holds with no add, move, copy or delete, staged or dirty, which stands
/// where the revision its tree is staged on holds it, takes no add or move from a node staged over
/// it, only the other bits of the flags staged over it. A directory the tree holds as added or
/// moved keeps its staged add or move where the flags staged over it carry no action, and takes
/// those that carry one as they are; one the tree holds as copied or deleted, staged or dirty, or
/// as added or moved and not staged, takes them as they are. A file or a link takes them as they
/// are.
#[test]
fn restaged_flags_keep_the_place_the_tree_holds() {
    let cases: [(&str, NodeFlags, [NodeFlags; 8]); 19] = [
        ("clean", NodeFlags::NoFlags, UNPLACED),
        ("staged with a change below", NodeFlags::Staged, UNPLACED),
        ("dirty with a change below", NodeFlags::Dirty, UNPLACED),
        ("staged as modified", NodeFlags::StagedModify, UNPLACED),
        ("dirty as modified", NodeFlags::DirtyModify, UNPLACED),
        ("staged by a merge", NodeFlags::StagedMerge, UNPLACED),
        ("in conflict", NodeFlags::StagedMergeConflict, UNPLACED),
        ("staged as added", NodeFlags::StagedAdd, STILL_ADDED),
        ("staged by a merge as added", ADDED, STILL_ADDED),
        ("staged as moved", NodeFlags::StagedMove, STILL_MOVED),
        ("staged by a merge as moved", MOVED, STILL_MOVED),
        ("staged as copied", NodeFlags::StagedCopy, AS_STAGED),
        ("staged as deleted", NodeFlags::StagedDelete, AS_STAGED),
        ("dirty as added", NodeFlags::DirtyAdd, AS_STAGED),
        ("dirty as moved", NodeFlags::DirtyMove, AS_STAGED),
        ("dirty as copied", NodeFlags::DirtyCopy, AS_STAGED),
        ("dirty as deleted", NodeFlags::DirtyDelete, AS_STAGED),
        ("a file", NodeFlags::File, AS_STAGED),
        ("a link", NodeFlags::Link, AS_STAGED),
    ];
    for (existing, held, expected) in cases {
        let node = Node {
            flags: held.bits(),
            ..Default::default()
        };
        for (staged, expected) in STAGED.into_iter().zip(expected) {
            let node_flags = staged | (held & (NodeFlags::File | NodeFlags::Link));
            assert_eq!(
                restaged_flags(node_flags, &node),
                expected,
                "{staged:?} staged over a node {existing}"
            );
        }
    }
}
