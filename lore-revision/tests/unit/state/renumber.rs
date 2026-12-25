// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests for renumbering a node to another slot: what the node keeps, where it stands in its
//! directory's chain, the slot it leaves and the slot it takes, the blocks that give one up, and
//! what it refuses.

use std::sync::Arc;

use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::interface::LoreNodeType;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::Detach;
use lore_revision::state::Mark;
use lore_revision::state::NameChange;
use lore_revision::state::REATTACH_CHANGES;
use lore_revision::state::RenumberTo;
use lore_revision::state::State;
use lore_revision::state::StateError;
use lore_revision::state::lookup_index::test_util::is_dir_indexed;
use lore_storage::hash::hash_string;
use zerocopy::IntoBytes;

use super::add;
use super::chain;
use super::changes;
use super::directory;
use super::file;
use super::fill;
use super::fill_name_table;
use super::free_list_slots;
use super::link;
use super::name;
use super::record;
use super::reload;
use super::trigger_index;
use super::unused_chain;
use super::with_state;

/// A file record named `name` with content, a file ID and a mode of its own.
fn content_file(name: &str, seed: u8) -> Node {
    Node {
        address: Address {
            hash: Hash::from([seed; 32]),
            context: Context::from([seed; 16]),
        },
        size: 100 + u64::from(seed),
        mode: 0o644,
        ..file(name)
    }
}

/// How many free slots block `index` has: on its free list or past its node count.
async fn free_count(state: &State, repository: &Arc<RepositoryContext>, index: usize) -> usize {
    state
        .block(repository.clone(), index)
        .await
        .expect("the block")
        .read()
        .node_block()
        .free_slots()
}

/// The index of the next block the tree adds: its block count.
async fn next_block(state: &State, repository: &Arc<RepositoryContext>) -> usize {
    state
        .tree(repository.clone())
        .await
        .expect("the tree")
        .block_count as usize
}

/// The file metadata record of `node`.
async fn metadata(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
) -> NodeFileMetadata {
    let metadata_node = node_to_file_metadata(node);
    let block = state
        .block_file_metadata(
            repository.clone(),
            NodeFileMetadataBlock::index(metadata_node),
        )
        .await
        .expect("the file metadata block");
    *block.read().node(NodeFileMetadata::index(metadata_node))
}

/// Gives `node` a file metadata record of its own: a metadata blob, and history pointers.
async fn set_metadata(state: &State, repository: &Arc<RepositoryContext>, node: NodeID, seed: u8) {
    let metadata_node = node_to_file_metadata(node);
    let index = NodeFileMetadataBlock::index(metadata_node);
    let block = state
        .block_file_metadata(repository.clone(), index)
        .await
        .expect("the file metadata block");
    let dirtied = {
        let mut writer = block.write();
        let record = writer.node(NodeFileMetadata::index(metadata_node));
        record.metadata = Hash::from([seed; 32]);
        record.revision = [Hash::from([seed + 1; 32]), Hash::from([seed + 2; 32])];
        record.node = [u32::from(seed) + 3, u32::from(seed) + 4];
        record.action = [1, 3];
        record.flags = [0, 2];
        writer.mark_dirty()
    };
    if dirtied {
        state.block_file_metadata_modified(block, index);
    }
}

/// Renumbers `node` to a slot `to` names, answering its new ID.
async fn renumber(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
    to: RenumberTo,
) -> NodeID {
    state
        .node_renumber(repository, node, to)
        .await
        .expect("the node renumbers")
}

/// Asserts that a renumbering into block `fresh`, a new block, failed as internal and released
/// the new slot.
async fn assert_refused(
    state: &State,
    repository: &Arc<RepositoryContext>,
    fresh: usize,
    renumbered: &Result<NodeID, StateError>,
) {
    assert!(
        renumbered.as_ref().is_err_and(|error| error.is_internal()),
        "{renumbered:?}"
    );
    assert_eq!(
        free_count(state, repository, fresh).await,
        BLOCK_NODE_COUNT,
        "the new slot is released"
    );
}

/// A directory `wide` below the root holding 64 files, `f00` to `f63`, more than a lookup scans
/// before the lookup index indexes the directory: the directory and its files.
async fn wide_directory(
    state: &State,
    repository: &Arc<RepositoryContext>,
) -> (NodeID, Vec<NodeID>) {
    let dir = add(state, repository, ROOT_NODE, directory("wide"), "wide").await;
    let mut children = Vec::new();
    for index in 0..64 {
        let name = format!("f{index:02}");
        children.push(add(state, repository, dir, file(&name), &name).await);
    }
    (dir, children)
}

/// Builds the lookup index of directory `dir`, and checks that it is indexed.
async fn index_directory(state: &State, repository: &Arc<RepositoryContext>, dir: NodeID) {
    trigger_index(state, repository, dir).await;
    assert!(is_dir_indexed(state, dir), "the directory is indexed");
}

/// A file of a tree loaded from the store, renumbered into a new block, keeps its record but for
/// where its name is stored, its file metadata record and its place in the middle of its
/// directory's chain, through a save; the slot it leaves goes on its block's free list with its
/// name and file metadata record, the new block goes to the head of the unused chain, and the
/// directory's count moves by a move out and an add.
#[tokio::test]
async fn a_renumbered_file_keeps_its_record_and_its_place_in_the_chain() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let first = add(&state, &repository, dir, content_file("a", 1), "a").await;
        let middle = add(&state, &repository, dir, content_file("b", 2), "b").await;
        let last = add(&state, &repository, dir, content_file("c", 3), "c").await;
        set_metadata(&state, &repository, middle, 10).await;
        let state = reload(&state, &repository).await;
        let before = record(&state, &repository, middle).await;
        let written = metadata(&state, &repository, middle).await;
        assert_eq!(
            written.metadata,
            Hash::from([10; 32]),
            "the reload keeps the record set"
        );
        let counted = changes(&state, &repository, dir).await;
        let blocks = state.block_count();

        let renumbered = renumber(&state, &repository, middle, RenumberTo::FreshBlock).await;

        assert_eq!(
            NodeBlock::index(renumbered),
            blocks,
            "a slot of a new block"
        );
        assert_eq!(state.unused_head() as usize, blocks);
        assert_eq!(
            chain(&state, &repository, dir).await,
            vec![last, renumbered, first]
        );
        let after = record(&state, &repository, renumbered).await;
        assert_eq!(
            (after.flags, after.mode, after.parent, after.name_hash),
            (before.flags, before.mode, before.parent, before.name_hash)
        );
        assert_eq!((after.address, after.size), (before.address, before.size));
        assert_eq!(after.sibling, first);
        assert_eq!(name(&state, &repository, renumbered).await, "b");
        for slot in [renumbered, middle] {
            assert_eq!(
                metadata(&state, &repository, slot).await.as_bytes(),
                written.as_bytes(),
                "the record at {slot}"
            );
        }
        assert!(
            free_list_slots(&state, &repository, NodeBlock::index(middle))
                .await
                .contains(&Node::index(middle)),
            "the slot left is free"
        );
        assert_eq!(name(&state, &repository, middle).await, "b");
        assert_eq!(
            changes(&state, &repository, dir).await,
            counted + REATTACH_CHANGES + 1
        );
        let loaded = reload(&state, &repository).await;
        assert_eq!(
            chain(&loaded, &repository, dir).await,
            vec![last, renumbered, first]
        );
        assert_eq!(
            metadata(&loaded, &repository, renumbered).await.as_bytes(),
            written.as_bytes()
        );
        let stored = record(&loaded, &repository, renumbered).await;
        assert_eq!(
            (stored.flags, stored.mode, stored.parent, stored.name_hash),
            (before.flags, before.mode, before.parent, before.name_hash)
        );
        assert_eq!((stored.address, stored.size), (before.address, before.size));
        assert_eq!(name(&loaded, &repository, renumbered).await, "b");
    })
    .await;
}

