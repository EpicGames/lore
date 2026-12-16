// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweep that stops a revision tree add at each of its checks, the add cancelled while it
//! waits for an exclusive hold on its handle, as a commit takes, and the add cancelled after an
//! entry failed.
//!
//! Stopped at a check, the add reports each entry once, with its own result where it started and
//! as cancelled where it did not, then the batch terminal, `COMPLETE` with the cancelled status and
//! `END`. The tree then holds exactly the entries reported added, with as many free node slots as a
//! tree the same entries were added to with no cancel, and an add, a listing and a commit on the
//! handle succeed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use lore::interface::LoreEventCallback;
use lore::interface::LoreGlobalArgs;
use lore::revision_tree::add::LoreRevisionTreeAddArgs;
use lore::revision_tree::add::LoreRevisionTreeAddEntry;
use lore::revision_tree::add::add;
use lore::revision_tree::delete::LoreRevisionTreeDeleteArgs;
use lore::revision_tree::delete::LoreRevisionTreeDeleteEntry;
use lore::revision_tree::delete::delete;
use lore::revision_tree::handle as rt_handle;
use lore::revision_tree::handle::LoreRevisionTree;
use lore_base::cancellation::test_util::Sweep;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_with;
use lore_base::error::Cancelled;
use lore_base::types::Context;
use lore_base::types::Partition;
use lore_error_set::FfiError;
use lore_error_set::Internal;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreNodeStagedAction;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;

use super::Queued;
use super::Recorded;
use super::assert_completed_once;
use super::by_file;
use super::within_ten_seconds;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;
use crate::revision_tree::support::add_outcome;
use crate::revision_tree::support::assert_entries_then_batch_then_complete;
use crate::revision_tree::support::batch_outcomes;
use crate::revision_tree::support::children_of;
use crate::revision_tree::support::dirty_move;
use crate::revision_tree::support::handle_state;
use crate::revision_tree::support::listed_children;
use crate::revision_tree::support::load_handle;
use crate::revision_tree::support::release;
use crate::revision_tree::support::run_commit;
use crate::revision_tree::support::set_branch;

/// The repository every tree of these tests is loaded for.
const REPOSITORY: [u8; 16] = [0x7c; 16];

/// The batch id of every swept add.
const BATCH_ID: u64 = 70;

/// The file the add checks in.
const ADD_FILE: &str = "lore/src/revision_tree/add.rs";

/// The names of the children of `base`, the directory every swept tree holds before the add.
const BASE_CHILDREN: [&str; 2] = ["x", "y"];

/// The name of the file every swept tree holds under the root beside `base`, staged for deletion,
/// which an entry of the batch restores.
const DELETED: &str = "z";

/// Where an entry of the swept batch hangs: under `base`, under the root, or under an earlier
/// entry, by its index.
#[derive(Clone, Copy)]
enum Under {
    Base,
    Root,
    Entry(u32),
}

/// The swept batch, its entry ids numbered from 1 in order: three levels, with entries under the
/// root, under `base`, a directory that holds children and is moved on the handle, and under
/// entries of the batch, and an entry that restores the deleted file.
const BATCH: [(Under, &str, LoreNodeType); 7] = [
    (Under::Base, "a", LoreNodeType::Directory),
    (Under::Base, "b", LoreNodeType::File),
    (Under::Root, "c", LoreNodeType::Directory),
    (Under::Entry(0), "a1", LoreNodeType::File),
    (Under::Entry(2), "c1", LoreNodeType::Directory),
    (Under::Entry(4), "c11", LoreNodeType::File),
    (Under::Root, DELETED, LoreNodeType::File),
];

/// How many children the root of every swept tree holds before the add: `base` and [`DELETED`].
const ROOT_CHILDREN: usize = 2;

/// The checks of the swept add before its first level: before each entry it plans, and before
/// each child of a parent it reads and at its end, here `base`'s and the root's twice each.
const PLAN_CHECKS: usize = BATCH.len() + 2 * (BASE_CHILDREN.len() + 1) + 2 * (ROOT_CHILDREN + 1);

/// How many entries of [`BATCH`] hang off a node that already exists, the first level's.
const FIRST_LEVEL: usize = 4;

/// The checks of the swept add run to its end: those before its first level, and before each of
/// its three levels and each entry it adds.
const CHECKS: usize = PLAN_CHECKS + 3 + BATCH.len();

