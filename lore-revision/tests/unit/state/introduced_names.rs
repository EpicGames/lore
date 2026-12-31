// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Tests for the names a revision introduces against its parent that the store rules refuse:
//! which slots are checked, what is reported, and which blocks are read.

use std::sync::Arc;
use std::time::Duration;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_base::types::TypedBytes as _;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::node::*;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::runtime::Cancellation;
use lore_revision::state::Mark;
use lore_revision::state::NameChange;
use lore_revision::state::State;
use lore_revision::state::introduced_names::MAX_REFUSED_PATH_BYTES;
use lore_revision::state::introduced_names::RefusedName;
use lore_revision::state::introduced_names::first_refused_introduced_name;

use super::InMemoryMarker;
use super::add;
use super::directory;
use super::file;
use super::fill;
use super::with_repository;

/// Names the store rules refuse, as the bytes a name table holds.
const REFUSED: [&[u8]; 12] = [
    b"\xff",
    b"a\0b",
    b"a\xc3",
    b"",
    b".",
    b"..",
    b"a/b",
    b"a\\b",
    b"\0a",
    b"C:",
    b".lore",
    &[b'n'; MAX_NODE_NAME_LEN + 1],
];

/// Saves `state` and answers its revision, loaded afresh as a server loads a pushed one.
async fn saved(state: &Arc<State>, repository: &Arc<RepositoryContext>) -> Arc<State> {
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let revision = state
        .serialize(repository.clone(), &token)
        .await
        .expect("the State saves");
    State::deserialize(repository.clone(), revision)
        .await
        .expect("the State loads")
}

/// A State on `parent`, to edit as the next revision.
async fn child(parent: &Arc<State>, repository: &Arc<RepositoryContext>) -> Arc<State> {
    let state = State::deserialize(repository.clone(), parent.revision())
        .await
        .expect("the parent loads");
    state.set_parent_self(parent.revision());
    state
}

/// Edits the record of `node` of `state` in place with `edit`.
async fn edit_record(
    state: &State,
    repository: &Arc<RepositoryContext>,
    node: NodeID,
    edit: impl FnOnce(&mut Node),
) {
    let index = NodeBlock::index(node);
    let block = state
        .block_with_nametable(repository.clone(), index)
        .await
        .expect("the node's block");
    {
        let mut writer = block.write_for_tests();
        edit(writer.node(Node::index(node)));
        writer.mark_dirty();
    }
    state.block_modified_for_tests(block, index);
}

/// Removes the node block `state` holds at `index` from the store, so a read of it fails.
async fn drop_block(state: &State, repository: &Arc<RepositoryContext>, index: usize) {
    let list = state
        .node_block_address_list(repository.clone())
        .await
        .expect("the block list");
    let hash = list.as_type_slice::<Hash>()[index];
    repository
        .immutable_store()
        .obliterate(
            repository.id,
            Address::zero_context_hash(hash),
            Arc::default(),
        )
        .await
        .expect("dropping the block");
}

async fn refused(
    repository: &Arc<RepositoryContext>,
    state: &Arc<State>,
    parent: &Arc<State>,
) -> Option<RefusedName> {
    first_refused_introduced_name(repository, state, parent)
        .await
        .expect("the check runs")
}

/// A file added below `Docs` under each refused name is reported with its path, the name read
/// lossily; the same tree with a valid name reports nothing.
#[tokio::test]
async fn a_refused_name_the_parent_lacks_is_reported_with_its_path() {
    with_repository(|repository| async move {
        let base = State::new();
        let docs = add(&base, &repository, ROOT_NODE, directory("Docs"), "Docs").await;
        add(&base, &repository, docs, file("keep.txt"), "keep.txt").await;
        let base = saved(&base, &repository).await;
        for name in REFUSED {
            let next = child(&base, &repository).await;
            let added = add(&next, &repository, docs, file("new.txt"), "new.txt").await;
            next.plant_node_name_for_tests(repository.clone(), added, name)
                .await;
            let next = saved(&next, &repository).await;

            assert_eq!(
                refused(&repository, &next, &base).await,
                Some(RefusedName {
                    node: added,
                    path: format!("Docs/{}", String::from_utf8_lossy(name)),
                }),
                "{name:?}"
            );
        }
        let next = child(&base, &repository).await;
        add(&next, &repository, docs, file("new.txt"), "new.txt").await;
        let next = saved(&next, &repository).await;
        assert_eq!(refused(&repository, &next, &base).await, None);
    })
    .await;
}