/// A node at the head of its directory's chain is renumbered with the directory naming the new
/// slot as its first child, and a renumbering in its own block takes another of the block's slots.
#[tokio::test]
async fn a_renumbered_head_of_a_chain_is_the_directorys_first_child() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let tail = add(&state, &repository, dir, file("a"), "a").await;
        let head = add(&state, &repository, dir, file("b"), "b").await;

        let renumbered = renumber(
            &state,
            &repository,
            head,
            RenumberTo::Block(NodeBlock::index(head)),
        )
        .await;

        assert_ne!(renumbered, head);
        assert_eq!(NodeBlock::index(renumbered), NodeBlock::index(head));
        assert_eq!(record(&state, &repository, dir).await.child, renumbered);
        assert_eq!(
            chain(&state, &repository, dir).await,
            vec![renumbered, tail]
        );
    })
    .await;
}

/// A renumbered directory of a tree loaded from the store keeps its children, each naming the new
/// slot as its parent, so the paths below it resolve as before, and the tree saves and loads the
/// same.
#[tokio::test]
async fn a_renumbered_directory_keeps_its_children() {
    with_state(|repository, state| async move {
        let top = add(&state, &repository, ROOT_NODE, directory("top"), "top").await;
        let dir = add(&state, &repository, top, directory("dir"), "dir").await;
        let inner = add(&state, &repository, dir, directory("inner"), "inner").await;
        for (name, seed) in [("x", 1), ("y", 2)] {
            add(&state, &repository, dir, content_file(name, seed), name).await;
        }
        let below = add(&state, &repository, inner, file("z"), "z").await;
        let listed = chain(&state, &repository, dir).await;
        let state = reload(&state, &repository).await;

        let renumbered = renumber(&state, &repository, dir, RenumberTo::FreshBlock).await;

        assert_eq!(chain(&state, &repository, renumbered).await, listed);
        for child in &listed {
            assert_eq!(record(&state, &repository, *child).await.parent, renumbered);
        }
        assert_eq!(record(&state, &repository, below).await.parent, inner);
        assert_eq!(
            state
                .node_path(repository.clone(), below)
                .await
                .expect("the path"),
            "top/dir/inner/z"
        );
        assert_eq!(chain(&state, &repository, top).await, vec![renumbered]);

        let loaded = reload(&state, &repository).await;
        let found = loaded
            .find_node_link(repository.clone(), "top/dir/inner/z")
            .await
            .expect("the path resolves")
            .node;
        assert_eq!(found, below);
        assert_eq!(record(&loaded, &repository, inner).await.parent, renumbered);
    })
    .await;
}

/// A node renumbered into a block takes the slot its free list gives first, the slot freed last,
/// so a node renumbered into the block another node just left takes the slot it left: another file
/// at the same ID, with its own file metadata record.
#[tokio::test]
async fn a_node_renumbered_into_the_block_another_left_takes_the_slot_it_left() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let left = add(&state, &repository, dir, content_file("a", 1), "a").await;
        let other = add(&state, &repository, dir, content_file("b", 2), "b").await;
        set_metadata(&state, &repository, left, 20).await;
        renumber(&state, &repository, left, RenumberTo::FreshBlock).await;

        let taken = renumber(
            &state,
            &repository,
            other,
            RenumberTo::Block(NodeBlock::index(left)),
        )
        .await;

        assert_eq!(taken, left, "the slot left");
        assert_eq!(
            record(&state, &repository, taken).await.address.context,
            Context::from([2; 16])
        );
        assert_eq!(name(&state, &repository, taken).await, "b");
        let record = metadata(&state, &repository, taken).await;
        assert!(
            record.metadata.is_zero() && record.revision == [Hash::default(); 2],
            "the slot takes the renumbered node's empty record, not the one the slot held: {record:?}"
        );
    })
    .await;
}

/// A lookup through a directory's index answers the renumbered node's new ID.
#[tokio::test]
async fn a_lookup_in_an_indexed_directory_finds_the_renumbered_node() {
    with_state(|repository, state| async move {
        let (dir, children) = wide_directory(&state, &repository).await;
        index_directory(&state, &repository, dir).await;
        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f10"))
                .await
                .expect("the name is found"),
            children[10]
        );

        let renumbered = renumber(&state, &repository, children[10], RenumberTo::FreshBlock).await;

        assert_eq!(
            state
                .find_subnode(repository.clone(), dir, hash_string("f10"))
                .await
                .expect("the name is found"),
            renumbered
        );
    })
    .await;
}

/// A directory the lookup index indexed, renumbered, is looked up under its new ID; another
/// directory renumbered into the slot it left is looked up under that ID: the index answers none
/// of the first directory's children there, and the second directory's own child.
#[tokio::test]
async fn an_indexed_directory_renumbered_away_leaves_its_id_to_the_directory_taking_its_slot() {
    with_state(|repository, state| async move {
        let (first, children) = wide_directory(&state, &repository).await;
        let second = add(&state, &repository, ROOT_NODE, directory("other"), "other").await;
        let own = add(&state, &repository, second, file("g00"), "g00").await;
        index_directory(&state, &repository, first).await;

        let moved = renumber(&state, &repository, first, RenumberTo::FreshBlock).await;
        assert_eq!(
            state
                .find_subnode(repository.clone(), moved, hash_string("f10"))
                .await
                .expect("the name is found under the new ID"),
            children[10]
        );

        let taken = renumber(
            &state,
            &repository,
            second,
            RenumberTo::Block(NodeBlock::index(first)),
        )
        .await;
        assert_eq!(
            taken, first,
            "the second directory takes the slot the first left"
        );
        assert!(
            state
                .find_subnode(repository.clone(), taken, hash_string("f10"))
                .await
                .expect_err("the old ID answers none of the first directory's children")
                .is_node_not_found()
        );
        assert_eq!(
            state
                .find_subnode(repository.clone(), taken, hash_string("g00"))
                .await
                .expect("the second directory's child is found"),
            own
        );
    })
    .await;
}

/// A directory with children `a`, `b` and `c`, `b` in the middle of its chain, beside another
/// directory, each in a tree loaded from the store: the directory, its other directory, and `b`.
async fn directory_of_three(
    state: &State,
    repository: &Arc<RepositoryContext>,
) -> (NodeID, NodeID, NodeID) {
    let dir = add(state, repository, ROOT_NODE, directory("dir"), "dir").await;
    let other = add(state, repository, ROOT_NODE, directory("other"), "other").await;
    let mut children = Vec::new();
    for name in ["a", "b", "c"] {
        children.push(add(state, repository, dir, file(name), name).await);
    }
    assert_eq!(chain(state, repository, dir).await[1], children[1]);
    (dir, other, children[1])
}