/// An entry adding `name` of `kind` under `parent_node_id`, or under the entry at
/// `parent_entry_index` where `parent_node_id` is the invalid node.
fn entry(
    entry_id: u64,
    (parent_node_id, parent_entry_index): (NodeID, u32),
    name: &str,
    kind: LoreNodeType,
) -> LoreRevisionTreeAddEntry {
    LoreRevisionTreeAddEntry {
        entry_id,
        parent_node_id,
        parent_entry_index,
        name: LoreString::from_str(name),
        kind: kind as u32,
        mode: 0o644,
        size: 0,
        address: Default::default(),
    }
}

/// The add of `entries` to `handle`, carrying `token`.
fn add_with(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeAddEntry>,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    add(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeAddArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
}

/// Adds `entries` to `handle` with no token, asserting that every one is added, and answers the
/// node id of each, in order.
async fn added(handle: LoreRevisionTree, entries: Vec<LoreRevisionTreeAddEntry>) -> Vec<NodeID> {
    let ids: Vec<u64> = entries.iter().map(|entry| entry.entry_id).collect();
    let (events, callback) = recording_callback();
    assert_eq!(add_with(handle, entries, 0, callback).await, 0, "the add");
    let events = events.lock().unwrap();
    ids.iter()
        .map(|&id| {
            let (node_id, code) = add_outcome(&events, id).expect("the add reports each entry");
            assert_eq!(code, LoreErrorCode::None, "entry {id} is added");
            node_id
        })
        .collect()
}

/// A tree loaded on a new store named `label`, with the store's handle id and the node id of
/// `base`. It holds, committed, `base` with [`BASE_CHILDREN`] and [`DELETED`] beside it. Then
/// [`DELETED`] is staged for deletion and `base` is moved, renamed, with its children, as a scan
/// marks a move it finds in a working tree, so an entry added below it stages the move.
async fn seeded_tree(label: &str) -> (LoreRevisionTree, u64, NodeID) {
    let (handle, store_handle_id) = load_handle(label, Partition::from(REPOSITORY)).await;
    let seeded = added(
        handle,
        vec![
            entry(1, (ROOT_NODE, 0), "base", LoreNodeType::Directory),
            entry(2, (ROOT_NODE, 0), DELETED, LoreNodeType::File),
        ],
    )
    .await;
    let (base, deleted) = (seeded[0], seeded[1]);
    let children = (3..)
        .zip(BASE_CHILDREN)
        .map(|(id, name)| entry(id, (base, 0), name, LoreNodeType::File))
        .collect();
    let children = added(handle, children).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;

    let status = delete(
        LoreGlobalArgs::default(),
        LoreRevisionTreeDeleteArgs {
            batch_id: 1,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeDeleteEntry {
                entry_id: 1,
                node_id: deleted,
            }]),
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "the delete");
    dirty_move(handle, base, "moved", &children).await;
    (handle, store_handle_id, base)
}

/// The entries of [`BATCH`] for a tree whose `base` is `base`.
fn batch(base: NodeID) -> Vec<LoreRevisionTreeAddEntry> {
    (1..)
        .zip(BATCH)
        .map(|(id, (under, name, kind))| {
            let parent = match under {
                Under::Base => (base, 0),
                Under::Root => (ROOT_NODE, 0),
                Under::Entry(index) => (INVALID_NODE, index),
            };
            entry(id, parent, name, kind)
        })
        .collect()
}

/// The entries of `entries` that `keep` keeps, each still under its parent: an entry under an
/// earlier entry names it at its index among those kept, which it can since a kept entry's parent
/// entry is kept.
fn kept(entries: &[LoreRevisionTreeAddEntry], keep: &[bool]) -> Vec<LoreRevisionTreeAddEntry> {
    let mut index_of = vec![u32::MAX; entries.len()];
    let mut kept = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if !keep[index] {
            continue;
        }
        let mut entry = entry.clone();
        if entry.parent_node_id == INVALID_NODE {
            entry.parent_entry_index = index_of[entry.parent_entry_index as usize];
        }
        index_of[index] = kept.len() as u32;
        kept.push(entry);
    }
    kept
}

/// Every path the tree of `handle` holds, with its kind and staged action, read through listings
/// from the root.
async fn tree_paths(handle: LoreRevisionTree) -> BTreeSet<(String, u32, u32)> {
    let mut paths = BTreeSet::new();
    let mut pending = vec![(ROOT_NODE, String::new())];
    while let Some((parent, prefix)) = pending.pop() {
        for child in listed_children(handle, parent).await {
            let path = format!("{prefix}/{}", child.name.as_str());
            if child.kind == LoreNodeType::Directory as u32 {
                pending.push((child.node_id, path.clone()));
            }
            paths.insert((path, child.kind, child.staged_action));
        }
    }
    paths
}