/// A first revision, on an empty parent, has every name checked but the root's, which is empty.
#[tokio::test]
async fn a_first_revision_is_checked_but_for_its_root() {
    with_repository(|repository| async move {
        let empty = saved(&State::new(), &repository).await;
        let first = State::new();
        add(&first, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        let first = saved(&first, &repository).await;
        assert_eq!(refused(&repository, &first, &empty).await, None);

        let bad = State::new();
        let node = add(&bad, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        bad.plant_node_name_for_tests(repository.clone(), node, b"a/b")
            .await;
        let bad = saved(&bad, &repository).await;
        assert_eq!(
            refused(&repository, &bad, &empty)
                .await
                .map(|found| found.node),
            Some(node)
        );
    })
    .await;
}

/// A node renamed in place to a refused name holds other bytes than its slot in the parent, so it
/// is reported.
#[tokio::test]
async fn a_rename_in_place_to_a_refused_name_is_reported() {
    with_repository(|repository| async move {
        let base = State::new();
        let node = add(&base, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        next.plant_node_name_for_tests(repository.clone(), node, b"..")
            .await;
        let next = saved(&next, &repository).await;

        assert_eq!(
            refused(&repository, &next, &base)
                .await
                .map(|found| found.node),
            Some(node)
        );
    })
    .await;
}

/// A refused name the parent holds in the same slot is no name the revision introduces: a
/// revision adding a file beside it in its block, changing its size, or renaming it to a valid
/// name reports nothing. The same bytes in another slot are reported.
#[tokio::test]
async fn a_refused_name_the_parent_holds_in_the_slot_is_not_reported() {
    with_repository(|repository| async move {
        let base = State::new();
        let held = add(&base, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        let other = add(&base, &repository, ROOT_NODE, file("b.txt"), "b.txt").await;
        base.plant_node_name_for_tests(repository.clone(), held, b"a/b")
            .await;
        let base = saved(&base, &repository).await;

        let beside = child(&base, &repository).await;
        add(&beside, &repository, ROOT_NODE, file("c.txt"), "c.txt").await;
        let beside = saved(&beside, &repository).await;
        assert_eq!(refused(&repository, &beside, &base).await, None, "beside");

        let resized = child(&base, &repository).await;
        edit_record(&resized, &repository, held, |record| {
            record.size = 7;
        })
        .await;
        let resized = saved(&resized, &repository).await;
        assert_eq!(refused(&repository, &resized, &base).await, None, "resized");

        let renamed = child(&base, &repository).await;
        renamed
            .plant_node_name_for_tests(repository.clone(), held, b"fixed.txt")
            .await;
        let renamed = saved(&renamed, &repository).await;
        assert_eq!(refused(&repository, &renamed, &base).await, None, "renamed");

        let copied = child(&base, &repository).await;
        copied
            .plant_node_name_for_tests(repository.clone(), other, b"a/b")
            .await;
        let copied = saved(&copied, &repository).await;
        assert_eq!(
            refused(&repository, &copied, &base)
                .await
                .map(|found| found.node),
            Some(other),
            "the same bytes in another slot"
        );
    })
    .await;
}

/// A slot freed by a discard is marked discarded and holds no node, so whatever its record names
/// is not checked.
#[tokio::test]
async fn a_freed_slot_is_not_checked() {
    with_repository(|repository| async move {
        let base = State::new();
        let node = add(&base, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        add(&base, &repository, ROOT_NODE, file("b.txt"), "b.txt").await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        next.plant_node_name_for_tests(repository.clone(), node, b"a/b")
            .await;
        lore_revision::state::node_discard_fused(next.clone(), repository.clone(), node)
            .await
            .expect("the discard");
        let next = saved(&next, &repository).await;

        assert_eq!(refused(&repository, &next, &base).await, None);
    })
    .await;
}

/// Only the blocks that differ from the parent's at the same position are read, and the parent's
/// block only for a refused name: with the unchanged block and the parent's changed block gone
/// from the store, a valid revision reports nothing.
#[tokio::test]
async fn only_the_changed_blocks_of_the_revision_are_read() {
    with_repository(|repository| async move {
        let base = State::new();
        let files = fill(&base, &repository, ROOT_NODE, 1).await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        let renamed = files[1];
        assert_eq!(NodeBlock::index(renamed), 0);
        next.plant_node_name_for_tests(repository.clone(), renamed, b"renamed.txt")
            .await;
        let next = saved(&next, &repository).await;
        drop_block(&base, &repository, 0).await;
        drop_block(&base, &repository, 1).await;

        assert_eq!(refused(&repository, &next, &base).await, None);
    })
    .await;
}

/// A refused name in a block past the parent's last is reported.
#[tokio::test]
async fn a_refused_name_in_a_block_the_parent_lacks_is_reported() {
    with_repository(|repository| async move {
        let base = State::new();
        add(&base, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        let files = fill(&next, &repository, ROOT_NODE, 1).await;
        let last = *files.last().expect("a file in block 1");
        assert!(NodeBlock::index(last) >= base.block_count());
        next.plant_node_name_for_tests(repository.clone(), last, b"a\\b")
            .await;
        let next = saved(&next, &repository).await;

        assert_eq!(
            refused(&repository, &next, &base)
                .await
                .map(|found| found.node),
            Some(last)
        );
    })
    .await;
}

/// A slot marked discarded and on no chain, as a detach leaves it, is not checked.
#[tokio::test]
async fn a_detached_slot_is_not_checked() {
    with_repository(|repository| async move {
        let base = State::new();
        add(&base, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        let detached = add(&next, &repository, ROOT_NODE, file("b.txt"), "b.txt").await;
        next.plant_node_name_for_tests(repository.clone(), detached, b"a/b")
            .await;
        edit_record(&next, &repository, detached, |record| {
            record.flags |= NodeFlags::Discarded.bits();
        })
        .await;
        let next = saved(&next, &repository).await;

        assert_eq!(refused(&repository, &next, &base).await, None);
    })
    .await;
}

/// A name lying outside its block's name table is reported, read as U+FFFD in the path.
#[tokio::test]
async fn a_name_outside_its_name_table_is_reported() {
    with_repository(|repository| async move {
        let base = State::new();
        let docs = add(&base, &repository, ROOT_NODE, directory("Docs"), "Docs").await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        let added = add(&next, &repository, docs, file("new.txt"), "new.txt").await;
        edit_record(&next, &repository, added, |record| {
            record.name_offset = u32::MAX / 2;
        })
        .await;
        let next = saved(&next, &repository).await;

        assert_eq!(
            refused(&repository, &next, &base).await,
            Some(RefusedName {
                node: added,
                path: format!("Docs/{}", char::REPLACEMENT_CHARACTER),
            })
        );
    })
    .await;
}

/// A refused node whose parents form a cycle, each named by the length bound, is reported with a
/// path cut short past [`MAX_REFUSED_PATH_BYTES`], marked as cut.
#[tokio::test]
async fn the_path_of_a_refused_node_in_a_cycle_is_cut_short() {
    with_repository(|repository| async move {
        let base = State::new();
        add(&base, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        let refused_node = add(&next, &repository, ROOT_NODE, file("x"), "x").await;
        let long = "n".repeat(MAX_NODE_NAME_LEN);
        let above = add(&next, &repository, ROOT_NODE, file(&long), &long).await;
        next.plant_node_name_for_tests(repository.clone(), refused_node, b"a/b")
            .await;
        edit_record(&next, &repository, refused_node, |record| {
            record.parent = above;
        })
        .await;
        edit_record(&next, &repository, above, |record| {
            record.parent = refused_node;
        })
        .await;
        let next = saved(&next, &repository).await;

        let found = refused(&repository, &next, &base)
            .await
            .expect("the name is refused");
        assert_eq!(found.node, refused_node);
        assert!(found.path.starts_with(".../"), "{}", found.path.len());
        assert!(
            found.path.len() <= MAX_REFUSED_PATH_BYTES + 8,
            "{}",
            found.path.len()
        );
    })
    .await;
}

/// A check made for a cancelled call fails as cancelled, where the same check otherwise reports
/// nothing.
#[tokio::test]
async fn a_cancelled_check_fails_as_cancelled() {
    with_repository(|repository| async move {
        let base = saved(&State::new(), &repository).await;
        let next = State::new();
        add(&next, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        let next = saved(&next, &repository).await;
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let cancelled = Arc::new(
            ExecutionContext::new_client(LoreGlobalArgs::default(), EventDispatcher::no_dispatch())
                .with_cancellation(cancellation),
        );

        let err = LORE_CONTEXT
            .scope(
                cancelled,
                first_refused_introduced_name(&repository, &next, &base),
            )
            .await
            .expect_err("a cancelled check fails");
        assert!(err.is_cancelled(), "{err:?}");
        assert_eq!(refused(&repository, &next, &base).await, None);
    })
    .await;
}

/// The parent holds an empty name in a slot, stored before the rules refused one; a revision whose
/// record in that slot names bytes outside its name table is reported, as no bytes of the parent
/// match a name that cannot be read.
#[tokio::test]
async fn a_name_outside_its_name_table_is_reported_beside_an_empty_held_name() {
    with_repository(|repository| async move {
        let base = State::new();
        let held = add(&base, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
        base.plant_node_name_for_tests(repository.clone(), held, b"")
            .await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        edit_record(&next, &repository, held, |record| {
            record.name_offset = u32::MAX / 2;
            record.name_length = 1;
        })
        .await;
        let next = saved(&next, &repository).await;

        assert_eq!(
            refused(&repository, &next, &base)
                .await
                .map(|found| found.node),
            Some(held)
        );
    })
    .await;
}

/// A refused name of 100,000 bytes, UTF-8 or not, is reported with a path within
/// [`MAX_REFUSED_PATH_BYTES`] and its mark.
#[tokio::test]
async fn a_long_refused_name_is_cut_short_in_its_path() {
    with_repository(|repository| async move {
        let base = saved(&State::new(), &repository).await;
        for byte in [b'n', 0xff] {
            let next = child(&base, &repository).await;
            let added = add(&next, &repository, ROOT_NODE, file("a.txt"), "a.txt").await;
            next.plant_node_name_for_tests(repository.clone(), added, &vec![byte; 100_000])
                .await;
            let next = saved(&next, &repository).await;

            let found = refused(&repository, &next, &base)
                .await
                .expect("the name is refused");
            assert_eq!(found.node, added);
            assert!(
                found.path.len() <= MAX_REFUSED_PATH_BYTES + 3,
                "{byte}: {}",
                found.path.len()
            );
        }
    })
    .await;
}

/// A revision changing more blocks than the check reads at once, a valid rename in each and a
/// refused name in the last, is reported at that name.
#[tokio::test]
async fn a_refused_name_past_the_blocks_read_at_once_is_reported() {
    with_repository(|repository| async move {
        let base = State::new();
        let files = fill(&base, &repository, ROOT_NODE, 70).await;
        let base = saved(&base, &repository).await;
        let next = child(&base, &repository).await;
        let mut last = ROOT_NODE;
        for block in 0..=70 {
            let in_block = *files
                .iter()
                .find(|id| NodeBlock::index(**id) == block)
                .expect("a file in the block");
            next.plant_node_name_for_tests(repository.clone(), in_block, b"renamed.txt")
                .await;
            last = in_block;
        }
        next.plant_node_name_for_tests(repository.clone(), last, b"a/b")
            .await;
        let next = saved(&next, &repository).await;

        assert_eq!(
            refused(&repository, &next, &base)
                .await
                .map(|found| found.node),
            Some(last)
        );
    })
    .await;
}

/// A refused name is reported with its path also where the block its directory is in is read at the
/// same time, whose names the path needs too.
#[tokio::test]
async fn a_refused_name_below_a_directory_whose_block_is_being_read_is_reported() {
    with_repository(|backing| async move {
        let empty = saved(&State::new(), &backing).await;
        let state = State::new();
        let moved = add(&state, &backing, ROOT_NODE, file("x.txt"), "x.txt").await;
        fill(&state, &backing, ROOT_NODE, 0).await;
        let into = add(&state, &backing, ROOT_NODE, directory("D"), "D").await;
        assert_eq!([moved, into].map(NodeBlock::index), [0, 1]);
        let mark = Mark::staged(NodeFlags::StagedMove, true);
        state
            .node_move(backing.clone(), moved, into, NameChange::Keep, mark)
            .await
            .expect("the file moves");
        state
            .plant_node_name_for_tests(backing.clone(), moved, b"a/b")
            .await;
        let stored = saved(&state, &backing).await;
        let (store, repository) = super::holding_repository(&backing).await;
        for index in 0..2 {
            let block = stored.block(backing.clone(), index).await.expect("a block");
            store.hold(block.name_table_hash());
        }
        let pushed = State::deserialize(repository.clone(), stored.revision())
            .await
            .expect("the State loads");
        let release = async {
            store.get_held().await;
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            store.release();
        };
        let check = first_refused_introduced_name(&repository, &pushed, &empty);
        let both = async { tokio::join!(check, release).0 };
        let refused = tokio::time::timeout(Duration::from_secs(10), both)
            .await
            .expect("the check ends")
            .expect("the check runs");
        let path = refused.map(|refused| refused.path);
        assert_eq!(path.as_deref(), Some("D/a/b"));
    })
    .await;
}