/// A directory whose middle child moves to another directory after its renumbering walked its
/// children is not renumbered: its chain lacks the middle child, and its change count moved, though
/// its first child didn't. The call fails as internal and releases the new slot, the moved child
/// keeps its new parent, and the directory its ID and other children.
#[tokio::test]
async fn a_renumbering_whose_directory_moved_a_child_out_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, middle) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let kept: Vec<NodeID> = chain(&state, &repository, dir)
            .await
            .into_iter()
            .filter(|child| *child != middle)
            .collect();

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                state
                    .node_move(
                        repository.clone(),
                        middle,
                        other,
                        NameChange::Rename("moved"),
                        Mark::staged(NodeFlags::StagedMove, true),
                    )
                    .await
                    .expect("the move");
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(record(&state, &repository, middle).await.parent, other);
        assert_eq!(chain(&state, &repository, dir).await, kept);
        for child in &kept {
            assert_eq!(record(&state, &repository, *child).await.parent, dir);
        }
    })
    .await;
}

/// A directory whose middle child is detached after its renumbering walked its children is not
/// renumbered: its chain lacks the middle child, and its change count moved, though its first
/// child didn't. The call fails as internal and releases the new slot, and no write reaches
/// the detached child's slot.
#[tokio::test]
async fn a_renumbering_whose_directory_lost_a_child_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, middle) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let kept: Vec<NodeID> = chain(&state, &repository, dir)
            .await
            .into_iter()
            .filter(|child| *child != middle)
            .collect();

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                state
                    .node_detach(repository.clone(), middle, Detach::Always)
                    .await
                    .expect("the detach");
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(record(&state, &repository, middle).await.parent, dir);
        assert_eq!(chain(&state, &repository, dir).await, kept);
    })
    .await;
}

/// A directory that takes an add after its renumbering walked its children is not renumbered: its
/// chain holds a child the walk didn't read, which would go on naming the slot the directory left,
/// and its change count moved. The call fails as internal and releases the new slot, and every
/// parent link stays intact.
#[tokio::test]
async fn a_renumbering_of_a_directory_that_took_an_add_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let added = std::sync::atomic::AtomicU32::new(INVALID_NODE);

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                added.store(
                    add(&state, &repository, dir, file("added"), "added").await,
                    std::sync::atomic::Ordering::Relaxed,
                );
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        let added = added.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            chain(&state, &repository, dir).await,
            [vec![added], walked].concat()
        );
        assert_parent_links(&state, &repository).await;
    })
    .await;
}

/// Asserts that every node reachable from the root names as its parent the directory whose chain
/// holds it.
async fn assert_parent_links(state: &State, repository: &Arc<RepositoryContext>) {
    let mut directories = vec![ROOT_NODE];
    while let Some(directory) = directories.pop() {
        for child in chain(state, repository, directory).await {
            let child_record = record(state, repository, child).await;
            assert_eq!(
                child_record.parent, directory,
                "node {child} in the chain of {directory}"
            );
            if child_record.is_directory() {
                directories.push(child);
            }
        }
    }
}

/// Frees file `node` as an exclusive discard does, which counts nothing on its directory's chain.
async fn free_file(state: &Arc<State>, repository: &Arc<RepositoryContext>, node: NodeID) {
    lore_revision::state::node_discard_free(
        state,
        repository,
        &[(node, NodeFlags::NoFlags.bits())],
        Vec::new(),
        |_, _| {},
    )
    .await
    .expect("the free");
}

/// Frees `node` in place, still in its directory's chain, as no caller may: a free is for a node
/// detached first.
async fn free_in_place(state: &Arc<State>, repository: &Arc<RepositoryContext>, node: NodeID) {
    lore_revision::state::node_discard_free(state, repository, &[], vec![node], |_, _| {})
        .await
        .expect("the free");
}

/// The head of block `index`'s free list, which holds a slot.
async fn free_list_head(state: &State, repository: &Arc<RepositoryContext>, index: usize) -> usize {
    state
        .block(repository.clone(), index)
        .await
        .expect("the block")
        .read()
        .node_block()
        .node_unused as usize
}

/// A directory whose first, middle or last child an exclusive discard frees after its
/// renumbering walked its children is not renumbered into their block, which gives up the freed
/// slot first: the chain's change count didn't move, and the parent write meant for the freed
/// child would name the directory its own parent. The call fails as internal and releases the new
/// slot, and the directory keeps its ID, its parent and its other children, every parent link
/// intact.
#[tokio::test]
async fn a_renumbering_into_the_slot_of_a_child_freed_since_its_walk_is_refused() {
    for position in 0..3 {
        with_state(move |repository, state| async move {
            let (dir, _, _) = directory_of_three(&state, &repository).await;
            let state = reload(&state, &repository).await;
            let mut kept = chain(&state, &repository, dir).await;
            let freed = kept.remove(position);
            let block = NodeBlock::index(dir);
            assert_eq!(NodeBlock::index(freed), block);
            let free = free_count(&state, &repository, block).await;
            let counted = changes(&state, &repository, dir).await;

            let renumbered = state
                .node_renumber_after_walk(&repository, dir, RenumberTo::Block(block), async || {
                    free_file(&state, &repository, freed).await;
                    assert_eq!(
                        free_list_head(&state, &repository, block).await,
                        Node::index(freed),
                        "{position}: the grab takes the freed slot"
                    );
                })
                .await;

            assert!(
                renumbered.as_ref().is_err_and(|error| error.is_internal()),
                "{position}: {renumbered:?}, the freed child {freed}"
            );
            assert_eq!(
                free_count(&state, &repository, block).await,
                free + 1,
                "{position}: the new slot is released and the freed child's slot stays free"
            );
            assert!(
                free_list_slots(&state, &repository, block)
                    .await
                    .contains(&Node::index(freed))
            );
            let directory_record = record(&state, &repository, dir).await;
            assert!(!directory_record.is_discarded());
            assert_eq!(directory_record.parent, ROOT_NODE);
            assert!(chain(&state, &repository, ROOT_NODE).await.contains(&dir));
            assert_eq!(chain(&state, &repository, dir).await, kept, "{position}");
            assert_eq!(
                changes(&state, &repository, dir).await,
                counted,
                "{position}: the chain counted no change"
            );
            assert_parent_links(&state, &repository).await;
        })
        .await;
    }
}