/// How many node slots the tree of `handle` holds free: those on each block's unused list and
/// those it never handed out.
async fn free_slots(handle: LoreRevisionTree) -> usize {
    let (state, repository) = handle_state(handle);
    let mut free = 0;
    for index in 0..state.block_count() {
        let block = state
            .block(repository.clone(), index)
            .await
            .expect("the block");
        let reader = block.read();
        let data = reader.node_block();
        free += data.node_unused_count as usize + BLOCK_NODE_COUNT - data.node_count as usize;
    }
    free
}

/// The code each entry of the batch reported, by entry id from 1. Takes the events, and asserts that
/// each entry reported once, then the one batch terminal reporting `batch`, then `COMPLETE`.
fn entry_codes(events: &Recorded, batch: LoreErrorCode) -> Vec<LoreErrorCode> {
    let events = take_recorded(events);
    let mut codes = vec![None; BATCH.len()];
    for event in events.iter() {
        if let LoreEvent::RevisionTreeAddComplete(data) = event {
            let slot = &mut codes[data.entry_id as usize - 1];
            assert!(slot.is_none(), "entry {} reports once", data.entry_id);
            *slot = Some(data.error_code);
        }
    }
    assert_eq!(
        batch_outcomes(&events),
        [(BATCH_ID, batch)],
        "one batch terminal"
    );
    assert_entries_then_batch_then_complete(&events, |event| {
        matches!(event, LoreEvent::RevisionTreeAddComplete(_))
    });
    codes
        .into_iter()
        .map(|code| code.expect("each entry reports"))
        .collect()
}

/// The add makes the checks it is documented to, and stopped at each of them reports each entry
/// once, its own result or the cancel, and every entry below a cancelled one cancelled, then the
/// batch terminal and `COMPLETE` with the cancelled status. The tree then holds exactly the
/// entries reported added, with the free node slots of a tree the same entries were added to with
/// no cancel, and an add, a listing and a commit on the handle succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_stopped_at_each_check_holds_exactly_the_entries_it_reports_added() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let (handle, store_handle_id, base) = seeded_tree("check-sweep-add-count").await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = add_with(handle, batch(base), token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the add run to its end");
    assert_completed_once(&events, 0);
    assert!(
        entry_codes(&events, LoreErrorCode::None)
            .iter()
            .all(|code| *code == LoreErrorCode::None)
    );
    let paths = tree_paths(handle).await;
    assert!(
        paths.contains(&(
            "/moved".to_string(),
            LoreNodeType::Directory as u32,
            LoreNodeStagedAction::Move as u32
        )),
        "an entry added below the moved directory stages its move: {paths:?}"
    );
    assert!(
        paths.contains(&(
            "/moved/x".to_string(),
            LoreNodeType::File as u32,
            LoreNodeStagedAction::Move as u32
        )),
        "the staged move takes the children that moved with the directory: {paths:?}"
    );
    assert!(
        paths.contains(&(
            format!("/{DELETED}"),
            LoreNodeType::File as u32,
            LoreNodeStagedAction::Modify as u32
        )),
        "the deleted file is restored: {paths:?}"
    );
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(ADD_FILE.to_string(), CHECKS)]),
        "the add checks where it is documented to"
    );
    release(handle, store_handle_id);

    for stop in 1..=CHECKS {
        let (handle, store_handle_id, base) =
            seeded_tree(&format!("check-sweep-add-stop-{stop}")).await;
        let entries = batch(base);
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = add_with(handle, entries.clone(), token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);

        let codes = entry_codes(&events, LoreErrorCode::Cancelled);
        assert!(
            codes
                .iter()
                .all(|code| matches!(code, LoreErrorCode::None | LoreErrorCode::Cancelled)),
            "an entry reports its own result or the cancel, stopped at check {stop}: {codes:?}"
        );
        assert!(
            codes.contains(&LoreErrorCode::Cancelled),
            "an entry is reported cancelled, stopped at check {stop}"
        );
        for (index, (under, _, _)) in BATCH.iter().enumerate() {
            if let Under::Entry(parent) = under
                && codes[*parent as usize] == LoreErrorCode::Cancelled
            {
                assert_eq!(
                    codes[index],
                    LoreErrorCode::Cancelled,
                    "an entry below a cancelled one is cancelled, stopped at check {stop}"
                );
            }
        }

        let applied: Vec<bool> = codes
            .iter()
            .map(|code| *code == LoreErrorCode::None)
            .collect();
        let (expected, expected_store, expected_base) =
            seeded_tree(&format!("check-sweep-add-expected-{stop}")).await;
        let subset = kept(&batch(expected_base), &applied);
        if !subset.is_empty() {
            added(expected, subset).await;
        }
        assert_eq!(
            tree_paths(handle).await,
            tree_paths(expected).await,
            "the tree holds exactly the entries reported added, stopped at check {stop}"
        );
        assert_eq!(
            free_slots(handle).await,
            free_slots(expected).await,
            "no node slot is left taken, stopped at check {stop}"
        );
        release(expected, expected_store);

        let after = added(
            handle,
            vec![entry(100, (ROOT_NODE, 0), "after", LoreNodeType::File)],
        )
        .await[0];
        assert!(
            children_of(handle, ROOT_NODE)
                .await
                .iter()
                .any(|(node_id, _)| *node_id == after),
            "an add after the stop lists, stopped at check {stop}"
        );
        run_commit(handle, 2).await;
        release(handle, store_handle_id);
    }
    lore::cancel::destroy(token);
}