/// A directory whose middle child an exclusive discard frees after its renumbering walked its
/// children, its slot then taken by an add to another directory, is not renumbered: neither
/// changes the directory's chain change count, and the parent write meant for the freed child
/// would name the renumbered directory the parent of the added node, which stays in the other
/// directory's chain. The call fails as internal and releases the new slot, and the added node
/// keeps its parent, every parent link intact.
#[tokio::test]
async fn a_renumbering_whose_child_was_freed_and_its_slot_taken_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, middle) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let kept: Vec<NodeID> = chain(&state, &repository, dir)
            .await
            .into_iter()
            .filter(|child| *child != middle)
            .collect();

        let taken = std::sync::Mutex::new(None);
        let counted = changes(&state, &repository, dir).await;
        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                free_file(&state, &repository, middle).await;
                let added = add(&state, &repository, other, file("taken"), "taken").await;
                *taken.lock().expect("the added node") = Some(added);
            })
            .await;

        let added = taken.lock().expect("the added node").expect("the add ran");
        assert_eq!(added, middle, "the add takes the freed slot");
        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(record(&state, &repository, added).await.parent, other);
        assert_eq!(chain(&state, &repository, other).await, vec![added]);
        assert_eq!(changes(&state, &repository, dir).await, counted);
        assert_eq!(chain(&state, &repository, dir).await, kept);
        assert_parent_links(&state, &repository).await;
    })
    .await;
}

/// A directory whose last child is freed in place, still in its chain, after its renumbering
/// walked its children is not renumbered: the chain still reaches every child walked, each naming
/// the directory as its parent, but one is freed. The call fails as internal, releases the new
/// slot, and writes no parent into the freed slot.
#[tokio::test]
async fn a_renumbering_whose_child_was_freed_in_place_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let last = *walked.last().expect("a child");
        let counted = changes(&state, &repository, dir).await;

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                free_in_place(&state, &repository, last).await;
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        let freed = record(&state, &repository, last).await;
        assert!(freed.is_discarded());
        assert_eq!(
            freed.parent, dir,
            "no parent is written into the freed slot"
        );
        assert_eq!(chain(&state, &repository, dir).await, walked);
        assert_eq!(changes(&state, &repository, dir).await, counted);
    })
    .await;
}

/// A directory whose last child is freed in place after its renumbering walked its children, its
/// slot then taken by an add to another directory, is not renumbered: the chain still reaches
/// every slot walked, and none is freed, but the added node names the other directory as its
/// parent. The call fails as internal, releases the new slot, and the added node keeps its parent.
#[tokio::test]
async fn a_renumbering_whose_chain_reaches_another_directorys_node_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let last = *walked.last().expect("a child");

        let taken = std::sync::Mutex::new(None);
        let counted = changes(&state, &repository, dir).await;
        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                free_in_place(&state, &repository, last).await;
                let added = add(&state, &repository, other, file("taken"), "taken").await;
                *taken.lock().expect("the added node") = Some(added);
            })
            .await;

        let added = taken.lock().expect("the added node").expect("the add ran");
        assert_eq!(added, last, "the add takes the freed slot");
        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(record(&state, &repository, added).await.parent, other);
        assert_eq!(chain(&state, &repository, other).await, vec![added]);
        assert_eq!(changes(&state, &repository, dir).await, counted);
    })
    .await;
}

/// A directory whose last child's sibling is set, after its renumbering walked its children, to a
/// node of another directory is not renumbered: its chain holds every child walked, in order, and
/// runs on into a node whose parent the renumbering would not write. No operation leaves a chain
/// so, and the test writes it directly. The call fails as internal and releases the new slot.
#[tokio::test]
async fn a_renumbering_whose_chain_runs_on_past_its_walked_children_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, _) = directory_of_three(&state, &repository).await;
        let stranger = add(&state, &repository, other, file("x"), "x").await;
        let state = reload(&state, &repository).await;
        let last = *chain(&state, &repository, dir)
            .await
            .last()
            .expect("a child");
        let counted = changes(&state, &repository, dir).await;

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                state
                    .block(repository.clone(), NodeBlock::index(last))
                    .await
                    .expect("the block")
                    .write_for_tests()
                    .node(Node::index(last))
                    .sibling = stranger;
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(changes(&state, &repository, dir).await, counted);
        assert_eq!(record(&state, &repository, stranger).await.parent, other);
    })
    .await;
}

/// A directory whose chain is set, after its renumbering walked its children, to start at its
/// second child is not renumbered: the first child, out of the chain, still names the directory
/// and isn't flagged `Discarded`, and the directory counted no change, but its chain doesn't hold
/// the children walked in order. No operation leaves a chain so, and the test writes it
/// directly. The call fails as internal and releases the new slot, and the child out of the chain
/// keeps its parent.
#[tokio::test]
async fn a_renumbering_whose_chain_skips_a_walked_child_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let counted = changes(&state, &repository, dir).await;

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                state
                    .block(repository.clone(), NodeBlock::index(dir))
                    .await
                    .expect("the block")
                    .write_for_tests()
                    .node(Node::index(dir))
                    .child = walked[1];
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(changes(&state, &repository, dir).await, counted);
        assert_eq!(record(&state, &repository, walked[0]).await.parent, dir);
    })
    .await;
}

/// A node its directory's chain doesn't reach is refused as internal before its renumbering takes
/// a slot. No operation leaves a chain so, and the test writes it directly: the directory's chain
/// starts past the node.
#[tokio::test]
async fn a_renumbering_of_a_node_its_directorys_chain_doesnt_reach_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        state
            .block(repository.clone(), NodeBlock::index(dir))
            .await
            .expect("the block")
            .write_for_tests()
            .node(Node::index(dir))
            .child = walked[1];

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber(&repository, walked[0], RenumberTo::FreshBlock)
            .await;

        assert!(
            renumbered.as_ref().is_err_and(|error| error.is_internal()),
            "{renumbered:?}"
        );
        assert_eq!(
            next_block(&state, &repository).await,
            fresh,
            "no slot is taken"
        );
        assert!(!record(&state, &repository, walked[0]).await.is_discarded());
    })
    .await;
}

/// A directory discarded with its children after its renumbering walked them, its slot then taken
/// by a file added to another directory, is not renumbered: the slot holds no directory. The call
/// fails as internal and releases the new slot, and the added file keeps its parent, every parent
/// link intact.
#[tokio::test]
async fn a_renumbering_whose_directory_slot_was_taken_by_a_file_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;

        let taken = std::sync::Mutex::new(false);
        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                lore_revision::state::node_discard_fused(state.clone(), repository.clone(), dir)
                    .await
                    .expect("the discard");
                let added = add(&state, &repository, other, file("taken"), "taken").await;
                *taken.lock().expect("the add") = added == dir;
            })
            .await;

        assert!(
            *taken.lock().expect("the add"),
            "an add takes the directory's slot"
        );
        assert_refused(&state, &repository, fresh, &renumbered).await;
        let added = record(&state, &repository, dir).await;
        assert!(!added.is_directory());
        assert_eq!(added.parent, other);
        assert_parent_links(&state, &repository).await;
    })
    .await;
}

/// An empty directory freed in place after its renumbering read it is not renumbered: its record
/// is flagged `Discarded`, though its chain, its name and its place in its parent's chain still
/// read as walked. The call fails as internal and releases the new slot, and the directory's slot
/// is on its block's free list once.
#[tokio::test]
async fn a_renumbering_whose_empty_directory_was_freed_in_place_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("empty"), "empty").await;
        add(&state, &repository, ROOT_NODE, file("kept"), "kept").await;
        let state = reload(&state, &repository).await;

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                free_in_place(&state, &repository, dir).await;
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert!(
            free_list_slots(&state, &repository, NodeBlock::index(dir))
                .await
                .contains(&Node::index(dir))
        );
    })
    .await;
}

/// A directory one of whose children is renamed in place to a name of another hash after its
/// renumbering walked its children is not renumbered: the chain holds the children walked, in
/// order, but its change count moved. The call fails as internal and releases the new slot, and
/// the child keeps its new name.
#[tokio::test]
async fn a_renumbering_whose_directory_counted_a_change_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, middle) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let counted = changes(&state, &repository, dir).await;

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, dir, RenumberTo::FreshBlock, async || {
                state
                    .node_rename(repository.clone(), middle, NameChange::Rename("renamed"))
                    .await
                    .expect("the rename");
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(chain(&state, &repository, dir).await, walked);
        assert_ne!(changes(&state, &repository, dir).await, counted);
        assert_eq!(name(&state, &repository, middle).await, "renamed");
    })
    .await;
}

/// A file at the head of its directory's chain, freed by an exclusive discard after its
/// renumbering read it and replaced in its slot by a directory of its name holding a child, or by
/// a link of its name, is not renumbered: the slot holds another kind of node than the one read,
/// and no walk read the directory's children, nor may a link take another ID. The call fails as
/// internal and releases the new slot, and the replacement keeps its slot, every parent link
/// intact.
#[tokio::test]
async fn a_renumbering_whose_file_was_replaced_by_another_kind_since_its_walk_is_refused() {
    let replacements: [fn(&str) -> Node; 2] = [directory, |name| link(name, 1, 5)];
    for replacement in replacements {
        with_state(move |repository, state| async move {
            let (dir, _, _) = directory_of_three(&state, &repository).await;
            let state = reload(&state, &repository).await;
            let head = chain(&state, &repository, dir).await[0];
            let head_name = name(&state, &repository, head).await;
            let kind = replacement(&head_name).node_type();

            let replaced = std::sync::Mutex::new(false);
            let fresh = next_block(&state, &repository).await;
            let renumbered = state
                .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                    free_file(&state, &repository, head).await;
                    let added = add(
                        &state,
                        &repository,
                        dir,
                        replacement(&head_name),
                        &head_name,
                    )
                    .await;
                    if kind == LoreNodeType::Directory {
                        add(&state, &repository, added, file("inner"), "inner").await;
                    }
                    *replaced.lock().expect("the replacement") = added == head;
                })
                .await;

            assert!(
                *replaced.lock().expect("the replacement"),
                "{kind:?}: the replacement takes the file's slot"
            );
            assert!(
                renumbered.as_ref().is_err_and(|error| error.is_internal()),
                "{kind:?}: {renumbered:?}"
            );
            assert_eq!(
                free_count(&state, &repository, fresh).await,
                BLOCK_NODE_COUNT,
                "{kind:?}: the new slot is released"
            );
            let kept = record(&state, &repository, head).await;
            assert!(!kept.is_discarded() && kept.node_type() == kind, "{kind:?}");
            assert_eq!(chain(&state, &repository, dir).await[0], head);
            assert_parent_links(&state, &repository).await;
        })
        .await;
    }
}

/// A file at the head of its directory's chain, moved to another directory after its renumbering
/// read it, its directory then discarded and its slot taken by a link whose target names the
/// file's ID, is not renumbered: the parent's slot still reaches the file, as the link's target
/// reads as a first child, but the file names another directory as its parent, and the slot holds
/// no directory. The call fails as internal and releases the new slot; the link keeps its target
/// and the other directory its chain.
#[tokio::test]
async fn a_renumbering_whose_node_moved_out_and_whose_parent_slot_a_link_took_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let head = chain(&state, &repository, dir).await[0];

        let taken = std::sync::Mutex::new(false);
        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                state
                    .node_move(
                        repository.clone(),
                        head,
                        other,
                        NameChange::Keep,
                        Mark::staged(NodeFlags::StagedMove, true),
                    )
                    .await
                    .expect("the move");
                lore_revision::state::node_discard_fused(state.clone(), repository.clone(), dir)
                    .await
                    .expect("the discard");
                let added = add(&state, &repository, ROOT_NODE, link("l", 1, head), "l").await;
                *taken.lock().expect("the link") = added == dir;
            })
            .await;

        assert!(
            *taken.lock().expect("the link"),
            "the link takes the directory's slot"
        );
        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(record(&state, &repository, dir).await.child, head);
        assert_eq!(chain(&state, &repository, other).await, vec![head]);
        assert_eq!(record(&state, &repository, head).await.parent, other);
        assert_parent_links(&state, &repository).await;
    })
    .await;
}

/// A file at the head of its directory's chain, its directory freed in place after its
/// renumbering read it and its slot taken by a link whose target names the file's ID, is not
/// renumbered: the file still names the directory's slot as its parent, and the link's target
/// reads as a first child, but the slot holds no directory. The call fails as internal and
/// releases the new slot, and the link keeps its target.
#[tokio::test]
async fn a_renumbering_whose_parent_slot_a_link_took_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let head = chain(&state, &repository, dir).await[0];

        let taken = std::sync::Mutex::new(false);
        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                free_in_place(&state, &repository, dir).await;
                let added = add(&state, &repository, ROOT_NODE, link("l", 1, head), "l").await;
                *taken.lock().expect("the link") = added == dir;
            })
            .await;

        assert!(
            *taken.lock().expect("the link"),
            "the link takes the directory's slot"
        );
        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(record(&state, &repository, dir).await.child, head);
        assert_eq!(record(&state, &repository, head).await.parent, dir);
    })
    .await;
}

/// A file at the head of its directory's chain, freed in place after its renumbering read it, as
/// no caller may, its slot then taken by a file of its name added to another directory, is not
/// renumbered: the directory still reaches the slot as its first child, and the slot holds a file
/// of the name read, but one naming the other directory as its parent. The call fails as internal
/// and releases the new slot, and the directory and the other directory keep what they reach.
#[tokio::test]
async fn a_renumbering_whose_node_slot_another_directorys_file_took_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let head = chain(&state, &repository, dir).await[0];
        let head_name = name(&state, &repository, head).await;

        let taken = std::sync::Mutex::new(false);
        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                free_in_place(&state, &repository, head).await;
                let added = add(&state, &repository, other, file(&head_name), &head_name).await;
                *taken.lock().expect("the add") = added == head;
            })
            .await;

        assert!(
            *taken.lock().expect("the add"),
            "the add takes the file's slot"
        );
        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(record(&state, &repository, dir).await.child, head);
        assert_eq!(chain(&state, &repository, other).await, vec![head]);
        assert_eq!(record(&state, &repository, head).await.parent, other);
    })
    .await;
}