/// An add waiting for an exclusive hold on its handle, as a commit takes, stops at a cancel,
/// reports every entry cancelled and adds none, and the add made again once the hold ends adds
/// every entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_cancelled_while_its_handle_is_held_exclusively_adds_nothing() {
    let (handle, store_handle_id, base) = seeded_tree("check-sweep-add-held").await;
    let before = tree_paths(handle).await;
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let exclusive = internal.access_exclusive().await;
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(add_with(handle, batch(base), token, callback));
    queued.waiting().await;
    assert_eq!(queued.cancel(), ADD_FILE, "the add waits for the handle");
    let status = within_ten_seconds(call).await;
    drop(exclusive);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert!(
        entry_codes(&events, LoreErrorCode::Cancelled)
            .iter()
            .all(|code| *code == LoreErrorCode::Cancelled),
        "every entry is reported cancelled"
    );
    assert_eq!(tree_paths(handle).await, before, "the add adds nothing");

    added(handle, batch(base)).await;
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// An add whose entries under `base` fail for real, the State refusing a child of `base` staged for
/// deletion once the checks pass, and that is cancelled before its second level, reports the
/// failure, not the cancel, for the batch and the call: each failed entry reports its own code, as
/// does the entry below one, each entry it did not start reports the cancel, and each other entry
/// is added.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_with_a_failed_entry_cancelled_later_reports_the_failure() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let (handle, store_handle_id, base) =
        seeded_tree("check-sweep-add-failed-then-cancelled").await;
    let (state, repository) = handle_state(handle);
    let base_block = state
        .block(repository, NodeBlock::index(base))
        .await
        .expect("the block of base");

    let failing: Arc<OnceLock<Arc<Sweep>>> = Arc::default();
    let cancelling: Arc<Mutex<Option<Arc<Sweep>>>> = Arc::default();
    let sweep = start_sweep_with(&within, PLAN_CHECKS + 1, {
        let (failing, cancelling, within) = (failing.clone(), cancelling.clone(), within.clone());
        move |_| {
            base_block.write_for_tests().node(Node::index(base)).flags |=
                NodeFlags::StagedDelete.bits();
            end_sweep(failing.get().expect("the sweep is set"));
            *cancelling.lock().unwrap() = Some(start_sweep(&within, FIRST_LEVEL + 1));
        }
    });
    assert!(failing.set(sweep.clone()).is_ok(), "set once");
    let (events, callback) = recording_callback();
    let status = add_with(handle, batch(base), token, callback).await;
    end_sweep(&sweep);
    let cancelled = cancelling
        .lock()
        .unwrap()
        .take()
        .expect("base is staged for deletion at the first level");
    end_sweep(&cancelled);
    assert!(
        cancelled.stopped_at().is_some(),
        "cancelled at the second level"
    );

    assert_eq!(status, Internal::FFI_CODE, "the call reports the failure");
    assert_completed_once(&events, status);
    assert_eq!(
        entry_codes(&events, LoreErrorCode::Internal),
        [
            LoreErrorCode::InvalidArguments,
            LoreErrorCode::InvalidArguments,
            LoreErrorCode::None,
            LoreErrorCode::InvalidArguments,
            LoreErrorCode::Cancelled,
            LoreErrorCode::Cancelled,
            LoreErrorCode::None,
        ],
        "a and b fail, a1 fails as a did, and c1 and c11 do not start"
    );
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}