/// A file at the head of its directory's chain, its directory detached after its renumbering read
/// it, is not renumbered: the directory still reaches the file as its first child, but is flagged
/// `Discarded`. The call fails as internal and releases the new slot, and the directory keeps its
/// first child.
#[tokio::test]
async fn a_renumbering_whose_directory_was_detached_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let head = chain(&state, &repository, dir).await[0];

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                state
                    .node_detach(repository.clone(), dir, Detach::Always)
                    .await
                    .expect("the detach");
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        let directory_record = record(&state, &repository, dir).await;
        assert!(directory_record.is_discarded());
        assert_eq!(directory_record.child, head);
        assert!(!record(&state, &repository, head).await.is_discarded());
    })
    .await;
}

/// A node whose directory was detached before the call is not renumbered: it is in no live chain,
/// and the call refuses it as not found, taking no slot.
#[tokio::test]
async fn renumbering_refuses_a_node_whose_directory_is_detached_as_not_found() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let head = chain(&state, &repository, dir).await[0];
        state
            .node_detach(repository.clone(), dir, Detach::Always)
            .await
            .expect("the detach");
        let blocks = state.block_count();

        let refused = state
            .node_renumber(&repository, head, RenumberTo::FreshBlock)
            .await
            .expect_err("a node of a detached directory is not renumbered");

        assert!(refused.is_node_not_found(), "{refused:?}");
        assert_eq!(state.block_count(), blocks, "no block is taken");
        assert_eq!(record(&state, &repository, dir).await.child, head);
    })
    .await;
}

/// A file whose file metadata record changes after its renumbering read the node takes the record
/// as it stands then to its new slot.
#[tokio::test]
async fn a_renumbered_file_takes_its_file_metadata_record_as_it_stands_after_the_walk() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let node = add(&state, &repository, dir, content_file("a", 1), "a").await;
        set_metadata(&state, &repository, node, 10).await;
        let state = reload(&state, &repository).await;

        let renumbered = state
            .node_renumber_after_walk(&repository, node, RenumberTo::FreshBlock, async || {
                set_metadata(&state, &repository, node, 40).await;
            })
            .await
            .expect("the node renumbers");

        let moved = metadata(&state, &repository, renumbered).await;
        assert_eq!(moved.metadata, Hash::from([40; 32]));
        assert_eq!(moved.revision, [Hash::from([41; 32]), Hash::from([42; 32])]);
        assert_eq!(moved.node, [43, 44]);
    })
    .await;
}

/// A file at the head of its directory's chain, flagged `Discarded` in place with its directory by
/// a pending delete of the directory after its renumbering read it, is not renumbered: its kind,
/// its name and its place in the chain read as before, but the file and its directory are flagged.
/// The call fails as internal and releases the new slot.
#[tokio::test]
async fn a_renumbering_whose_node_a_pending_delete_flagged_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let head = walked[0];

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                state
                    .node_discard_pending(
                        repository.clone(),
                        dir,
                        ROOT_NODE,
                        hash_string("dir"),
                        &mut Vec::new(),
                    )
                    .await
                    .expect("the pending delete");
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        let flagged = record(&state, &repository, head).await;
        assert!(flagged.is_file() && flagged.is_discarded());
        assert_eq!(chain(&state, &repository, dir).await, walked);
    })
    .await;
}

/// A file at the head of its directory's chain flagged `Discarded` in place after its renumbering
/// read it is not renumbered, though its kind, its parent, its name and its place in the chain read
/// as before: the new slot would be published flagged. No operation flags a node so, and the test
/// writes it directly. The call fails as internal and releases the new slot.
#[tokio::test]
async fn a_renumbering_whose_node_was_flagged_discarded_in_place_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, _) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let head = walked[0];

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                state
                    .block(repository.clone(), NodeBlock::index(head))
                    .await
                    .expect("the block")
                    .write_for_tests()
                    .node(Node::index(head))
                    .flags |= NodeFlags::Discarded.bits();
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(chain(&state, &repository, dir).await, walked);
        assert!(!record(&state, &repository, dir).await.is_discarded());
    })
    .await;
}

/// A node renamed, or respelled keeping its name hash, after its renumbering read its name for the
/// new slot is not renumbered: the call fails as internal and releases the new slot, and the node
/// keeps its ID and its new name.
#[tokio::test]
async fn a_renumbering_whose_node_was_renamed_since_its_name_was_read_is_refused() {
    for renamed in ["other", "B"] {
        with_state(move |repository, state| async move {
            let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
            let node = add(&state, &repository, dir, file("b"), "b").await;
            let fresh = next_block(&state, &repository).await;

            let renumbered = state
                .node_renumber_after_walk(&repository, node, RenumberTo::FreshBlock, async || {
                    state
                        .node_rename(repository.clone(), node, NameChange::Rename(renamed))
                        .await
                        .expect("the rename");
                })
                .await;

            assert!(
                renumbered.as_ref().is_err_and(|error| error.is_internal()),
                "{renamed}: {renumbered:?}"
            );
            assert_eq!(
                free_count(&state, &repository, fresh).await,
                BLOCK_NODE_COUNT,
                "{renamed}: the new slot is released"
            );
            assert_eq!(name(&state, &repository, node).await, renamed);
            assert_eq!(chain(&state, &repository, dir).await, vec![node]);
        })
        .await;
    }
}

/// A node moved to another directory after its renumbering found its predecessor is not
/// renumbered: it names the other directory as its parent, and the predecessor found reaches the
/// next node. The call fails as internal and releases the new slot, and the node stands in the
/// other directory's chain under its ID.
#[tokio::test]
async fn a_renumbering_whose_node_left_its_directory_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, other, middle) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let fresh = next_block(&state, &repository).await;

        let renumbered = state
            .node_renumber_after_walk(&repository, middle, RenumberTo::FreshBlock, async || {
                state
                    .node_move(
                        repository.clone(),
                        middle,
                        other,
                        NameChange::Keep,
                        Mark::staged(NodeFlags::StagedMove, true),
                    )
                    .await
                    .expect("the move");
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(chain(&state, &repository, other).await, vec![middle]);
        assert!(!chain(&state, &repository, dir).await.contains(&middle));
        assert_eq!(record(&state, &repository, middle).await.parent, other);
    })
    .await;
}

/// A file at the head of its directory's chain, whose directory takes an add after its renumbering
/// found the file's place, is not renumbered, though the file keeps its kind, its parent and its
/// name: the directory's first child is the added file, which the new slot would put out of the
/// chain. The call fails as internal and releases the new slot, and the added file stands before
/// the file in the chain.
#[tokio::test]
async fn a_renumbering_of_a_chain_head_whose_directory_took_an_add_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let head = add(&state, &repository, dir, file("a"), "a").await;
        let state = reload(&state, &repository).await;
        let added = std::sync::atomic::AtomicU32::new(INVALID_NODE);

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, head, RenumberTo::FreshBlock, async || {
                added.store(
                    add(&state, &repository, dir, file("b"), "b").await,
                    std::sync::atomic::Ordering::Relaxed,
                );
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        let added = added.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(chain(&state, &repository, dir).await, vec![added, head]);
        assert_parent_links(&state, &repository).await;
    })
    .await;
}

/// A file whose predecessor in its directory's chain is detached after its renumbering found it is
/// not renumbered, though the file keeps its kind, its parent and its name: the detached
/// predecessor still names the file as its sibling, but stands in no chain. The call fails as
/// internal and releases the new slot, and the directory's chain holds the file under its ID.
#[tokio::test]
async fn a_renumbering_whose_predecessor_was_detached_since_its_walk_is_refused() {
    with_state(|repository, state| async move {
        let (dir, _, middle) = directory_of_three(&state, &repository).await;
        let state = reload(&state, &repository).await;
        let walked = chain(&state, &repository, dir).await;
        let predecessor = walked[0];

        let fresh = next_block(&state, &repository).await;
        let renumbered = state
            .node_renumber_after_walk(&repository, middle, RenumberTo::FreshBlock, async || {
                state
                    .node_detach(repository.clone(), predecessor, Detach::Always)
                    .await
                    .expect("the detach");
            })
            .await;

        assert_refused(&state, &repository, fresh, &renumbered).await;
        assert_eq!(chain(&state, &repository, dir).await, walked[1..]);
        assert_eq!(
            record(&state, &repository, predecessor).await.sibling,
            middle
        );
        assert_parent_links(&state, &repository).await;
    })
    .await;
}

/// A block on the unused chain behind its head gives up no last free slot, as it would stand
/// full behind the head and close a cycle once it frees one; the head gives up its last, and a
/// full block none. The chain a save leaves visits each block once.
#[tokio::test]
async fn only_the_head_of_the_unused_chain_gives_up_its_last_free_slot() {
    with_state(|repository, state| async move {
        let mut index = 0;
        while free_count(&state, &repository, 0).await > 1 {
            let name = format!("f{index}");
            add(&state, &repository, ROOT_NODE, file(&name), &name).await;
            index += 1;
        }
        let nodes = chain(&state, &repository, ROOT_NODE).await;
        let (moving, staying) = (nodes[0], nodes[1]);
        let moved = renumber(&state, &repository, moving, RenumberTo::FreshBlock).await;
        let fresh = NodeBlock::index(moved);
        let back = renumber(&state, &repository, moved, RenumberTo::Block(0)).await;
        assert_eq!(unused_chain(&state, &repository).await, vec![fresh, 0]);
        assert_eq!(free_count(&state, &repository, 0).await, 1);

        let refused = state
            .node_renumber(&repository, staying, RenumberTo::Block(0))
            .await
            .expect_err("a block behind the head keeps its last free slot");
        assert!(refused.is_invalid_arguments(), "{refused:?}");

        while free_count(&state, &repository, fresh).await > 1 {
            let name = format!("f{index}");
            add(&state, &repository, ROOT_NODE, file(&name), &name).await;
            index += 1;
        }
        let into = renumber(&state, &repository, staying, RenumberTo::Block(fresh)).await;
        assert_eq!(
            NodeBlock::index(into),
            fresh,
            "the head gives up its last free slot"
        );
        let refused = state
            .node_renumber(&repository, back, RenumberTo::Block(fresh))
            .await
            .expect_err("a full block gives up no slot");
        assert!(refused.is_invalid_arguments(), "{refused:?}");

        assert!(
            state
                .node_detach(repository.clone(), into, Detach::Always)
                .await
                .expect("the detach runs")
        );
        state
            .node_sweep_detached(&repository)
            .await
            .expect("the sweep runs");
        let loaded = reload(&state, &repository).await;
        let chain = unused_chain(&loaded, &repository).await;
        assert!(chain.contains(&fresh) && chain.contains(&0), "{chain:?}");
    })
    .await;
}

/// A renumbering that takes the last free slot of the unused chain's head frees the slot it leaves
/// while the head is full, and a renumbering into a new block then puts that block in front of the
/// head: the chain a save leaves holds the new block and the old head once each.
#[tokio::test]
async fn a_new_block_in_front_of_a_head_that_freed_a_slot_while_full_leaves_the_chain_whole() {
    with_state(|repository, state| async move {
        let mut index = 0;
        while free_count(&state, &repository, 0).await > 1 {
            let name = format!("f{index}");
            add(&state, &repository, ROOT_NODE, file(&name), &name).await;
            index += 1;
        }
        assert_eq!(state.unused_head(), 0);
        let nodes = chain(&state, &repository, ROOT_NODE).await;
        let same = renumber(&state, &repository, nodes[0], RenumberTo::Block(0)).await;
        assert_eq!(NodeBlock::index(same), 0);
        assert_eq!(free_count(&state, &repository, 0).await, 1);

        let moved = renumber(&state, &repository, nodes[1], RenumberTo::FreshBlock).await;

        let fresh = NodeBlock::index(moved);
        assert_eq!(unused_chain(&state, &repository).await, vec![fresh, 0]);
        let loaded = reload(&state, &repository).await;
        assert_eq!(unused_chain(&loaded, &repository).await, vec![fresh, 0]);
    })
    .await;
}

/// A new block goes to the head of the unused chain only once the full blocks at its head are
/// retired, so no full block stands behind it.
#[tokio::test]
async fn a_fresh_block_retires_the_full_blocks_at_the_head_first() {
    with_state(|repository, state| async move {
        fill(&state, &repository, ROOT_NODE, 0).await;
        assert_eq!(state.unused_head(), 0, "the full block 0 heads the chain");
        let node = state
            .node_children(repository.clone(), ROOT_NODE)
            .await
            .expect("the root's children")[0];

        let renumbered = renumber(&state, &repository, node, RenumberTo::FreshBlock).await;

        let fresh = NodeBlock::index(renumbered);
        assert_eq!(state.unused_head() as usize, fresh);
        assert_eq!(
            state
                .block(repository.clone(), fresh)
                .await
                .expect("the new block")
                .read()
                .node_block()
                .block_unused_next,
            INVALID_BLOCK,
            "the full block 0 is off the chain"
        );
    })
    .await;
}

/// A renumbering whose new slot cannot take the node's name, its block's name table full, fails
/// and releases the slot it took, and the node stays where it was.
#[tokio::test]
async fn a_renumbering_that_cannot_store_the_name_releases_its_slot() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let filler = add(&state, &repository, dir, file("o"), "o").await;
        let moving = add(&state, &repository, dir, file("moving"), "moving").await;
        let filler = renumber(&state, &repository, filler, RenumberTo::FreshBlock).await;
        let fresh = NodeBlock::index(filler);
        fill_name_table(&state, &repository, filler, 0).await;
        let free = free_list_slots(&state, &repository, fresh).await;
        let slots = free_count(&state, &repository, fresh).await;

        let refused = state
            .node_renumber(&repository, moving, RenumberTo::Block(fresh))
            .await
            .expect_err("the name does not fit");
        assert!(refused.is_oversized(), "{refused:?}");

        assert_eq!(
            free_list_slots(&state, &repository, fresh).await.len(),
            free.len() + 1
        );
        assert_eq!(free_count(&state, &repository, fresh).await, slots);
        assert!(chain(&state, &repository, dir).await.contains(&moving));
        assert!(!record(&state, &repository, moving).await.is_discarded());
    })
    .await;
}

/// Renumbering refuses the root, the invalid ID, a link and a block the tree doesn't hold as
/// invalid arguments, and a detached node, a slot that never held one and a slot past the tree as
/// not found.
#[tokio::test]
async fn renumbering_refuses_what_it_cannot_renumber_and_a_block_past_the_tree() {
    with_state(|repository, state| async move {
        let linked = add(
            &state,
            &repository,
            ROOT_NODE,
            link("linked", 1, 5),
            "linked",
        )
        .await;
        let detached = add(&state, &repository, ROOT_NODE, file("gone"), "gone").await;
        assert!(
            state
                .node_detach(repository.clone(), detached, Detach::Always)
                .await
                .expect("the detach runs")
        );
        for node in [ROOT_NODE, INVALID_NODE, linked] {
            let refused = state
                .node_renumber(&repository, node, RenumberTo::FreshBlock)
                .await
                .expect_err("refused");
            assert!(refused.is_invalid_arguments(), "{node}: {refused:?}");
        }
        let refused = state
            .node_renumber(&repository, detached, RenumberTo::FreshBlock)
            .await
            .expect_err("refused");
        assert!(refused.is_node_not_found(), "{refused:?}");
        let plain = add(&state, &repository, ROOT_NODE, file("plain"), "plain").await;
        let refused = state
            .node_renumber(&repository, plain, RenumberTo::Block(state.block_count()))
            .await
            .expect_err("refused");
        assert!(refused.is_invalid_arguments(), "{refused:?}");
        for node in [
            plain + 100,
            (state.block_count() * BLOCK_NODE_COUNT) as NodeID,
        ] {
            let refused = state
                .node_renumber(&repository, node, RenumberTo::FreshBlock)
                .await
                .expect_err("refused");
            assert!(refused.is_node_not_found(), "{node}: {refused:?}");
        }
    })
    .await;
}

/// A lookup through an indexed directory holding two children of one name hash answers the one
/// that stands first in the chain, as a walk does, after the other is renumbered in its place.
#[tokio::test]
async fn an_indexed_lookup_answers_in_chain_order_after_a_renumbering() {
    with_state(|repository, state| async move {
        let (dir, _) = wide_directory(&state, &repository).await;
        let older = add(&state, &repository, dir, file("dup.txt"), "dup.txt").await;
        let newer = add(&state, &repository, dir, file("DUP.txt"), "DUP.txt").await;
        index_directory(&state, &repository, dir).await;
        let found = || state.find_subnode(repository.clone(), dir, hash_string("dup.txt"));
        assert_eq!(found().await.expect("the name is found"), newer);

        renumber(&state, &repository, older, RenumberTo::FreshBlock).await;

        assert_eq!(found().await.expect("the name is found"), newer);
    })
    .await;
}

/// A renumbered directory of a tree loaded from the store, whose children stand in two blocks,
/// names its new slot as the parent of each, the child in a block the section doesn't lock among
/// them, through a save, and leaves the records beside them as they were.
#[tokio::test]
async fn a_renumbered_directory_with_children_in_two_blocks_keeps_them_all() {
    with_state(|repository, state| async move {
        let dir = add(&state, &repository, ROOT_NODE, directory("dir"), "dir").await;
        let first = add(&state, &repository, dir, file("first"), "first").await;
        fill(&state, &repository, ROOT_NODE, 0).await;
        let second = add(&state, &repository, dir, file("second"), "second").await;
        let after = add(&state, &repository, ROOT_NODE, file("after"), "after").await;
        assert_ne!(NodeBlock::index(first), NodeBlock::index(second));
        assert_ne!(NodeBlock::index(second), NodeBlock::index(dir));
        assert_eq!(after, second + 1);
        let state = reload(&state, &repository).await;
        let beside = [first + 1, after];
        let before = [
            record(&state, &repository, beside[0]).await,
            record(&state, &repository, beside[1]).await,
        ];

        let renumbered = renumber(&state, &repository, dir, RenumberTo::FreshBlock).await;

        assert_eq!(
            chain(&state, &repository, renumbered).await,
            vec![second, first]
        );
        for child in [first, second] {
            assert_eq!(record(&state, &repository, child).await.parent, renumbered);
        }
        for (node, was) in beside.into_iter().zip(before) {
            let now = record(&state, &repository, node).await;
            assert_eq!(
                (now.parent, now.flags, now.name_hash),
                (was.parent, was.flags, was.name_hash)
            );
        }
        let loaded = reload(&state, &repository).await;
        assert_eq!(
            chain(&loaded, &repository, renumbered).await,
            vec![second, first]
        );
        for child in [first, second] {
            assert_eq!(record(&loaded, &repository, child).await.parent, renumbered);
        }
    })
    .await;
}

/// A node from a block storing no file metadata, renumbered into the slot a node with a stored
/// record left, takes a zero record there, not the record the slot holds, and keeps its place
/// after its predecessor in another block, through a save.
#[tokio::test]
async fn a_node_with_no_record_clears_the_record_of_the_slot_it_takes() {
    with_state(|repository, state| async move {
        let plain = add(&state, &repository, ROOT_NODE, file("plain"), "plain").await;
        let recorded = add(&state, &repository, ROOT_NODE, file("recorded"), "recorded").await;
        let recorded = renumber(&state, &repository, recorded, RenumberTo::FreshBlock).await;
        set_metadata(&state, &repository, recorded, 30).await;
        let moved = renumber(&state, &repository, recorded, RenumberTo::FreshBlock).await;
        let state = reload(&state, &repository).await;

        let taken = renumber(
            &state,
            &repository,
            plain,
            RenumberTo::Block(NodeBlock::index(recorded)),
        )
        .await;

        assert_eq!(taken, recorded, "the slot left");
        let state = reload(&state, &repository).await;
        let stored = metadata(&state, &repository, taken).await;
        assert!(
            stored.metadata.is_zero() && stored.revision == [Hash::default(); 2],
            "{stored:?}"
        );
        assert_eq!(
            chain(&state, &repository, ROOT_NODE).await,
            vec![moved, taken]
        );
        assert_eq!(record(&state, &repository, moved).await.sibling, taken);
    })
    .await;
}

/// A lookup through an indexed directory answers the node standing first in the chain where a
/// sibling of the same name hash takes the slot a renumbered node left, as the directory's index
/// entry answers stale rather than name the slot.
#[tokio::test]
async fn an_indexed_lookup_answers_the_first_of_one_name_where_a_sibling_takes_the_slot_left() {
    with_state(|repository, state| async move {
        let (dir, _) = wide_directory(&state, &repository).await;
        let later = add(&state, &repository, dir, file("DUP.txt"), "DUP.txt").await;
        let first = add(&state, &repository, dir, file("dup.txt"), "dup.txt").await;
        index_directory(&state, &repository, dir).await;
        let found = || state.find_subnode(repository.clone(), dir, hash_string("dup.txt"));
        assert_eq!(found().await.expect("the name is found"), first);

        let renumbered = renumber(&state, &repository, first, RenumberTo::FreshBlock).await;
        let taken = renumber(
            &state,
            &repository,
            later,
            RenumberTo::Block(NodeBlock::index(first)),
        )
        .await;
        assert_eq!(taken, first, "the sibling takes the slot left");

        assert_eq!(found().await.expect("the name is found"), renumbered);
    })
    .await;
}
