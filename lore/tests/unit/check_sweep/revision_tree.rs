// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The sweeps that stop a revision tree add and a modify at each of their checks, the add, the
//! modify and a metadata set and clear cancelled while they wait for an exclusive hold on their
//! handle, as a commit takes, and the add and the modify cancelled after an entry failed.
//!
//! The move is swept, and cancelled while it waits for its handle and for the moves permit, each
//! time moving nothing; cancelled once its first entry applies, it moves the whole batch.
//!
//! The delete is swept, cancelled while it waits for its handle and for the moves permit, and
//! cancelled after an entry failed, each time removing nothing; cancelled once it removes, it runs
//! to its end; and its batch has ended by its `COMPLETE`.
//!
//! The commit is swept, and cancelled while another call holds its handle and while it reads its
//! branch from the remote, each time committing nothing; cancelled once it starts to free and
//! write, it commits. An add waiting behind a commit that holds the handle stops at a cancel.
//!
//! The link add is swept, on a tree mounting one of the repositories it links, and cancelled while
//! it waits for the moves permit to add its links, adding none: stopped at a check, it holds
//! exactly the links it reports added, each with its row in the link list. It waits for the permit
//! before it adds a link, and dropped while it waits it still adds every link with its row once the
//! permit is given back.
//!
//! The link update is swept on a tree mounting one of its repositories twice, and cancelled while
//! it waits for the moves permit, moving no pin: stopped at a check, it holds exactly the pins it
//! reports moved, each on every mount of its repository with its row. Dropped while it waits for
//! the permit, it still moves every pin once the permit is given back.
//!
//! The reads, a path resolution, a node path, a node record, a revision record, a metadata get
//! falling back to the revision and a listing through a link, are swept and cancelled while they
//! wait for their handle, each time reporting the cancel and answering as before when made again.
//! A load is swept and cancelled while it waits for its connection, each time registering no
//! handle. A resolution of the empty path, a revision record without metadata and a load of the
//! zero revision answer from memory and make no check and no cancellable wait.
//!
//! Stopped at a check, the add or the modify reports each entry once, with its own result where it
//! started and as cancelled where it did not, then the batch terminal, `COMPLETE` with the
//! cancelled status and `END`. The tree then holds exactly the entries reported applied, an add
//! with as many free node slots as a tree the same entries were added to with no cancel, and the
//! same call, a listing and a commit on the handle succeed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use lore::interface::LoreEventCallback;
use lore::interface::LoreGlobalArgs;
use lore::revision_tree::add::LoreRevisionTreeAddArgs;
use lore::revision_tree::add::LoreRevisionTreeAddEntry;
use lore::revision_tree::add::add;
use lore::revision_tree::commit::LoreRevisionTreeCommitArgs;
use lore::revision_tree::commit::LoreRevisionTreeCommitOptions;
use lore::revision_tree::commit::commit;
use lore::revision_tree::delete::LoreRevisionTreeDeleteArgs;
use lore::revision_tree::delete::LoreRevisionTreeDeleteEntry;
use lore::revision_tree::delete::delete;
use lore::revision_tree::handle as rt_handle;
use lore::revision_tree::handle::LoreRevisionTree;
use lore::revision_tree::info::LoreRevisionTreeInfoArgs;
use lore::revision_tree::info::info;
use lore::revision_tree::link_add::LoreRevisionTreeLinkAddArgs;
use lore::revision_tree::link_add::LoreRevisionTreeLinkAddEntry;
use lore::revision_tree::link_add::link_add;
use lore::revision_tree::link_update::LoreRevisionTreeLinkUpdateArgs;
use lore::revision_tree::link_update::LoreRevisionTreeLinkUpdateEntry;
use lore::revision_tree::link_update::link_update;
use lore::revision_tree::list_children::LoreRevisionTreeListChildrenArgs;
use lore::revision_tree::list_children::list_children;
use lore::revision_tree::load::LoreRevisionTreeLoadArgs;
use lore::revision_tree::load::load;
use lore::revision_tree::metadata_clear::LoreRevisionTreeMetadataClearArgs;
use lore::revision_tree::metadata_clear::LoreRevisionTreeMetadataClearEntry;
use lore::revision_tree::metadata_clear::metadata_clear;
use lore::revision_tree::metadata_get::LoreRevisionTreeMetadataGetArgs;
use lore::revision_tree::metadata_get::LoreRevisionTreeMetadataGetEntry;
use lore::revision_tree::metadata_get::metadata_get;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetArgs;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetEntry;
use lore::revision_tree::metadata_set::metadata_set;
use lore::revision_tree::modify::LoreRevisionTreeModifyArgs;
use lore::revision_tree::modify::LoreRevisionTreeModifyEntry;
use lore::revision_tree::modify::modify;
use lore::revision_tree::move_node::LoreRevisionTreeMoveArgs;
use lore::revision_tree::move_node::LoreRevisionTreeMoveEntry;
use lore::revision_tree::move_node::move_node;
use lore::revision_tree::node_info::LoreRevisionTreeNodeInfoArgs;
use lore::revision_tree::node_info::node_info;
use lore::revision_tree::node_path::LoreRevisionTreeNodePathArgs;
use lore::revision_tree::node_path::node_path;
use lore::revision_tree::resolve_path::LoreRevisionTreeResolvePathArgs;
use lore::revision_tree::resolve_path::resolve_path;
use lore::storage::handle::LoreStore;
use lore_base::cancellation::test_util::Sweep;
use lore_base::cancellation::test_util::end_sweep;
use lore_base::cancellation::test_util::start_sweep;
use lore_base::cancellation::test_util::start_sweep_with;
use lore_base::error::Cancelled;
use lore_base::runtime::processor_count;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_error_set::FfiError;
use lore_error_set::Internal;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreMetadata;
use lore_revision::interface::LoreNodeStagedAction;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::link::LinkFlags;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::state::MAX_LINK_COUNT;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::held_protocol::register_scheme;
use lore_transport::test_util::revision_server::Reply;
use lore_transport::test_util::revision_server::ScriptedRevisionServer;

use super::Queued;
use super::Recorded;
use super::assert_completed_once;
use super::by_file;
use super::distinct_sites;
use super::within_ten_seconds;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;
use crate::revision_tree::support::LinkedRepository;
use crate::revision_tree::support::add_outcome;
use crate::revision_tree::support::assert_entries_then_batch_then_complete;
use crate::revision_tree::support::batch_outcomes;
use crate::revision_tree::support::children_of;
use crate::revision_tree::support::commit_linked_folders;
use crate::revision_tree::support::commit_linked_repository;
use crate::revision_tree::support::dirty_move;
use crate::revision_tree::support::fill_link_list;
use crate::revision_tree::support::handle_state;
use crate::revision_tree::support::link_add_entry;
use crate::revision_tree::support::link_add_one;
use crate::revision_tree::support::link_rows;
use crate::revision_tree::support::listed_children;
use crate::revision_tree::support::load_handle;
use crate::revision_tree::support::load_tree;
use crate::revision_tree::support::load_tree_at;
use crate::revision_tree::support::loaded_handle_id;
use crate::revision_tree::support::release;
use crate::revision_tree::support::run_commit;
use crate::revision_tree::support::set_branch;
use crate::revision_tree::support::settle;
use crate::revision_tree::support::stored_node;
use crate::revision_tree::support::trees_on;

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

/// Every path the tree of `handle` holds, with its kind, staged action and size, read through
/// listings from the root.
async fn tree_paths(handle: LoreRevisionTree) -> BTreeSet<(String, u32, u32, u64)> {
    let mut paths = BTreeSet::new();
    let mut pending = vec![(ROOT_NODE, String::new())];
    while let Some((parent, prefix)) = pending.pop() {
        for child in listed_children(handle, parent).await {
            let path = format!("{prefix}/{}", child.name.as_str());
            if child.kind == LoreNodeType::Directory as u32 {
                pending.push((child.node_id, path.clone()));
            }
            paths.insert((path, child.kind, child.staged_action, child.size));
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
        free += block.read().node_block().free_slots();
    }
    free
}

/// The code each entry of the batch reported, by entry id from 1. Takes the events, and asserts that
/// each entry reported once, then the one batch terminal reporting `batch`, then `COMPLETE`.
fn entry_codes(events: &Recorded, batch: LoreErrorCode) -> Vec<LoreErrorCode> {
    add_codes(events, BATCH.len(), batch)
}

/// The code each of `count` entries of an add or a link add reported, by entry id from 1, as
/// [`codes_of`] reads them.
fn add_codes(events: &Recorded, count: usize, batch: LoreErrorCode) -> Vec<LoreErrorCode> {
    codes_of(events, count, batch, |event| match event {
        LoreEvent::RevisionTreeAddComplete(data) => Some((data.entry_id, data.error_code)),
        _ => None,
    })
}

/// The code each of `count` entries reported, by entry id from 1, through the terminals `outcome`
/// reads as `(entry_id, code)`. Takes the events, and asserts that each entry reported once, then
/// the one batch terminal reporting `batch`, then `COMPLETE`.
fn codes_of(
    events: &Recorded,
    count: usize,
    batch: LoreErrorCode,
    outcome: fn(&LoreEvent) -> Option<(u64, LoreErrorCode)>,
) -> Vec<LoreErrorCode> {
    let events = take_recorded(events);
    let mut codes = vec![None; count];
    for (entry_id, code) in events.iter().filter_map(outcome) {
        let slot = &mut codes[entry_id as usize - 1];
        assert!(slot.is_none(), "entry {entry_id} reports once");
        *slot = Some(code);
    }
    assert_eq!(
        batch_outcomes(&events),
        [(BATCH_ID, batch)],
        "one batch terminal"
    );
    assert_entries_then_batch_then_complete(&events, |event| outcome(event).is_some());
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
            LoreNodeStagedAction::Move as u32,
            0
        )),
        "an entry added below the moved directory stages its move: {paths:?}"
    );
    assert!(
        paths.contains(&(
            "/moved/x".to_string(),
            LoreNodeType::File as u32,
            LoreNodeStagedAction::Move as u32,
            0
        )),
        "the staged move takes the children that moved with the directory: {paths:?}"
    );
    assert!(
        paths.contains(&(
            format!("/{DELETED}"),
            LoreNodeType::File as u32,
            LoreNodeStagedAction::Modify as u32,
            0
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

/// The file the modify checks in.
const MODIFY_FILE: &str = "lore/src/revision_tree/modify.rs";

/// The names of the files every swept modify rewrites beside `/moved/x` and `/moved/y`, under the
/// root, added and not committed.
const MODIFIED_FILES: [&str; 4] = ["m0", "m1", "m2", "m3"];

/// How many entries the swept modify has: the children of `base` and [`MODIFIED_FILES`].
const MODIFY_ENTRIES: usize = BASE_CHILDREN.len() + MODIFIED_FILES.len();

/// The checks of the swept modify run to its end: before each entry it plans, and before each
/// entry it rewrites.
const MODIFY_CHECKS: usize = 2 * MODIFY_ENTRIES;

/// A tree as [`seeded_tree`] makes it, with `files` added under the root, and the files the swept
/// modify rewrites in it: the children of the moved `base`, then `files`, in order.
async fn modify_tree(label: &str, files: &[String]) -> (LoreRevisionTree, u64, Vec<NodeID>) {
    let (handle, store_handle_id, base) = seeded_tree(label).await;
    let mut targets = Vec::with_capacity(BASE_CHILDREN.len() + files.len());
    let children = listed_children(handle, base).await;
    for name in BASE_CHILDREN {
        let child = children
            .iter()
            .find(|child| child.name.as_str() == name)
            .expect("base holds the child");
        targets.push(child.node_id);
    }
    let added_files = (1..)
        .zip(files)
        .map(|(id, name)| entry(id, (ROOT_NODE, 0), name, LoreNodeType::File))
        .collect();
    targets.extend(added(handle, added_files).await);
    (handle, store_handle_id, targets)
}

/// The names of [`MODIFIED_FILES`].
fn modified_files() -> Vec<String> {
    MODIFIED_FILES.iter().map(|name| name.to_string()).collect()
}

/// An entry of the swept modify, by entry id from 1, rewriting `node_id` to a size and an address of
/// its own, keeping its file id.
fn modify_entry(entry_id: u64, node_id: NodeID) -> LoreRevisionTreeModifyEntry {
    LoreRevisionTreeModifyEntry {
        entry_id,
        node_id,
        mode: 0o755,
        size: 1000 + entry_id,
        address: Address {
            hash: Hash::from_u64(entry_id),
            context: Context::default(),
        },
    }
}

/// The entries of the swept modify for `targets` that `keep` keeps, each with its own entry id.
fn modify_entries(targets: &[NodeID], keep: &[bool]) -> Vec<LoreRevisionTreeModifyEntry> {
    (1..)
        .zip(targets)
        .zip(keep)
        .filter(|(_, keep)| **keep)
        .map(|((id, &node_id), _)| modify_entry(id, node_id))
        .collect()
}

/// The modify of `entries` on `handle`, carrying `token`.
fn modify_with(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeModifyEntry>,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    modify(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeModifyArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
}

/// Modifies `entries` on `handle` with no token, asserting that the call succeeds.
async fn modified(handle: LoreRevisionTree, entries: Vec<LoreRevisionTreeModifyEntry>) {
    let (events, callback) = recording_callback();
    let status = modify_with(handle, entries, 0, callback).await;
    assert_eq!(status, 0, "the modify: {:?}", take_recorded(&events));
}

/// The code each of `count` entries of a modify reported, as [`codes_of`] reads them.
fn modify_codes(events: &Recorded, count: usize, batch: LoreErrorCode) -> Vec<LoreErrorCode> {
    codes_of(events, count, batch, |event| match event {
        LoreEvent::RevisionTreeModifyComplete(data) => Some((data.entry_id, data.error_code)),
        _ => None,
    })
}

/// The modify makes the checks it is documented to, and stopped at each of them reports each entry
/// once, its own result or the cancel, then the batch terminal and `COMPLETE` with the cancelled
/// status. The tree then holds exactly the entries reported rewritten, with the move of the
/// directory a rewritten entry lies in staged as a modify with only those entries stages it, and a
/// modify, a listing and a commit on the handle succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_modify_stopped_at_each_check_holds_exactly_the_entries_it_reports_rewritten() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let every = [true; MODIFY_ENTRIES];

    let (handle, store_handle_id, targets) =
        modify_tree("check-sweep-modify-count", &modified_files()).await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = modify_with(handle, modify_entries(&targets, &every), token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the modify run to its end");
    assert_completed_once(&events, 0);
    assert!(
        modify_codes(&events, MODIFY_ENTRIES, LoreErrorCode::None)
            .iter()
            .all(|code| *code == LoreErrorCode::None)
    );
    let paths = tree_paths(handle).await;
    assert!(
        paths.contains(&(
            "/moved".to_string(),
            LoreNodeType::Directory as u32,
            LoreNodeStagedAction::Move as u32,
            0
        )),
        "a rewrite below the moved directory stages its move: {paths:?}"
    );
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(MODIFY_FILE.to_string(), MODIFY_CHECKS)]),
        "the modify checks where it is documented to"
    );
    release(handle, store_handle_id);

    for stop in 1..=MODIFY_CHECKS {
        let (handle, store_handle_id, targets) = modify_tree(
            &format!("check-sweep-modify-stop-{stop}"),
            &modified_files(),
        )
        .await;
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = modify_with(handle, modify_entries(&targets, &every), token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);

        let codes = modify_codes(&events, MODIFY_ENTRIES, LoreErrorCode::Cancelled);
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
        if stop <= MODIFY_ENTRIES {
            assert!(
                codes.iter().all(|code| *code == LoreErrorCode::Cancelled),
                "stopped in its checks, the modify rewrites nothing, stopped at check {stop}"
            );
        }

        let applied: Vec<bool> = codes
            .iter()
            .map(|code| *code == LoreErrorCode::None)
            .collect();
        let (expected, expected_store, expected_targets) = modify_tree(
            &format!("check-sweep-modify-expected-{stop}"),
            &modified_files(),
        )
        .await;
        let subset = modify_entries(&expected_targets, &applied);
        if !subset.is_empty() {
            modified(expected, subset).await;
        }
        assert_eq!(
            tree_paths(handle).await,
            tree_paths(expected).await,
            "the tree holds exactly the entries reported rewritten, stopped at check {stop}"
        );
        release(expected, expected_store);

        modified(handle, modify_entries(&targets, &every)).await;
        assert_eq!(
            listed_children(handle, ROOT_NODE)
                .await
                .iter()
                .filter(|child| child.size > 1000)
                .count(),
            MODIFIED_FILES.len(),
            "a modify after the stop lists, stopped at check {stop}"
        );
        run_commit(handle, 2).await;
        release(handle, store_handle_id);
    }
    lore::cancel::destroy(token);
}

/// A modify waiting for an exclusive hold on its handle, as a commit takes, stops at a cancel,
/// reports every entry cancelled and rewrites none, and the modify made again once the hold ends
/// rewrites every entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_modify_cancelled_while_its_handle_is_held_exclusively_rewrites_nothing() {
    let (handle, store_handle_id, targets) =
        modify_tree("check-sweep-modify-held", &modified_files()).await;
    let every = [true; MODIFY_ENTRIES];
    let before = tree_paths(handle).await;
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let exclusive = internal.access_exclusive().await;
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(modify_with(
        handle,
        modify_entries(&targets, &every),
        token,
        callback
    ));
    queued.waiting().await;
    assert_eq!(
        queued.cancel(),
        MODIFY_FILE,
        "the modify waits for the handle"
    );
    let status = within_ten_seconds(call).await;
    drop(exclusive);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert!(
        modify_codes(&events, MODIFY_ENTRIES, LoreErrorCode::Cancelled)
            .iter()
            .all(|code| *code == LoreErrorCode::Cancelled),
        "every entry is reported cancelled"
    );
    assert_eq!(
        tree_paths(handle).await,
        before,
        "the modify rewrites nothing"
    );

    modified(handle, modify_entries(&targets, &every)).await;
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A modify whose entries fail for real, the State refusing a target staged for deletion once the
/// checks pass, and that is cancelled once an entry has reported that refusal, reports the
/// failure, not the cancel, for the batch and the call. The targets are staged for deletion at the
/// first check of the apply, and each entry that starts after that fails. A later check of an
/// apply task waits for the refusal, then cancels the call, and its own entry reports the cancel.
/// Each entry reports once, its own result, the refusal or the cancel. Two entries per apply task,
/// so the task that checked first checks again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_modify_with_a_failed_entry_cancelled_later_reports_the_failure() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let files: Vec<String> = (0..2 * processor_count() - BASE_CHILDREN.len())
        .map(|index| format!("f{index}"))
        .collect();
    let (handle, store_handle_id, targets) =
        modify_tree("check-sweep-modify-failed-then-cancelled", &files).await;
    let count = targets.len();
    let (state, repository) = handle_state(handle);
    let mut blocks = Vec::with_capacity(count);
    for &node_id in &targets {
        let block = state
            .block(repository.clone(), NodeBlock::index(node_id))
            .await
            .expect("the block of a target");
        blocks.push((block, node_id));
    }

    let (reported_tx, reported_rx) = std::sync::mpsc::channel::<()>();
    let reported_rx = Arc::new(Mutex::new(reported_rx));
    let failing: Arc<OnceLock<Arc<Sweep>>> = Arc::default();
    let cancelling: Arc<Mutex<Option<Arc<Sweep>>>> = Arc::default();
    let sweep = start_sweep_with(&within, count + 1, {
        let (failing, cancelling, within) = (failing.clone(), cancelling.clone(), within.clone());
        move |_| {
            for (block, node_id) in &blocks {
                block.write_for_tests().node(Node::index(*node_id)).flags |=
                    NodeFlags::StagedDelete.bits();
            }
            end_sweep(failing.get().expect("the sweep is set"));
            let reported_rx = reported_rx.clone();
            *cancelling.lock().unwrap() = Some(start_sweep_with(&within, 1, move |cancellation| {
                let _ = reported_rx.lock().unwrap().recv();
                cancellation.cancel();
            }));
        }
    });
    assert!(failing.set(sweep.clone()).is_ok(), "set once");
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(modify_with(
        handle,
        modify_entries(&targets, &vec![true; count]),
        token,
        callback
    ));
    assert!(
        super::until(|| events.lock().unwrap().iter().any(|event| matches!(
            event,
            LoreEvent::RevisionTreeModifyComplete(data)
                if data.error_code == LoreErrorCode::InvalidArguments
        )))
        .await,
        "an entry reports the State's refusal"
    );
    reported_tx.send(()).expect("the sweeps hold the receiver");
    let status = within_ten_seconds(call).await;
    end_sweep(&sweep);
    let cancelled = cancelling
        .lock()
        .unwrap()
        .take()
        .expect("the targets are staged for deletion at the first check of the apply");
    end_sweep(&cancelled);
    assert!(
        cancelled.stopped_at().is_some(),
        "cancelled at a later check"
    );

    assert_eq!(status, Internal::FFI_CODE, "the call reports the failure");
    assert_completed_once(&events, status);
    let codes = modify_codes(&events, count, LoreErrorCode::Internal);
    assert!(
        codes.iter().all(|code| matches!(
            code,
            LoreErrorCode::None | LoreErrorCode::InvalidArguments | LoreErrorCode::Cancelled
        )),
        "an entry reports its own result, the refusal or the cancel: {codes:?}"
    );
    assert!(
        codes.contains(&LoreErrorCode::InvalidArguments),
        "an entry fails: {codes:?}"
    );
    assert!(
        codes.contains(&LoreErrorCode::Cancelled),
        "an entry is cancelled: {codes:?}"
    );
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The key every metadata test sets and clears.
const KEY: &str = "cancel-test";

/// The metadata set of [`KEY`] on `handle`, carrying `token`.
fn set_key(
    handle: LoreRevisionTree,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    metadata_set(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeMetadataSetArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(vec![
                LoreRevisionTreeMetadataSetEntry {
                    entry_id: 1,
                    key: LoreString::from_str(KEY),
                    value: LoreMetadata::Numeric(1),
                },
                LoreRevisionTreeMetadataSetEntry {
                    entry_id: 2,
                    key: LoreString::from_str("cancel-test-other"),
                    value: LoreMetadata::Numeric(2),
                },
            ]),
        },
        callback,
    )
}

/// The metadata clear of [`KEY`] on `handle`, carrying `token`.
fn clear_key(
    handle: LoreRevisionTree,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    metadata_clear(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeMetadataClearArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeMetadataClearEntry {
                entry_id: 1,
                key: LoreString::from_str(KEY),
            }]),
        },
        callback,
    )
}

/// The code each entry of a metadata set reported, as [`codes_of`] reads them.
fn set_codes(events: &Recorded, batch: LoreErrorCode) -> Vec<LoreErrorCode> {
    codes_of(events, 2, batch, |event| match event {
        LoreEvent::RevisionTreeMetadataSetComplete(data) => Some((data.entry_id, data.error_code)),
        _ => None,
    })
}

/// Whether a clear of [`KEY`] on `handle` with no token removes it, asserting that it succeeds.
async fn clears_the_key(handle: LoreRevisionTree) -> bool {
    let (events, callback) = recording_callback();
    assert_eq!(clear_key(handle, 0, callback).await, 0, "the clear");
    let events = take_recorded(&events);
    let removed: Vec<u8> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeMetadataClearComplete(data) => Some(data.removed),
            _ => None,
        })
        .collect();
    assert_eq!(removed.len(), 1, "the clear reports its entry");
    removed[0] == 1
}

/// A metadata set waiting for an exclusive hold on its handle, as a commit takes, stops at a cancel,
/// reports every entry cancelled and records nothing, and the set made again once the hold ends
/// records the batch, and a commit then succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metadata_set_cancelled_while_its_handle_is_held_exclusively_records_nothing() {
    let (handle, store_handle_id, _) = seeded_tree("check-sweep-metadata-set-held").await;
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let exclusive = internal.access_exclusive().await;
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(set_key(handle, token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel(),
        "lore/src/revision_tree/metadata_set.rs",
        "the set waits for the handle"
    );
    let status = within_ten_seconds(call).await;
    drop(exclusive);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        set_codes(&events, LoreErrorCode::Cancelled),
        [LoreErrorCode::Cancelled, LoreErrorCode::Cancelled],
        "every entry is reported cancelled"
    );
    assert!(!clears_the_key(handle).await, "the set records nothing");

    let (events, callback) = recording_callback();
    assert_eq!(set_key(handle, 0, callback).await, 0, "the set made again");
    assert_eq!(
        set_codes(&events, LoreErrorCode::None),
        [LoreErrorCode::None, LoreErrorCode::None]
    );
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A metadata clear waiting for an exclusive hold on its handle, as a commit takes, stops at a
/// cancel, reports its entry cancelled, removing nothing, and the clear made again once the hold
/// ends removes the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metadata_clear_cancelled_while_its_handle_is_held_exclusively_removes_nothing() {
    let (handle, store_handle_id, _) = seeded_tree("check-sweep-metadata-clear-held").await;
    assert_eq!(set_key(handle, 0, None).await, 0, "the set");
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let exclusive = internal.access_exclusive().await;
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(clear_key(handle, token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel(),
        "lore/src/revision_tree/metadata_clear.rs",
        "the clear waits for the handle"
    );
    let status = within_ten_seconds(call).await;
    drop(exclusive);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    let events = take_recorded(&events);
    let outcomes: Vec<(u64, u8, LoreErrorCode)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeMetadataClearComplete(data) => {
                Some((data.entry_id, data.removed, data.error_code))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        [(1, 0, LoreErrorCode::Cancelled)],
        "the entry reports once, cancelled, removing nothing"
    );
    assert_eq!(
        batch_outcomes(&events),
        [(BATCH_ID, LoreErrorCode::Cancelled)]
    );
    assert_entries_then_batch_then_complete(&events, |event| {
        matches!(event, LoreEvent::RevisionTreeMetadataClearComplete(_))
    });
    assert!(
        clears_the_key(handle).await,
        "the key stays until the clear made again"
    );
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// An empty metadata set and an empty metadata clear on a handle held exclusively, as a commit
/// holds it, succeed at once: an empty batch has nothing to wait for the handle for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_metadata_set_or_clear_does_not_wait_for_its_handle() {
    let (handle, store_handle_id) =
        load_handle("check-sweep-metadata-empty", Partition::from(REPOSITORY)).await;
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let exclusive = internal.access_exclusive().await;
    let set = lore_base::lore_spawn!(metadata_set(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMetadataSetArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(Vec::new()),
        },
        None,
    ));
    let clear = lore_base::lore_spawn!(metadata_clear(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMetadataClearArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(Vec::new()),
        },
        None,
    ));
    assert_eq!(within_ten_seconds(set).await, 0, "the empty set");
    assert_eq!(within_ten_seconds(clear).await, 0, "the empty clear");
    drop(exclusive);
    release(handle, store_handle_id);
}

/// The file the move checks and waits in.
const MOVE_FILE: &str = "lore/src/revision_tree/move_node.rs";

/// The source of [`MOVE_FILE`].
const MOVE_SOURCE: &str = include_str!("../../../src/revision_tree/move_node.rs");

/// The site in `file`, whose source is `source`, of the one line of it that holds `wait`.
fn wait_site(file: &str, source: &str, wait: &str) -> (String, u32) {
    let mut lines = (1..)
        .zip(source.lines())
        .filter(|(_, line)| line.contains(wait));
    let (line, _) = lines.next().expect("the call waits there");
    assert!(lines.next().is_none(), "the call waits there once");
    (file.to_string(), line)
}

/// The site in [`MOVE_FILE`] of the one line of [`MOVE_SOURCE`] that holds `wait`.
fn move_wait(wait: &str) -> (String, u32) {
    wait_site(MOVE_FILE, MOVE_SOURCE, wait)
}

/// How many entries the swept move has: `x` out of `base` to the root, `y` renamed in `base`, and
/// the added file `f` into the added directory `c`.
const MOVE_ENTRIES: usize = 3;

/// The checks of the swept move run to its end: before each entry of each of the two passes of
/// its plan.
const MOVE_CHECKS: usize = 2 * MOVE_ENTRIES;

/// A move entry, by its id, of `node_id` to `name` under `destination`.
fn move_entry(
    entry_id: u64,
    node_id: NodeID,
    destination: NodeID,
    name: &str,
) -> LoreRevisionTreeMoveEntry {
    LoreRevisionTreeMoveEntry {
        entry_id,
        node_id,
        destination_parent_id: destination,
        dst_name: LoreString::from_str(name),
    }
}

/// A tree as [`seeded_tree`] makes it, with an added directory `c` and an added file `f` under the
/// root. Answers the handle, the store's handle id, and the entries of the swept move: `x` out of
/// `base`, which is moved on the handle, to the root as `x2`, `y` renamed in `base` to `y2`, and
/// `f` into `c`.
async fn move_tree(label: &str) -> (LoreRevisionTree, u64, Vec<LoreRevisionTreeMoveEntry>) {
    let (handle, store_handle_id, base) = seeded_tree(label).await;
    let added_nodes = added(
        handle,
        vec![
            entry(1, (ROOT_NODE, 0), "c", LoreNodeType::Directory),
            entry(2, (ROOT_NODE, 0), "f", LoreNodeType::File),
        ],
    )
    .await;
    let children = listed_children(handle, base).await;
    let child = |name: &str| {
        children
            .iter()
            .find(|child| child.name.as_str() == name)
            .expect("base holds the child")
            .node_id
    };
    let entries = vec![
        move_entry(1, child("x"), ROOT_NODE, "x2"),
        move_entry(2, child("y"), base, "y2"),
        move_entry(3, added_nodes[1], added_nodes[0], "f"),
    ];
    (handle, store_handle_id, entries)
}

/// The move of `entries` on `handle`, carrying `token`.
fn move_with(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeMoveEntry>,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    move_node(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeMoveArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
}

/// The code each of `count` entries of a move reported, as [`codes_of`] reads them.
fn move_codes(events: &Recorded, count: usize, batch: LoreErrorCode) -> Vec<LoreErrorCode> {
    codes_of(events, count, batch, |event| match event {
        LoreEvent::RevisionTreeMoveComplete(data) => Some((data.entry_id, data.error_code)),
        _ => None,
    })
}

/// Moves `entries` on `handle` with no token, asserting that every entry moves.
async fn moved(handle: LoreRevisionTree, entries: Vec<LoreRevisionTreeMoveEntry>) {
    let count = entries.len();
    let (events, callback) = recording_callback();
    let status = move_with(handle, entries, 0, callback).await;
    assert_eq!(status, 0, "the move");
    assert_eq!(
        move_codes(&events, count, LoreErrorCode::None),
        vec![LoreErrorCode::None; count],
        "every entry moves"
    );
}

/// Whether the root of the tree of `handle` lists a child named `name`.
async fn root_lists(handle: LoreRevisionTree, name: &str) -> bool {
    listed_children(handle, ROOT_NODE)
        .await
        .iter()
        .any(|child| child.name.as_str() == name)
}

/// The move makes the checks it is documented to, and stopped at each of them moves nothing: it
/// reports every entry cancelled, then the batch terminal and `COMPLETE` with the cancelled
/// status, and the tree, its free node slots included, is as before the call. The same move, a
/// listing and a commit on the handle then succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_stopped_at_each_check_moves_nothing() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let (handle, store_handle_id, entries) = move_tree("check-sweep-move-count").await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = move_with(handle, entries, token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the move run to its end");
    assert_completed_once(&events, 0);
    assert_eq!(
        move_codes(&events, MOVE_ENTRIES, LoreErrorCode::None),
        [LoreErrorCode::None; MOVE_ENTRIES]
    );
    let paths = tree_paths(handle).await;
    for path in ["/x2", "/moved/y2", "/c/f"] {
        assert!(
            paths.iter().any(|(listed, _, _, _)| listed == path),
            "{path} lists: {paths:?}"
        );
    }
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(MOVE_FILE.to_string(), MOVE_CHECKS)]),
        "the move checks where it is documented to"
    );
    release(handle, store_handle_id);

    for stop in 1..=MOVE_CHECKS {
        let (handle, store_handle_id, entries) =
            move_tree(&format!("check-sweep-move-stop-{stop}")).await;
        let before = (tree_paths(handle).await, free_slots(handle).await);
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = move_with(handle, entries.clone(), token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);
        assert_eq!(
            move_codes(&events, MOVE_ENTRIES, LoreErrorCode::Cancelled),
            [LoreErrorCode::Cancelled; MOVE_ENTRIES],
            "every entry is reported cancelled, stopped at check {stop}"
        );
        assert_eq!(
            (tree_paths(handle).await, free_slots(handle).await),
            before,
            "the move moves nothing, stopped at check {stop}"
        );

        moved(handle, entries).await;
        assert!(
            root_lists(handle, "x2").await,
            "a move after the stop lists, stopped at check {stop}"
        );
        run_commit(handle, 2).await;
        release(handle, store_handle_id);
    }
    lore::cancel::destroy(token);
}

/// A move waiting for an exclusive hold on its handle, as a commit takes, stops at a cancel,
/// reports every entry cancelled and moves nothing, and the move made again once the hold ends
/// moves every entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_cancelled_while_its_handle_is_held_exclusively_moves_nothing() {
    let (handle, store_handle_id, entries) = move_tree("check-sweep-move-held").await;
    let before = tree_paths(handle).await;
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let exclusive = internal.access_exclusive().await;
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(move_with(handle, entries.clone(), token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel_at(),
        move_wait("unless_cancelled(internal.access_shared())"),
        "the move waits for the handle"
    );
    let status = within_ten_seconds(call).await;
    drop(exclusive);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        move_codes(&events, MOVE_ENTRIES, LoreErrorCode::Cancelled),
        [LoreErrorCode::Cancelled; MOVE_ENTRIES],
        "every entry is reported cancelled"
    );
    assert_eq!(tree_paths(handle).await, before, "the move moves nothing");

    moved(handle, entries).await;
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A move waiting for the tree's moves permit, which another move or a delete holds for its batch,
/// stops at a cancel, reports every entry cancelled and moves nothing, and the move made again once
/// the permit is given back moves every entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_cancelled_while_another_call_holds_the_moves_permit_moves_nothing() {
    let (handle, store_handle_id, entries) = move_tree("check-sweep-move-permit").await;
    let before = tree_paths(handle).await;
    let (state, _) = handle_state(handle);
    let permit = state.moves_permit().await.expect("the moves permit");
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(move_with(handle, entries.clone(), token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel_at(),
        move_wait("unless_cancelled(state.moves_permit())"),
        "the move waits for the moves permit"
    );
    let status = within_ten_seconds(call).await;
    drop(permit);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        move_codes(&events, MOVE_ENTRIES, LoreErrorCode::Cancelled),
        [LoreErrorCode::Cancelled; MOVE_ENTRIES],
        "every entry is reported cancelled"
    );
    assert_eq!(tree_paths(handle).await, before, "the move moves nothing");

    moved(handle, entries).await;
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// How many files the directory of
/// [`a_move_cancelled_once_its_first_entry_applies_moves_the_whole_batch`] and of
/// [`a_delete_cancelled_once_it_removes_removes_the_whole_batch`] holds: more than a node block
/// holds, so its children reach a second block.
const SPANNING_FILES: usize = BLOCK_NODE_COUNT + 64;

/// No check stops a move once its first entry applies: with a directory of more files than a node
/// block holds, committed, and the second block held, the call renames the directory, waits for
/// that block to mark the files below it moved, is cancelled there, and once the block is let go
/// marks every file, renames the file after it in the batch, and reports every entry moved and its
/// own status. A wait on the call's cancellation, as shared code reached from the apply would make,
/// goes on waiting while the batch applies, under the call's `no_cancel` guard, and ends once the
/// call does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_move_cancelled_once_its_first_entry_applies_moves_the_whole_batch() {
    let (handle, store_handle_id) =
        load_handle("check-sweep-move-apply", Partition::from(REPOSITORY)).await;
    let seeded = added(
        handle,
        vec![
            entry(1, (ROOT_NODE, 0), "d", LoreNodeType::Directory),
            entry(2, (ROOT_NODE, 0), "e", LoreNodeType::File),
        ],
    )
    .await;
    let (directory, file) = (seeded[0], seeded[1]);
    let files = (1..)
        .take(SPANNING_FILES)
        .map(|id| entry(id, (directory, 0), &format!("f{id}"), LoreNodeType::File))
        .collect();
    added(handle, files).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;

    let (state, repository) = handle_state(handle);
    assert_eq!(
        (NodeBlock::index(directory), NodeBlock::index(file)),
        (0, 0),
        "the directory and the file are in the first block"
    );
    let first = state
        .block(repository.clone(), 0)
        .await
        .expect("the first block");
    let named = first.node(Node::index(directory)).name_hash;
    let second = state.block(repository, 1).await.expect("the second block");
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let writer = second.write_for_tests();
        held_tx.send(()).expect("the test waits");
        release_rx.recv().expect("the test lets go");
        drop(writer);
    });
    held_rx.recv().expect("the second block is held");

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let planning = Arc::new(Mutex::new(None));
    let at = planning.clone();
    let entries = vec![
        move_entry(1, directory, ROOT_NODE, "d2"),
        move_entry(2, file, ROOT_NODE, "e2"),
    ];
    let plan_last_check = 2 * entries.len();
    let last_check = start_sweep_with(&within, plan_last_check, move |cancellation| {
        *at.lock().unwrap() = Some(cancellation.clone());
    });
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(move_with(handle, entries, token, callback));
    assert!(
        super::until(|| first.node(Node::index(directory)).name_hash != named).await,
        "the move renames the directory"
    );
    end_sweep(&last_check);
    let applying = planning
        .lock()
        .unwrap()
        .take()
        .expect("the plan checks before each entry of each pass");
    lore::cancel::cancel(token);
    assert!(
        !call.is_finished(),
        "the call waits for the second block when the cancel comes"
    );
    assert!(
        applying.is_cancelled() && applying.cancelled().now_or_never().is_none(),
        "a wait on the call's cancellation goes on waiting while the batch applies"
    );
    release_tx.send(()).expect("the holder waits");
    holder.join().expect("the holder ends");

    let status = within_ten_seconds(call).await;
    assert!(
        applying.cancelled().now_or_never().is_some(),
        "a wait on the call's cancellation ends once the call does"
    );
    assert_eq!(status, 0, "the call reports its own status");
    assert_completed_once(&events, 0);
    assert_eq!(
        move_codes(&events, 2, LoreErrorCode::None),
        [LoreErrorCode::None; 2],
        "every entry moves"
    );
    assert!(
        root_lists(handle, "e2").await,
        "the file after it is renamed"
    );
    let children = listed_children(handle, directory).await;
    assert_eq!(children.len(), SPANNING_FILES, "every file still lists");
    assert!(
        children
            .iter()
            .all(|child| child.staged_action == LoreNodeStagedAction::Move as u32),
        "every file is staged as moved"
    );
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The file the delete checks and waits in.
const DELETE_FILE: &str = "lore/src/revision_tree/delete.rs";

/// How many entries the swept delete has: `base`, the added file and the added directory of
/// [`delete_tree`].
const DELETE_ENTRIES: usize = 3;

/// The checks of the swept delete run to its end: before each entry of the first pass of its
/// planning and each ancestor its second pass reads, one per entry as each stands under the root,
/// and before each directory its subtree checks walk, `base` and the added directory with the
/// directory it holds, and each child they read, two in each of `base` and the added directory,
/// and one more before its first change, which stops a cancel that came during the last read.
const DELETE_CHECKS: usize = 2 * DELETE_ENTRIES + 3 + 4 + 1;

/// A tree as [`seeded_tree`] makes it, with an added file and an added directory holding a file and
/// a directory under the root, and the State noting that a tracked node may stand below an added
/// directory, so a delete walks each entry's subtree. Answers the handle, the store's handle id,
/// and the nodes the swept delete removes: `base`, the added file and the added directory.
async fn delete_tree(label: &str) -> (LoreRevisionTree, u64, Vec<NodeID>) {
    let (handle, store_handle_id, base) = seeded_tree(label).await;
    let added_nodes = added(
        handle,
        vec![
            entry(1, (ROOT_NODE, 0), "f", LoreNodeType::File),
            entry(2, (ROOT_NODE, 0), "g", LoreNodeType::Directory),
            entry(3, (INVALID_NODE, 1), "g1", LoreNodeType::File),
            entry(4, (INVALID_NODE, 1), "g2", LoreNodeType::Directory),
        ],
    )
    .await;
    handle_state(handle).0.note_tracked_below_added();
    (
        handle,
        store_handle_id,
        vec![base, added_nodes[0], added_nodes[1]],
    )
}

/// The entries of a delete of `targets`, by entry id from 1.
fn delete_entries(targets: &[NodeID]) -> Vec<LoreRevisionTreeDeleteEntry> {
    (1..)
        .zip(targets)
        .map(|(entry_id, &node_id)| LoreRevisionTreeDeleteEntry { entry_id, node_id })
        .collect()
}

/// The delete of `entries` on `handle`, carrying `token`.
fn delete_with(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeDeleteEntry>,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    delete(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeDeleteArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
}

/// The code each of `count` entries of a delete reported, as [`codes_of`] reads them.
fn delete_codes(events: &Recorded, count: usize, batch: LoreErrorCode) -> Vec<LoreErrorCode> {
    codes_of(events, count, batch, |event| match event {
        LoreEvent::RevisionTreeDeleteComplete(data) => Some((data.entry_id, data.error_code)),
        _ => None,
    })
}

/// Deletes `targets` on `handle` with no token, asserting that every entry is removed.
async fn deleted(handle: LoreRevisionTree, targets: &[NodeID]) {
    let (events, callback) = recording_callback();
    let status = delete_with(handle, delete_entries(targets), 0, callback).await;
    assert_eq!(status, 0, "the delete");
    assert!(
        delete_codes(&events, targets.len(), LoreErrorCode::None)
            .iter()
            .all(|code| *code == LoreErrorCode::None),
        "every entry is removed"
    );
}

/// The delete makes the checks it is documented to, and stopped at each of them removes nothing:
/// it reports every entry cancelled, then the batch terminal and `COMPLETE` with the cancelled
/// status, and the tree, its free node slots included, is as before the call. The same delete, a
/// listing and a commit on the handle then succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_stopped_at_each_check_removes_nothing() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let (handle, store_handle_id, targets) = delete_tree("check-sweep-delete-count").await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = delete_with(handle, delete_entries(&targets), token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the delete run to its end");
    assert_completed_once(&events, 0);
    assert!(
        delete_codes(&events, DELETE_ENTRIES, LoreErrorCode::None)
            .iter()
            .all(|code| *code == LoreErrorCode::None)
    );
    let paths = tree_paths(handle).await;
    assert!(
        paths
            .iter()
            .all(|(_, _, action, _)| *action == LoreNodeStagedAction::Delete as u32),
        "base, its children and the deleted file are staged for deletion, and the added nodes are \
         gone: {paths:?}"
    );
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(DELETE_FILE.to_string(), DELETE_CHECKS)]),
        "the delete checks where it is documented to"
    );
    release(handle, store_handle_id);

    for stop in 1..=DELETE_CHECKS {
        let (handle, store_handle_id, targets) =
            delete_tree(&format!("check-sweep-delete-stop-{stop}")).await;
        let before = (tree_paths(handle).await, free_slots(handle).await);
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = delete_with(handle, delete_entries(&targets), token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);
        assert_eq!(
            delete_codes(&events, DELETE_ENTRIES, LoreErrorCode::Cancelled),
            [LoreErrorCode::Cancelled; DELETE_ENTRIES],
            "every entry is reported cancelled, stopped at check {stop}"
        );
        assert_eq!(
            (tree_paths(handle).await, free_slots(handle).await),
            before,
            "the delete removes nothing, stopped at check {stop}"
        );

        deleted(handle, &targets).await;
        assert!(
            listed_children(handle, ROOT_NODE)
                .await
                .iter()
                .all(|child| child.name.as_str() != "f"),
            "a delete after the stop removes the added file, stopped at check {stop}"
        );
        run_commit(handle, 2).await;
        release(handle, store_handle_id);
    }
    lore::cancel::destroy(token);
}

/// Takes `hold`, `held` on a tree that [`delete_tree`] made, and asserts that a delete waiting for
/// it stops at a cancel, reports every entry cancelled and removes nothing, and that the delete made
/// again once the hold ends removes every entry. Releases the handle.
async fn a_held_delete_cancelled_removes_nothing<G>(
    (handle, store_handle_id, targets): (LoreRevisionTree, u64, Vec<NodeID>),
    hold: impl Future<Output = G>,
    held: &str,
) {
    let before = tree_paths(handle).await;
    let hold = hold.await;
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(delete_with(
        handle,
        delete_entries(&targets),
        token,
        callback
    ));
    queued.waiting().await;
    assert_eq!(queued.cancel(), DELETE_FILE, "the delete waits for {held}");
    let status = within_ten_seconds(call).await;
    drop(hold);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        delete_codes(&events, DELETE_ENTRIES, LoreErrorCode::Cancelled),
        [LoreErrorCode::Cancelled; DELETE_ENTRIES],
        "every entry is reported cancelled"
    );
    assert_eq!(
        tree_paths(handle).await,
        before,
        "the delete removes nothing"
    );

    deleted(handle, &targets).await;
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A delete waiting for an exclusive hold on its handle, as a commit takes, stops at a cancel,
/// reports every entry cancelled and removes nothing, and the delete made again once the hold ends
/// removes every entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_cancelled_while_its_handle_is_held_exclusively_removes_nothing() {
    let tree = delete_tree("check-sweep-delete-held").await;
    let internal = rt_handle::lookup(tree.0).expect("the handle resolves");
    a_held_delete_cancelled_removes_nothing(tree, internal.access_exclusive(), "the handle").await;
}

/// A delete waiting for the tree's moves permit, which another delete or a move holds for its
/// batch, stops at a cancel, reports every entry cancelled and removes nothing, and the delete made
/// again once the permit is given back removes every entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_cancelled_while_another_call_holds_the_moves_permit_removes_nothing() {
    let tree = delete_tree("check-sweep-delete-permit").await;
    let (state, _) = handle_state(tree.0);
    let permit = async { state.moves_permit().await.expect("the moves permit") };
    a_held_delete_cancelled_removes_nothing(tree, permit, "the moves permit").await;
}

/// A delete whose first entry fails its subtree check, an added directory holding nodes that
/// read as tracked, and that is cancelled before the next entry's check, reports the failure, not
/// the cancel, for the batch and the call: the failed entry reports `INTERNAL`, each other entry
/// the cancel, and the tree is unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_with_a_failed_entry_cancelled_later_reports_the_failure() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let (handle, store_handle_id, targets) =
        delete_tree("check-sweep-delete-failed-then-cancelled").await;
    let added_directory = targets[2];
    let held: Vec<NodeID> = listed_children(handle, added_directory)
        .await
        .iter()
        .map(|child| child.node_id)
        .collect();
    settle(handle, &held).await;
    let before = tree_paths(handle).await;

    let sweep = start_sweep(&within, 2 * DELETE_ENTRIES + 3);
    let (events, callback) = recording_callback();
    let entries = delete_entries(&[added_directory, targets[0], targets[1]]);
    let status = delete_with(handle, entries, token, callback).await;
    end_sweep(&sweep);
    assert!(
        sweep.stopped_at().is_some(),
        "cancelled at the first check of the second subtree"
    );
    assert_eq!(status, Internal::FFI_CODE, "the call reports the failure");
    assert_completed_once(&events, status);
    assert_eq!(
        delete_codes(&events, DELETE_ENTRIES, LoreErrorCode::Internal),
        [
            LoreErrorCode::Internal,
            LoreErrorCode::Cancelled,
            LoreErrorCode::Cancelled
        ],
        "the mixed directory fails and the entries after it do not start"
    );
    assert_eq!(
        tree_paths(handle).await,
        before,
        "the delete removes nothing"
    );
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A delete cancelled once it has started to remove runs to its end: with a directory of more files
/// than a node block holds, committed, and the second block held, the call stages the directory for
/// deletion and waits for that block, is cancelled there, and once the block is let go stages every
/// file, reports the whole subtree removed and its own status, and leaves every file staged for
/// deletion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_cancelled_once_it_removes_removes_the_whole_batch() {
    let (handle, store_handle_id) =
        load_handle("check-sweep-delete-apply", Partition::from(REPOSITORY)).await;
    let directory = added(
        handle,
        vec![entry(1, (ROOT_NODE, 0), "d", LoreNodeType::Directory)],
    )
    .await[0];
    let files = (1..)
        .take(SPANNING_FILES)
        .map(|id| entry(id, (directory, 0), &format!("f{id}"), LoreNodeType::File))
        .collect();
    added(handle, files).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;

    let (state, repository) = handle_state(handle);
    assert_eq!(
        NodeBlock::index(directory),
        0,
        "the directory is in the first block"
    );
    let second = state.block(repository, 1).await.expect("the second block");
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let writer = second.write_for_tests();
        held_tx.send(()).expect("the test waits");
        release_rx.recv().expect("the test lets go");
        drop(writer);
    });
    held_rx.recv().expect("the second block is held");

    let token = lore::cancel::create();
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(delete_with(
        handle,
        delete_entries(&[directory]),
        token,
        callback
    ));
    let first = state
        .resident_block(0)
        .expect("the first block is resident");
    assert!(
        super::until(|| first.node(Node::index(directory)).is_staged_delete()).await,
        "the delete stages the directory"
    );
    lore::cancel::cancel(token);
    assert!(
        !call.is_finished(),
        "the call waits for the second block when the cancel comes"
    );
    release_tx.send(()).expect("the holder waits");
    holder.join().expect("the holder ends");

    let status = within_ten_seconds(call).await;
    assert_eq!(status, 0, "the call reports its own status");
    assert_completed_once(&events, 0);
    let events = take_recorded(&events);
    let outcomes: Vec<(u64, u64, LoreErrorCode)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeDeleteComplete(data) => {
                Some((data.entry_id, data.node_count, data.error_code))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        [(1, SPANNING_FILES as u64 + 1, LoreErrorCode::None)],
        "the entry reports its whole subtree removed"
    );
    assert_eq!(batch_outcomes(&events), [(BATCH_ID, LoreErrorCode::None)]);
    let children = listed_children(handle, directory).await;
    assert_eq!(children.len(), SPANNING_FILES, "every file still lists");
    assert!(
        children
            .iter()
            .all(|child| child.staged_action == LoreNodeStagedAction::Delete as u32),
        "every file is staged for deletion"
    );
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// Whether the batch of the call on `handle` has given back the moves permit and the handle's
/// claim, which it holds until its task ends: both are free.
fn batch_released(handle: LoreRevisionTree) -> bool {
    let (state, _) = handle_state(handle);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let permit_free = state.moves_permit().now_or_never().is_some();
    let claim_free = internal.access_exclusive().now_or_never().is_some();
    permit_free && claim_free
}

/// A callback that records each event, and at `COMPLETE` whether the delete's batch on `handle`
/// had ended by then ([`batch_released`]).
fn recording_at_complete(
    handle: LoreRevisionTree,
) -> (Recorded, Arc<OnceLock<bool>>, LoreEventCallback) {
    let events: Recorded = Arc::default();
    let released: Arc<OnceLock<bool>> = Arc::default();
    let (sink, at_complete) = (events.clone(), released.clone());
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
        if matches!(event, LoreEvent::Complete(_)) {
            assert!(
                at_complete.set(batch_released(handle)).is_ok(),
                "one COMPLETE"
            );
        }
        sink.lock().unwrap().push(event.clone());
    }));
    (events, released, callback)
}

/// The task a delete runs its batch in has ended by `COMPLETE`, which comes after every entry's
/// terminal and the batch terminal, for a delete that runs to its end and for one stopped at a
/// cancel: the moves permit and the handle's claim it holds are free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delete_has_ended_its_batch_by_complete() {
    let (handle, store_handle_id, targets) = delete_tree("check-sweep-delete-complete").await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let sweep = start_sweep(&within, 1);
    let (events, released, callback) = recording_at_complete(handle);
    let status = delete_with(handle, delete_entries(&targets), token, callback).await;
    end_sweep(&sweep);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    delete_codes(&events, DELETE_ENTRIES, LoreErrorCode::Cancelled);
    assert_eq!(
        released.get(),
        Some(&true),
        "stopped, the batch has ended by COMPLETE"
    );

    let (events, released, callback) = recording_at_complete(handle);
    let status = delete_with(handle, delete_entries(&targets), token, callback).await;
    assert_eq!(status, 0);
    assert_completed_once(&events, status);
    delete_codes(&events, DELETE_ENTRIES, LoreErrorCode::None);
    assert_eq!(
        released.get(),
        Some(&true),
        "run to its end, the batch has ended by COMPLETE"
    );

    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The file the commit waits for its handle in.
const COMMIT_FILE: &str = "lore/src/revision_tree/commit.rs";

/// The source of [`COMMIT_FILE`].
const COMMIT_SOURCE: &str = include_str!("../../../src/revision_tree/commit.rs");

/// The file the commit checks in once its validator has walked the staged tree, right before it
/// starts to free and write, and in its history weave.
const IN_MEMORY_COMMIT_FILE: &str = "lore-revision/src/commit.rs";

/// The file the commit's validator checks in, before each staged directory it walks.
const VERIFY_FILE: &str = "lore-revision/src/repository/verify.rs";

/// The staged directories the validator of a commit of [`commit_tree`] walks: the root, `/moved`,
/// `/moved/a`, `/c` and `/c/c1`.
const STAGED_DIRECTORIES: usize = 5;

/// The checks the history weave of a commit of [`commit_tree`] makes in [`IN_MEMORY_COMMIT_FILE`],
/// before each change the parent's own delta records, in the stretch that takes no cancel.
const WEAVE_CHECKS: usize = 4;

/// The call id of every swept commit.
const COMMIT_ID: u64 = 90;

/// The commit of `handle`, carrying `token`.
fn commit_with(
    handle: LoreRevisionTree,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    commit(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeCommitArgs {
            id: COMMIT_ID,
            handle,
            options: LoreRevisionTreeCommitOptions::default(),
        },
        callback,
    )
}

/// The code each `LORE_EVENT_REVISION_TREE_COMMIT_COMPLETE` of `events` reports, in order.
fn commit_codes(events: &Recorded) -> Vec<LoreErrorCode> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeCommitComplete(data) => {
                assert_eq!(data.id, COMMIT_ID, "the terminal carries the call id");
                Some(data.error_code)
            }
            _ => None,
        })
        .collect()
}

/// What a commit can change on a handle: the revision its tree is on, the tree it serves, every
/// path the tree holds, its free node slots, and the metadata pending on the handle.
#[derive(Debug, PartialEq)]
struct HandleAt {
    revision: Hash,
    tree: usize,
    paths: BTreeSet<(String, u32, u32, u64)>,
    free_slots: usize,
    pending_metadata: Vec<(Vec<u8>, Vec<u8>)>,
}

/// What `handle` holds that a commit can change.
async fn handle_at(handle: LoreRevisionTree) -> HandleAt {
    let (state, _) = handle_state(handle);
    let mut pending_metadata = Vec::new();
    rt_handle::lookup(handle)
        .expect("the handle resolves")
        .pending_metadata
        .read()
        .walk(|key, value, _| pending_metadata.push((key.to_vec(), value.to_vec())));
    HandleAt {
        revision: state.revision(),
        tree: Arc::as_ptr(&state) as usize,
        paths: tree_paths(handle).await,
        free_slots: free_slots(handle).await,
        pending_metadata,
    }
}

/// Asserts that a commit after a cancelled one commits: an add, a listing that shows it and a
/// commit on `handle` succeed.
async fn commits_after_the_cancel(handle: LoreRevisionTree, what: &str) {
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
        "an add after the cancel lists, {what}"
    );
    run_commit(handle, 2).await;
}

/// A tree as [`seeded_tree`] makes it, with [`BATCH`] added, so a commit's validator walks
/// [`STAGED_DIRECTORIES`] staged directories, an added directory holding a file removed, which a
/// commit frees, and [`KEY`] set on the handle. Answers the handle and the store's handle id.
async fn commit_tree(label: &str) -> (LoreRevisionTree, u64) {
    let (handle, store_handle_id, base) = seeded_tree(label).await;
    added(handle, batch(base)).await;
    let removed = added(
        handle,
        vec![
            entry(1, (ROOT_NODE, 0), "r", LoreNodeType::Directory),
            entry(2, (INVALID_NODE, 0), "r1", LoreNodeType::File),
        ],
    )
    .await;
    deleted(handle, &removed[..1]).await;
    let (_, callback) = recording_callback();
    assert_eq!(set_key(handle, 0, callback).await, 0, "the metadata set");
    (handle, store_handle_id)
}

/// The commit makes the checks it is documented to, before each staged directory its validator
/// walks and once right before it starts to free and write, and stopped at each of them commits
/// nothing: it reports `LORE_EVENT_REVISION_TREE_COMMIT_COMPLETE` once with the cancelled code and
/// `COMPLETE` with the cancelled status, and the handle serves the same tree, on the same revision,
/// with the same paths, free node slots and pending metadata, and keeps the upload choice the commit
/// resolved. An add, a listing and a commit on the handle then succeed. The checks its history
/// weave makes after those come in the stretch that takes no cancel: a cancel there leaves the
/// commit to complete. The sweep stops the commit at every site it counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_stopped_at_each_check_commits_nothing() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let (handle, store_handle_id) = commit_tree("check-sweep-commit-count").await;
    let before = handle_at(handle).await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = commit_with(handle, token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the commit run to its end");
    assert_completed_once(&events, 0);
    assert_eq!(commit_codes(&events), [LoreErrorCode::None]);
    let committed = handle_at(handle).await;
    assert_ne!(committed.revision, before.revision, "the commit commits");
    assert!(
        committed.free_slots > before.free_slots,
        "the commit frees the removed directory"
    );
    let sites = counting.sites();
    assert_eq!(
        by_file(&sites),
        BTreeMap::from([
            (VERIFY_FILE.to_string(), STAGED_DIRECTORIES),
            (IN_MEMORY_COMMIT_FILE.to_string(), 1 + WEAVE_CHECKS),
        ]),
        "the commit checks where it is documented to"
    );
    release(handle, store_handle_id);

    let cancelling = STAGED_DIRECTORIES + 1;
    let before_writes = sites[cancelling - 1];
    let mut stopped = BTreeSet::new();
    for stop in 1..=sites.len() {
        let (handle, store_handle_id) =
            commit_tree(&format!("check-sweep-commit-stop-{stop}")).await;
        let before = handle_at(handle).await;
        let (_, context) = handle_state(handle);
        context.set_disable_upload(false);
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = commit_with(handle, token, callback).await;
        end_sweep(&sweep);
        let site = sweep
            .stopped_at()
            .unwrap_or_else(|| panic!("stopped at check {stop}"));
        stopped.insert(site.to_string());
        if stop > cancelling {
            assert!(
                Path::new(site.file()).ends_with(IN_MEMORY_COMMIT_FILE) && site != before_writes,
                "the weave's check {stop}: {site}"
            );
            assert_eq!(status, 0, "the commit takes no cancel at check {stop}");
            assert_completed_once(&events, 0);
            assert_eq!(
                commit_codes(&events),
                [LoreErrorCode::None],
                "the commit completes, stopped at check {stop}"
            );
            assert_ne!(
                handle_at(handle).await.revision,
                before.revision,
                "the commit commits, stopped at check {stop}"
            );
            release(handle, store_handle_id);
            continue;
        }
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);
        assert_eq!(
            commit_codes(&events),
            [LoreErrorCode::Cancelled],
            "one terminal reports the cancel, stopped at check {stop}"
        );
        assert_eq!(
            handle_at(handle).await,
            before,
            "the commit commits nothing, stopped at check {stop}"
        );
        assert!(
            context.disable_upload(),
            "the upload choice the commit resolved stays on the handle, stopped at check {stop}"
        );
        commits_after_the_cancel(handle, &format!("stopped at check {stop}")).await;
        release(handle, store_handle_id);
    }
    assert_eq!(
        stopped,
        distinct_sites(&sites).into_keys().collect(),
        "the sweep stops the commit at every site it counted"
    );
    lore::cancel::destroy(token);
}

/// A commit waiting for its exclusive hold on its handle while another call holds the handle stops
/// at a cancel: it reports the cancel on its terminal and `COMPLETE`, and leaves the handle as it
/// was, its upload choice included, and an add, a listing and a commit on the handle then succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_cancelled_while_another_call_holds_its_handle_commits_nothing() {
    let (handle, store_handle_id) = commit_tree("check-sweep-commit-held").await;
    let before = handle_at(handle).await;
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    internal.repository_context.set_disable_upload(false);
    let shared = internal.access_shared().await;
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(commit_with(handle, token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel_at(),
        wait_site(
            COMMIT_FILE,
            COMMIT_SOURCE,
            "unless_cancelled(internal.access_exclusive())"
        ),
        "the commit waits for the handle"
    );
    let status = within_ten_seconds(call).await;
    drop(shared);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(commit_codes(&events), [LoreErrorCode::Cancelled]);
    assert_eq!(
        handle_at(handle).await,
        before,
        "the commit commits nothing"
    );
    assert!(
        !internal.repository_context.disable_upload(),
        "a commit that never held the handle resolves no upload choice on it"
    );

    commits_after_the_cancel(handle, "after a cancelled wait").await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A tree on a new store named `label` that holds, added, a directory `d` of more files than a node
/// block holds and a file `e` beside it, with `d` then removed, which the next commit frees, and a
/// thread that holds the second node block, which holds files of `d`, until the sender it answers
/// sends. A commit then waits for that block once it starts to free, and runs on once the thread
/// lets go. Answers the handle, the store's handle id, the node of `e`, the thread and the sender.
async fn tree_held_while_it_frees(
    label: &str,
) -> (
    LoreRevisionTree,
    u64,
    NodeID,
    std::thread::JoinHandle<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (handle, store_handle_id) = load_handle(label, Partition::from(REPOSITORY)).await;
    let seeded = added(
        handle,
        vec![
            entry(1, (ROOT_NODE, 0), "d", LoreNodeType::Directory),
            entry(2, (ROOT_NODE, 0), "e", LoreNodeType::File),
        ],
    )
    .await;
    let (directory, file) = (seeded[0], seeded[1]);
    let files = (1..)
        .take(SPANNING_FILES)
        .map(|id| entry(id, (directory, 0), &format!("f{id}"), LoreNodeType::File))
        .collect();
    added(handle, files).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    deleted(handle, &[directory]).await;
    assert_eq!(
        (NodeBlock::index(directory), NodeBlock::index(file)),
        (0, 0),
        "the directory and the file are in the first block"
    );

    let (state, repository) = handle_state(handle);
    let second = state.block(repository, 1).await.expect("the second block");
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let writer = second.write_for_tests();
        held_tx.send(()).expect("the test waits");
        release_rx.recv().expect("the test lets go");
        drop(writer);
    });
    held_rx.recv().expect("the second block is held");
    (handle, store_handle_id, file, holder, release_tx)
}

/// No check stops a commit once it starts to free and write: on a tree of
/// [`tree_held_while_it_frees`], the commit checks the root and, right before it starts to free,
/// once more, then waits for the held block while it frees the removed directory, is cancelled
/// there, and once the block is let go commits and reports its own status. A wait on the call's
/// cancellation, as shared code reached from the stretch would make, goes on waiting while the
/// commit frees and writes, under the commit's `no_cancel` guard, and ends once the call does. The
/// test cancels once the commit has taken the removed directory out of the tree's pending queue,
/// which it does only once it holds its guard and starts to free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_cancelled_once_it_starts_to_free_and_write_commits() {
    let (handle, store_handle_id, file, holder, release_tx) =
        tree_held_while_it_frees("check-sweep-commit-stretch").await;
    let (state, _) = handle_state(handle);
    assert_eq!(
        state.pending_roots_for_tests(),
        1,
        "the removed directory waits to be freed"
    );

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let checked = Arc::new(Mutex::new(None));
    let at = checked.clone();
    let last_check = start_sweep_with(&within, 2, move |cancellation| {
        *at.lock().unwrap() = Some(cancellation.clone());
    });
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(commit_with(handle, token, callback));
    assert!(
        super::until(|| checked.lock().unwrap().is_some()).await,
        "the commit checks before it starts to free"
    );
    end_sweep(&last_check);
    let committing = checked
        .lock()
        .unwrap()
        .take()
        .expect("the commit checks the root, then once more");
    assert!(
        super::until(|| state.pending_roots_for_tests() == 0).await,
        "the commit starts to free the removed directory"
    );
    lore::cancel::cancel(token);
    assert!(
        !call.is_finished(),
        "the commit waits for the held block when the cancel comes"
    );
    assert!(
        committing.is_cancelled() && committing.cancelled().now_or_never().is_none(),
        "a wait on the call's cancellation goes on waiting while the commit frees and writes"
    );
    release_tx.send(()).expect("the holder waits");
    holder.join().expect("the holder ends");

    let status = within_ten_seconds(call).await;
    assert!(
        committing.cancelled().now_or_never().is_some(),
        "a wait on the call's cancellation ends once the call does"
    );
    assert_eq!(status, 0, "the call reports its own status");
    assert_completed_once(&events, 0);
    assert_eq!(commit_codes(&events), [LoreErrorCode::None]);
    assert!(
        !state.revision().is_zero(),
        "the tree is on the new revision"
    );
    assert_eq!(
        children_of(handle, ROOT_NODE).await,
        [(file, LoreNodeStagedAction::None as u32)],
        "the file is committed and the removed directory is gone"
    );
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// An add waiting for its handle behind a commit that holds it, while the commit waits for the held
/// block of [`tree_held_while_it_frees`], stops at a cancel and adds nothing, and the commit then
/// commits once the block is let go, and the add made again adds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_cancelled_while_a_commit_holds_its_handle_adds_nothing() {
    let (handle, store_handle_id, _, holder, release_tx) =
        tree_held_while_it_frees("check-sweep-commit-holds").await;
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let (commit_events, commit_callback) = recording_callback();
    let committing = lore_base::lore_spawn!(commit_with(handle, 0, commit_callback));
    assert!(
        super::until(|| internal.access_shared().now_or_never().is_none()).await,
        "the commit holds the handle"
    );

    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let entries = vec![entry(1, (ROOT_NODE, 0), "g", LoreNodeType::File)];
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(add_with(handle, entries.clone(), token, callback));
    queued.waiting().await;
    assert_eq!(queued.cancel(), ADD_FILE, "the add waits for the handle");
    let status = within_ten_seconds(call).await;
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        add_codes(&events, 1, LoreErrorCode::Cancelled),
        [LoreErrorCode::Cancelled],
        "the entry is reported cancelled"
    );
    assert!(
        !committing.is_finished(),
        "the commit still waits for the held block"
    );

    release_tx.send(()).expect("the holder waits");
    holder.join().expect("the holder ends");
    assert_eq!(within_ten_seconds(committing).await, 0, "the commit");
    assert_eq!(commit_codes(&commit_events), [LoreErrorCode::None]);
    assert!(
        !root_lists(handle, "g").await,
        "the cancelled add adds nothing"
    );
    added(handle, entries).await;
    assert!(root_lists(handle, "g").await, "the add made again adds");
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A tree loaded from the zero revision on a store opened on an instance at a new directory of
/// `prefix`, online, with a remote whose revision service `server` serves, which answers every
/// branch get with a branch that holds no latest and no metadata where it answers. Answers the
/// directory, the handle, the store's handle id and the server.
async fn tree_on_a_remote(
    prefix: &str,
) -> (
    lore_base::test_util::TempDir,
    LoreRevisionTree,
    u64,
    Arc<ScriptedRevisionServer>,
) {
    let root = lore_base::test_util::TempDir::new(prefix);
    crate::call::new_local_repository(root.path()).await;
    let server = ScriptedRevisionServer::new(Default::default());
    let revision = server.revision().await;
    let protocol = HeldProtocol::holding_environment().serving_revision(move || revision.clone());
    protocol.release();
    let scheme = register_scheme(Arc::new(protocol));
    let store =
        super::storage::open_handle_on_remote(root.path(), &format!("{scheme}://remote.invalid"))
            .await;
    let handle = load_tree(store, Partition::from(REPOSITORY)).await;
    (root, handle, store.handle_id, server)
}

/// A commit on a branch the local store holds neither the latest revision nor the metadata of
/// reads the branch from the remote. Cancelled while that read waits after a throttled answer, the
/// commit stops there, making no check after it, commits nothing, and reports the cancel on its
/// terminal and `COMPLETE`, and the commit made again with no token commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_cancelled_while_it_reads_its_branch_from_the_remote_commits_nothing() {
    let (_root, handle, store_handle_id, server) =
        tree_on_a_remote("lore-check-sweep-commit-latest-").await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    added(
        handle,
        vec![entry(1, (ROOT_NODE, 0), "f", LoreNodeType::File)],
    )
    .await;
    let before = handle_at(handle).await;

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    server.script_gets([Reply::Throttled, Reply::Answered]);
    let sweep = start_sweep(&within, 1);
    let (events, callback) = recording_callback();
    let status = commit_with(handle, token, callback).await;
    end_sweep(&sweep);
    let sites = sweep.sites();
    assert!(
        matches!(sites.as_slice(), [site] if site.file().replace('\\', "/").starts_with("lore-transport/")),
        "the commit stops in its read of the remote and checks nothing after it: {sites:?}"
    );
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(commit_codes(&events), [LoreErrorCode::Cancelled]);
    assert_eq!(
        handle_at(handle).await,
        before,
        "the commit commits nothing"
    );

    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A commit that starts a branch whose metadata the local store doesn't hold reads it from the
/// remote. Cancelled while that read waits after a throttled answer, the commit reports the cancel,
/// not invalid arguments, on its terminal and `COMPLETE`, and commits nothing, and the commit made
/// again on the branch it continues commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_cancelled_while_it_reads_the_branch_it_starts_reports_the_cancel() {
    let (_root, handle, store_handle_id, server) =
        tree_on_a_remote("lore-check-sweep-commit-branch-").await;
    let continued = Context::from(uuid::Uuid::now_v7());
    set_branch(handle, continued).await;
    added(
        handle,
        vec![entry(1, (ROOT_NODE, 0), "f", LoreNodeType::File)],
    )
    .await;
    run_commit(handle, 1).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    added(
        handle,
        vec![entry(2, (ROOT_NODE, 0), "g", LoreNodeType::File)],
    )
    .await;
    let before = handle_at(handle).await;

    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    server.script_gets([Reply::Throttled, Reply::Answered]);
    let sweep = start_sweep(&within, 1);
    let (events, callback) = recording_callback();
    let status = commit_with(handle, token, callback).await;
    end_sweep(&sweep);
    assert!(
        sweep.stopped_at().is_some_and(|site| site
            .file()
            .replace('\\', "/")
            .starts_with("lore-transport/")),
        "the commit stops in its read of the remote"
    );
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(commit_codes(&events), [LoreErrorCode::Cancelled]);
    assert_eq!(
        handle_at(handle).await,
        before,
        "the commit commits nothing"
    );

    set_branch(handle, continued).await;
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The source of [`ADD_FILE`], where the link add checks and waits.
const ADD_SOURCE: &str = include_str!("../../../src/revision_tree/add.rs");

/// How many entries the swept link add has: the restore of the deleted link `old`, the link `a`
/// of the same repository exposing its folder `src`, and the link `m` of another repository.
const LINK_ENTRIES: usize = 3;

/// The checks of the link add of [`link_batch`] on a tree of [`link_tree`] run to its end: before
/// each entry it plans, before each child of the root it reads and at its end, twice, before each
/// link it checks and before it checks the folder each exposes, before it waits for the moves
/// permit, and before each link it adds.
const LINK_CHECKS: usize = LINK_ENTRIES + 2 * 2 + 2 * LINK_ENTRIES + 1 + LINK_ENTRIES;

/// A tree loaded on a new store named `label`, with the store's handle id, the two repositories
/// the swept link add links, committed on the store, and the link node `old`. The tree holds,
/// committed, `old`, linking the first repository, and `old` is then staged for deletion.
async fn link_tree(label: &str) -> (LoreRevisionTree, u64, [LinkedRepository; 2], NodeID) {
    let (handle, store_handle_id) = load_handle(label, Partition::from(REPOSITORY)).await;
    let store = lore::storage::handle::LoreStore {
        handle_id: store_handle_id,
    };
    let lib = commit_linked_repository(store, Partition::from([0x7du8; 16])).await;
    let tools = commit_linked_repository(store, Partition::from([0x7eu8; 16])).await;
    let old = link_add_one(
        handle,
        link_add_entry(
            1,
            ROOT_NODE,
            "old",
            &lib,
            (BranchId::from(LINK_BRANCH), 0, ROOT_NODE),
        ),
    )
    .await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    run_commit(handle, 1).await;
    let status = delete(
        LoreGlobalArgs::default(),
        LoreRevisionTreeDeleteArgs {
            batch_id: 1,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeDeleteEntry {
                entry_id: 1,
                node_id: old,
            }]),
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "the delete");
    (handle, store_handle_id, [lib, tools], old)
}

/// The branch every link of the swept link add follows.
const LINK_BRANCH: [u8; 16] = [0x7f; 16];

/// The entries of the swept link add, by entry id from 1, for the repositories of [`link_tree`],
/// each following [`LINK_BRANCH`]; the link of the second repository does not auto-follow.
fn link_batch(linked: &[LinkedRepository; 2]) -> Vec<LoreRevisionTreeLinkAddEntry> {
    let [lib, tools] = linked;
    let branch = BranchId::from(LINK_BRANCH);
    let no_follow = LinkFlags::DisableAutoFollow.bits();
    vec![
        link_add_entry(1, ROOT_NODE, "old", lib, (branch, 0, ROOT_NODE)),
        link_add_entry(2, ROOT_NODE, "a", lib, (branch, 0, lib.src)),
        link_add_entry(3, ROOT_NODE, "m", tools, (branch, no_follow, ROOT_NODE)),
    ]
}

/// The link `t`, which mounts the second repository of [`link_tree`] as the link `m` of
/// [`link_batch`] does.
fn mount_entry(tools: &LinkedRepository) -> LoreRevisionTreeLinkAddEntry {
    let no_follow = LinkFlags::DisableAutoFollow.bits();
    link_add_entry(
        4,
        ROOT_NODE,
        "t",
        tools,
        (BranchId::from(LINK_BRANCH), no_follow, ROOT_NODE),
    )
}

/// A tree as [`link_tree`] makes it that also holds the link [`mount_entry`] adds, so the link `m`
/// of [`link_batch`] links a repository the tree mounts.
async fn mounted_link_tree(label: &str) -> (LoreRevisionTree, u64, [LinkedRepository; 2], NodeID) {
    let (handle, store_handle_id, linked, old) = link_tree(label).await;
    link_add_one(handle, mount_entry(&linked[1])).await;
    (handle, store_handle_id, linked, old)
}

/// The checks of the swept link add, of [`link_batch`] on a tree of [`mounted_link_tree`], run to
/// its end: those [`LINK_CHECKS`] counts, one more in each of the two walks of the root's children,
/// before the link `t`, and one before it reads `t`, the tree's mount of the repository `m` links.
const MOUNTED_LINK_CHECKS: usize = LINK_CHECKS + 2 + 1;

/// The link add of `entries` to `handle`, carrying `token`.
fn link_add_with(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeLinkAddEntry>,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    link_add(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeLinkAddArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
}

/// The names of the children of a root not staged for deletion, and the row of each link of its
/// link list, as `(name of its node, repository, revision, branch, flags)`, sorted.
type LiveLinks = (
    BTreeSet<String>,
    Vec<(String, Partition, Hash, Context, u32)>,
);

/// The [`LiveLinks`] of the tree of `handle`.
async fn live_links(handle: LoreRevisionTree) -> LiveLinks {
    let children = listed_children(handle, ROOT_NODE).await;
    let live = children
        .iter()
        .filter(|child| child.staged_action != LoreNodeStagedAction::Delete as u32)
        .map(|child| child.name.as_str().to_string())
        .collect();
    let name_of = |node: NodeID| {
        children
            .iter()
            .find(|child| child.node_id == node)
            .map(|child| child.name.as_str().to_string())
            .expect("a row names a child of the root")
    };
    let mut rows: Vec<_> = link_rows(handle)
        .await
        .into_iter()
        .map(|(repository, node, revision, branch, flags)| {
            (name_of(node), repository, revision, branch, flags)
        })
        .collect();
    rows.sort_unstable();
    (live, rows)
}

/// The live children and rows [`live_links`] reads of a tree holding the links of `entries` whose
/// `applied` says so.
fn expected_links(entries: &[LoreRevisionTreeLinkAddEntry], applied: &[bool]) -> LiveLinks {
    let added = entries.iter().zip(applied).filter(|(_, applied)| **applied);
    let live = added
        .clone()
        .map(|(entry, _)| entry.name.as_str().to_string())
        .collect();
    let mut rows: Vec<_> = added
        .map(|(entry, _)| {
            (
                entry.name.as_str().to_string(),
                entry.repository,
                entry.revision,
                entry.branch,
                entry.flags,
            )
        })
        .collect();
    rows.sort_unstable();
    (live, rows)
}

/// The live children and rows [`live_links`] reads of a tree of [`mounted_link_tree`] holding,
/// beside its link `t`, the links of `entries` whose `applied` says so.
fn expected_mounted_links(
    tools: &LinkedRepository,
    entries: &[LoreRevisionTreeLinkAddEntry],
    applied: &[bool],
) -> LiveLinks {
    let mut links = vec![mount_entry(tools)];
    links.extend_from_slice(entries);
    let mut added = vec![true];
    added.extend_from_slice(applied);
    expected_links(&links, &added)
}

/// The link add makes the checks it is documented to, on a tree mounting one of the repositories it
/// links, and stopped at each of them reports each entry once, its own result or the cancel, then
/// the batch terminal and `COMPLETE` with the cancelled status. The tree then holds exactly the
/// links reported added, each with its row, the restore of a link reported cancelled leaving it
/// staged for deletion, and a link add of the entries reported cancelled and a commit on the handle
/// succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_add_stopped_at_each_check_holds_exactly_the_links_it_reports_added() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let (handle, store_handle_id, linked, old) =
        mounted_link_tree("check-sweep-link-add-count").await;
    let entries = link_batch(&linked);
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = link_add_with(handle, entries.clone(), token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the link add run to its end");
    assert_completed_once(&events, 0);
    let codes = add_codes(&events, LINK_ENTRIES, LoreErrorCode::None);
    assert_eq!(codes, [LoreErrorCode::None; LINK_ENTRIES]);
    assert_eq!(
        live_links(handle).await,
        expected_mounted_links(&linked[1], &entries, &[true; LINK_ENTRIES])
    );
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(ADD_FILE.to_string(), MOUNTED_LINK_CHECKS)]),
        "the link add checks where it is documented to"
    );
    release(handle, store_handle_id);

    for stop in 1..=MOUNTED_LINK_CHECKS {
        let (handle, store_handle_id, linked, restored) =
            mounted_link_tree(&format!("check-sweep-link-add-stop-{stop}")).await;
        assert_eq!(restored, old, "each tree numbers its nodes alike");
        let entries = link_batch(&linked);
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = link_add_with(handle, entries.clone(), token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);
        let codes = add_codes(&events, LINK_ENTRIES, LoreErrorCode::Cancelled);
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
        let applied: Vec<bool> = codes
            .iter()
            .map(|code| *code == LoreErrorCode::None)
            .collect();
        assert_eq!(
            live_links(handle).await,
            expected_mounted_links(&linked[1], &entries, &applied),
            "the tree holds exactly the links reported added, stopped at check {stop}"
        );

        let rest: Vec<_> = entries
            .iter()
            .zip(&applied)
            .filter(|(_, applied)| !**applied)
            .map(|(entry, _)| entry.clone())
            .collect();
        let (events, callback) = recording_callback();
        assert_eq!(
            link_add_with(handle, rest, 0, callback).await,
            0,
            "a link add of the cancelled entries succeeds, stopped at check {stop}: {:?}",
            take_recorded(&events)
        );
        assert_eq!(
            live_links(handle).await,
            expected_mounted_links(&linked[1], &entries, &[true; LINK_ENTRIES]),
            "stopped at check {stop}"
        );
        run_commit(handle, 2).await;
        release(handle, store_handle_id);
    }
    lore::cancel::destroy(token);
}

/// A link add waiting for the tree's moves permit, which a delete or a move holds for its batch,
/// stops at a cancel, reports every entry cancelled and adds no link, and the link add made again
/// once the permit is given back adds every link with its row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_add_cancelled_while_another_call_holds_the_moves_permit_adds_no_link() {
    let (handle, store_handle_id, linked, _) = link_tree("check-sweep-link-add-permit").await;
    let entries = link_batch(&linked);
    let before = live_links(handle).await;
    let (state, _) = handle_state(handle);
    let permit = state.moves_permit().await.expect("the moves permit");
    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, LINK_PERMIT_WAIT);
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(link_add_with(handle, entries.clone(), token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel_at(),
        wait_site(
            ADD_FILE,
            ADD_SOURCE,
            "unless_cancelled(state.moves_permit())"
        ),
        "the link add waits for the moves permit"
    );
    let status = within_ten_seconds(call).await;
    drop(permit);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    let codes = add_codes(&events, LINK_ENTRIES, LoreErrorCode::Cancelled);
    assert_eq!(
        codes,
        [LoreErrorCode::Cancelled; LINK_ENTRIES],
        "every entry is reported cancelled"
    );
    assert_eq!(
        live_links(handle).await,
        before,
        "the link add adds nothing"
    );

    let (events, callback) = recording_callback();
    assert_eq!(
        link_add_with(handle, entries.clone(), 0, callback).await,
        0,
        "got {:?}",
        take_recorded(&events)
    );
    assert_eq!(
        live_links(handle).await,
        expected_links(&entries, &[true; LINK_ENTRIES])
    );
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The check or wait of the swept link add at which it waits for the moves permit: counted after
/// every check before it.
const LINK_PERMIT_WAIT: usize = LINK_CHECKS - LINK_ENTRIES + 1;

/// A link add of [`link_batch`], a restore and two new links, waits for the tree's moves permit,
/// which a delete or a move holds for its batch, before it adds any: while the permit is held the
/// tree holds none of their rows. Once the permit is given back, the call adds every link with its
/// row and succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_add_waits_for_the_moves_permit_to_add_its_links() {
    let (handle, store_handle_id, linked, _) = link_tree("check-sweep-link-add-waits").await;
    let entries = link_batch(&linked);
    let before = live_links(handle).await;
    let (state, _) = handle_state(handle);
    let permit = state.moves_permit().await.expect("the moves permit");
    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, LINK_PERMIT_WAIT);
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(link_add_with(handle, entries.clone(), token, callback));
    queued.waiting().await;
    end_sweep(&queued.sweep);
    assert_eq!(
        site_of(queued.sweep.stopped_at()),
        wait_site(
            ADD_FILE,
            ADD_SOURCE,
            "unless_cancelled(state.moves_permit())"
        ),
        "the link add waits for the moves permit"
    );
    assert_eq!(live_links(handle).await, before, "no link while it waits");

    drop(permit);
    assert_eq!(within_ten_seconds(call).await, 0, "the link add succeeds");
    assert_completed_once(&events, 0);
    assert_eq!(
        live_links(handle).await,
        expected_links(&entries, &[true; LINK_ENTRIES])
    );
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The check of the link add of [`link_batch`] it makes before it joins its handle to add its
/// links: counted after every check before it.
const LINK_JOIN_CHECK: usize = LINK_CHECKS - LINK_ENTRIES;

/// A link add whose handle a close marks invalid once the entries are checked, before the links
/// are added, fails each link with `INTERNAL` and adds none, and the handle made valid again then
/// adds them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_add_whose_handle_closes_before_it_adds_its_links_fails_each_link() {
    let (handle, store_handle_id, linked, _) = link_tree("check-sweep-link-add-closed").await;
    let entries = link_batch(&linked);
    let before = live_links(handle).await;
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let closing = internal.clone();
    let sweep = start_sweep_with(&within, LINK_JOIN_CHECK, move |_| {
        closing.invalid.store(true, Ordering::SeqCst);
    });
    let (events, callback) = recording_callback();
    let status = link_add_with(handle, entries.clone(), token, callback).await;
    end_sweep(&sweep);
    internal.invalid.store(false, Ordering::SeqCst);
    assert!(sweep.stopped_at().is_some(), "the add reaches the check");
    assert_eq!(status, Internal::FFI_CODE);
    assert_completed_once(&events, status);
    assert_eq!(
        add_codes(&events, LINK_ENTRIES, LoreErrorCode::Internal),
        [LoreErrorCode::Internal; LINK_ENTRIES],
        "every link fails"
    );
    assert_eq!(
        live_links(handle).await,
        before,
        "the link add adds nothing"
    );

    let (events, callback) = recording_callback();
    assert_eq!(
        link_add_with(handle, entries.clone(), 0, callback).await,
        0,
        "got {:?}",
        take_recorded(&events)
    );
    assert_eq!(
        live_links(handle).await,
        expected_links(&entries, &[true; LINK_ENTRIES])
    );
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// A link add dropped while it waits for the tree's moves permit still adds every link with its
/// row once the permit is given back: its links run in a task the call waits for, which a dropped
/// call leaves running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_add_dropped_while_it_waits_for_the_moves_permit_still_adds_its_links() {
    let (handle, store_handle_id, linked, _) = link_tree("check-sweep-link-add-dropped").await;
    let entries = link_batch(&linked);
    let (state, _) = handle_state(handle);
    let permit = state.moves_permit().await.expect("the moves permit");
    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, LINK_PERMIT_WAIT);
    let call = lore_base::lore_spawn!(link_add_with(handle, entries.clone(), token, None));
    queued.waiting().await;
    end_sweep(&queued.sweep);

    call.abort();
    assert!(
        call.await.is_err_and(|error| error.is_cancelled()),
        "the call is dropped"
    );
    drop(permit);

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while link_rows(handle).await.len() < LINK_ENTRIES {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the dropped call registers its rows, after every link node");
    assert_eq!(
        live_links(handle).await,
        expected_links(&entries, &[true; LINK_ENTRIES]),
        "every link lands, each with its row"
    );
    run_commit(handle, 2).await;
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The check or wait at which a link add of one link under the root of [`link_tree`] waits for the
/// moves permit: after its check of the entry, the two of its walk of the root's children, its
/// check of the link, its check before it checks the folder the link exposes and its check before
/// it adds its links.
const ONE_LINK_PERMIT_WAIT: usize = 1 + 2 + 1 + 1 + 1 + 1;

/// Runs a link add of each of `links`, one link under the root of [`link_tree`] by entry id 1, on
/// `handle`, starting the next once the one before waits for the tree's moves permit, which this
/// holds meanwhile, then gives the permit back, and answers each call's status and events, in
/// order.
async fn link_adds_queued_on_the_moves_permit(
    handle: LoreRevisionTree,
    links: Vec<LoreRevisionTreeLinkAddEntry>,
) -> Vec<(i32, Recorded)> {
    let (state, _) = handle_state(handle);
    let permit = state.moves_permit().await.expect("the moves permit");
    let mut calls = Vec::with_capacity(links.len());
    for link in links {
        let token = lore::cancel::create();
        let queued = Queued::sweep_from(token, ONE_LINK_PERMIT_WAIT);
        let (events, callback) = recording_callback();
        let call = lore_base::lore_spawn!(link_add_with(handle, vec![link], token, callback));
        queued.waiting().await;
        end_sweep(&queued.sweep);
        assert_eq!(
            site_of(queued.sweep.stopped_at()),
            wait_site(
                ADD_FILE,
                ADD_SOURCE,
                "unless_cancelled(state.moves_permit())"
            ),
            "the link add waits for the moves permit"
        );
        calls.push((call, events, token));
    }
    drop(permit);
    let mut outcomes = Vec::with_capacity(calls.len());
    for (call, events, token) in calls {
        outcomes.push((within_ten_seconds(call).await, events));
        lore::cancel::destroy(token);
    }
    outcomes
}

/// The index in `statuses` of the one call that succeeded, and that of the other, which failed
/// with `LORE_ERROR_CODE_INTERNAL`.
fn one_succeeded(statuses: [i32; 2]) -> (usize, usize) {
    let won = statuses
        .iter()
        .position(|status| *status == 0)
        .expect("one call succeeds");
    let lost = 1 - won;
    assert_eq!(
        statuses[lost],
        LoreErrorCode::Internal as i32,
        "the other fails"
    );
    (won, lost)
}

/// The code of the one entry `events` report on `RevisionTreeAddComplete`, of a call that failed.
fn failed_link_code(events: &Recorded) -> LoreErrorCode {
    add_codes(events, 1, LoreErrorCode::Internal)[0]
}

/// Two link adds restoring the deleted link `old` of [`link_tree`], each to a target of its own,
/// both checked before either adds: one restores it, and the other, finding it restored, fails its
/// entry and leaves the link with the target, the folder and the row of the restore that landed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_restore_refused_leaves_the_restored_link_as_it_is() {
    let (handle, store_handle_id, [lib, tools], old) =
        link_tree("check-sweep-link-restore-race").await;
    let branch = BranchId::from(LINK_BRANCH);
    let restores = vec![
        link_add_entry(1, ROOT_NODE, "old", &lib, (branch, 0, lib.src)),
        link_add_entry(1, ROOT_NODE, "old", &tools, (branch, 0, ROOT_NODE)),
    ];

    let outcomes = link_adds_queued_on_the_moves_permit(handle, restores.clone()).await;

    let (won, lost) = one_succeeded([outcomes[0].0, outcomes[1].0]);
    assert_eq!(
        failed_link_code(&outcomes[lost].1),
        LoreErrorCode::InvalidArguments
    );
    let winner = &restores[won];
    let node = stored_node(handle, old).await;
    assert_eq!(
        (node.address.hash, node.address.context, node.child),
        (
            winner.revision,
            Context::from(winner.repository),
            winner.source_node_id
        ),
        "the link keeps the target and the folder of the restore that landed"
    );
    assert_eq!(
        link_rows(handle).await,
        vec![(
            winner.repository,
            old,
            winner.revision,
            winner.branch,
            winner.flags
        )]
    );
    run_commit(handle, 2).await;
    release(handle, store_handle_id);
}

/// Two link adds of two repositories checked against a link list with room for one more link, both
/// checked before either adds: one registers its row, and the other, whose row the full list
/// refuses, fails its entry as `OVERSIZED` and leaves its link node in the tree without its row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_whose_row_the_full_link_list_refuses_stays_without_its_row() {
    let (handle, store_handle_id, [lib, tools], _) = link_tree("check-sweep-link-list-full").await;
    fill_link_list(handle, 0..MAX_LINK_COUNT as u32 - 1).await;
    let branch = BranchId::from(LINK_BRANCH);
    let links = vec![
        link_add_entry(1, ROOT_NODE, "x", &lib, (branch, 0, ROOT_NODE)),
        link_add_entry(1, ROOT_NODE, "y", &tools, (branch, 0, ROOT_NODE)),
    ];

    let outcomes = link_adds_queued_on_the_moves_permit(handle, links.clone()).await;

    let (won, lost) = one_succeeded([outcomes[0].0, outcomes[1].0]);
    assert_eq!(
        failed_link_code(&outcomes[lost].1),
        LoreErrorCode::Oversized
    );
    let children = listed_children(handle, ROOT_NODE).await;
    let node_of = |link: &LoreRevisionTreeLinkAddEntry| {
        children
            .iter()
            .find(|child| child.name.as_str() == link.name.as_str())
            .map(|child| child.node_id)
            .expect("the link node is in the tree")
    };
    let rows = link_rows(handle).await;
    assert_eq!(rows.len(), MAX_LINK_COUNT);
    let row_nodes: Vec<NodeID> = rows
        .iter()
        .filter(|row| row.0 == lib.repository || row.0 == tools.repository)
        .map(|row| row.1)
        .collect();
    let (won_node, lost_node) = (node_of(&links[won]), node_of(&links[lost]));
    assert_eq!(
        row_nodes,
        vec![won_node],
        "the refused link {lost_node} has no row"
    );
    release(handle, store_handle_id);
}

/// The file and line of `site`, a site a sweep stopped at.
fn site_of(site: Option<&'static std::panic::Location<'static>>) -> (String, u32) {
    let site = site.expect("the sweep stopped");
    (site.file().replace('\\', "/"), site.line())
}

/// A tree loaded on a new store named `label`, with the store's handle id and a committed revision
/// of a repository it links.
async fn nested_link_tree(label: &str) -> (LoreRevisionTree, u64, LinkedRepository) {
    let (handle, store_handle_id) = load_handle(label, Partition::from(REPOSITORY)).await;
    let store = lore::storage::handle::LoreStore {
        handle_id: store_handle_id,
    };
    let lib = commit_linked_repository(store, Partition::from([0x7du8; 16])).await;
    (handle, store_handle_id, lib)
}

/// The swept add of the directory `vendor` and of the link `lib` below it, pinning `lib`, by entry
/// id from 1.
fn nested_link_batch(lib: &LinkedRepository) -> Vec<LoreRevisionTreeAddEntry> {
    vec![
        entry(1, (ROOT_NODE, 0), "vendor", LoreNodeType::Directory),
        LoreRevisionTreeAddEntry {
            mode: 0,
            address: Address {
                hash: lib.revision,
                context: Context::from(lib.repository),
            },
            ..entry(2, (INVALID_NODE, 0), "lib", LoreNodeType::Link)
        },
    ]
}

/// The checks of the add of [`nested_link_batch`] run to its end: before each of its two entries it
/// plans, at the end of the root's children, of which it holds none, before the link it checks,
/// before it checks the folder the link exposes, before its one level and the directory it adds,
/// before it waits for the moves permit, and before the link it adds.
const NESTED_LINK_CHECKS: usize = 2 + 1 + 1 + 1 + 2 + 1 + 1;

/// An add of a directory and a link below it makes the checks it is documented to, and stopped at
/// each of them reports each entry once, its own result or the cancel, the link cancelled wherever
/// the directory is, and the tree then holds exactly the entries reported added, the link with its
/// row.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_add_stopped_at_each_check_cancels_a_link_below_a_cancelled_directory() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let (handle, store_handle_id, lib) = nested_link_tree("check-sweep-nested-link-count").await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = add_with(handle, nested_link_batch(&lib), token, callback).await;
    end_sweep(&counting);
    assert_eq!(
        status,
        0,
        "the add run to its end: {:?}",
        take_recorded(&events)
    );
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(ADD_FILE.to_string(), NESTED_LINK_CHECKS)]),
        "the add checks where it is documented to"
    );
    release(handle, store_handle_id);

    for stop in 1..=NESTED_LINK_CHECKS {
        let (handle, store_handle_id, lib) =
            nested_link_tree(&format!("check-sweep-nested-link-stop-{stop}")).await;
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = add_with(handle, nested_link_batch(&lib), token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        let codes = add_codes(&events, 2, LoreErrorCode::Cancelled);
        let added: Vec<bool> = codes
            .iter()
            .map(|code| {
                assert!(
                    matches!(code, LoreErrorCode::None | LoreErrorCode::Cancelled),
                    "stopped at check {stop}: {codes:?}"
                );
                *code == LoreErrorCode::None
            })
            .collect();
        assert!(
            added[0] || !added[1],
            "a link below a cancelled directory is cancelled, stopped at check {stop}"
        );
        let root = listed_children(handle, ROOT_NODE).await;
        let children: Vec<String> = root
            .iter()
            .map(|child| child.name.as_str().to_string())
            .collect();
        assert_eq!(
            children,
            if added[0] {
                vec!["vendor".to_string()]
            } else {
                Vec::new()
            },
            "stopped at check {stop}"
        );
        let links: Vec<NodeID> = match root.first() {
            Some(vendor) => listed_children(handle, vendor.node_id)
                .await
                .iter()
                .map(|child| child.node_id)
                .collect(),
            None => Vec::new(),
        };
        let rows: Vec<_> = links
            .iter()
            .map(|&node| (lib.repository, node, lib.revision, BranchId::default(), 0))
            .collect();
        assert_eq!(
            links.len(),
            usize::from(added[1]),
            "stopped at check {stop}"
        );
        assert_eq!(
            link_rows(handle).await,
            rows,
            "the link is added with its row, or not at all, stopped at check {stop}"
        );
        release(handle, store_handle_id);
    }
    lore::cancel::destroy(token);
}

/// The name of the link [`read_tree`] adds under the root.
const LINK: &str = "lnk";

/// A tree as [`seeded_tree`] makes it, with a link [`LINK`] under the root to a revision of another
/// repository committed on its store, whose root holds `src` and `readme`. Answers the handle, the
/// store's handle id, the node of `base`, the node of `base`'s child `x`, and the node of the link.
async fn read_tree(label: &str) -> (LoreRevisionTree, u64, NodeID, NodeID, NodeID) {
    let (handle, store_handle_id, base) = seeded_tree(label).await;
    let store = LoreStore {
        handle_id: store_handle_id,
    };
    let linked = commit_linked_repository(store, Partition::from([0x7du8; 16])).await;
    let link = added(
        handle,
        vec![LoreRevisionTreeAddEntry {
            address: Address {
                hash: linked.revision,
                context: Context::from(linked.repository),
            },
            ..entry(1, (ROOT_NODE, 0), LINK, LoreNodeType::Link)
        }],
    )
    .await[0];
    let x = listed_children(handle, base)
        .await
        .iter()
        .find(|child| child.name.as_str() == BASE_CHILDREN[0])
        .expect("base holds x")
        .node_id;
    (handle, store_handle_id, base, x, link)
}

/// The globals of a call carrying `token`.
fn with_token(token: u32) -> LoreGlobalArgs {
    LoreGlobalArgs {
        cancel_token: token,
        ..LoreGlobalArgs::default()
    }
}

/// The events a read answers with: every event but log lines, `COMPLETE` and `END`. Takes the
/// events.
fn answer_of(events: &Recorded) -> Vec<LoreEvent> {
    take_recorded(events)
        .iter()
        .filter(|event| {
            !matches!(
                event,
                LoreEvent::Log(_) | LoreEvent::Complete(_) | LoreEvent::End(_)
            )
        })
        .cloned()
        .collect()
}

/// What `read` answers made with no token, which succeeds.
async fn answered<Call, Fut>(read: &Call) -> Vec<LoreEvent>
where
    Call: Fn(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    let (events, callback) = recording_callback();
    assert_eq!(read(0, callback).await, 0, "the call with no token");
    answer_of(&events)
}

/// Sweeps `read`, a call on a tree that changes nothing, made as `read(token, callback)`: it makes
/// `checks` checks, all in `file`, and stopped at each it completes once with the cancelled status
/// and events of which `stopped` asserts what holds at that check, counted from one. The same call
/// with no token then answers what it answers with no cancel.
async fn sweep_read<Call, Fut>(
    read: Call,
    file: &str,
    checks: usize,
    stopped: impl Fn(&Recorded, usize),
) where
    Call: Fn(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    let answer = answered(&read).await;
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = read(token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the call run to its end");
    assert_completed_once(&events, 0);
    assert!(
        answer_of(&events) == answer,
        "a call not stopped answers as with no token"
    );
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(file.to_string(), checks)]),
        "the call checks where it is documented to"
    );

    for stop in 1..=checks {
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = read(token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);
        stopped(&events, stop);
        assert!(
            answered(&read).await == answer,
            "the call after a stop at check {stop} answers as before"
        );
    }
    lore::cancel::destroy(token);
}

/// Makes `call`, as `call(token, callback)`, under a sweep that only counts, and asserts that it
/// makes no check and no cancellable wait and completes once with status `0`. Answers its events.
async fn made_without_a_check<Call, Fut>(call: Call) -> Vec<LoreEvent>
where
    Call: FnOnce(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32>,
{
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = call(token, callback).await;
    end_sweep(&counting);
    lore::cancel::destroy(token);
    assert_eq!(status, 0, "the call succeeds");
    assert_completed_once(&events, 0);
    assert!(
        counting.sites().is_empty(),
        "the call makes no check and no cancellable wait"
    );
    take_recorded(&events).to_vec()
}

/// The code of every terminal of `events` that `terminal` reads, in order. Takes the events.
fn terminal_codes(
    events: &Recorded,
    terminal: fn(&LoreEvent) -> Option<LoreErrorCode>,
) -> Vec<LoreErrorCode> {
    take_recorded(events).iter().filter_map(terminal).collect()
}

/// Asserts that `events` hold one terminal that `terminal` reads, reporting the cancel. Takes the
/// events.
fn assert_cancelled_terminal(events: &Recorded, terminal: fn(&LoreEvent) -> Option<LoreErrorCode>) {
    assert_eq!(
        terminal_codes(events, terminal),
        [LoreErrorCode::Cancelled],
        "the terminal reports the cancel"
    );
}

/// The site of the one wait for the handle in `file`, whose source is `source`.
fn handle_wait(file: &str, source: &str) -> (String, u32) {
    wait_site(file, source, "unless_cancelled(internal.access_shared())")
}

/// Holds `handle` alone, as a commit does, while `read`, a call on it that changes nothing made as
/// `read(token, callback)`, waits for it at the one wait for the handle in `file`, whose source is
/// `source`, and cancels the call there. The call completes once with the cancelled status and
/// events of which `stopped` asserts what holds, and once the hold ends the same call with no token
/// answers what it answered before.
async fn a_read_cancelled_while_its_handle_is_held<Call, Fut>(
    handle: LoreRevisionTree,
    read: Call,
    (file, source): (&str, &str),
    stopped: impl Fn(&Recorded),
) where
    Call: Fn(u32, LoreEventCallback) -> Fut,
    Fut: Future<Output = i32> + Send + 'static,
{
    let answer = answered(&read).await;
    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let internal = rt_handle::lookup(handle).expect("the handle resolves");
    let exclusive = internal.access_exclusive().await;
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(read(token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel_at(),
        handle_wait(file, source),
        "the call waits for the handle"
    );
    let status = within_ten_seconds(call).await;
    drop(exclusive);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    stopped(&events);
    assert!(
        answered(&read).await == answer,
        "the call made again answers as before"
    );
    lore::cancel::destroy(token);
}

/// The file the path resolution checks and waits in.
const RESOLVE_PATH_FILE: &str = "lore/src/revision_tree/resolve_path.rs";

/// The resolution of `moved/x` on `handle`, carrying `token`.
fn resolve_with(
    handle: LoreRevisionTree,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    resolve_path(
        with_token(token),
        LoreRevisionTreeResolvePathArgs {
            id: 3,
            handle,
            path: LoreString::from_str("moved/x"),
        },
        callback,
    )
}

/// The code `LORE_EVENT_REVISION_TREE_RESOLVE_PATH_COMPLETE` reports.
fn resolve_code(event: &LoreEvent) -> Option<LoreErrorCode> {
    match event {
        LoreEvent::RevisionTreeResolvePathComplete(data) => Some(data.error_code),
        _ => None,
    }
}

/// The path resolution checks once, right before it walks the path, and stopped there reports the
/// cancel on its terminal and `COMPLETE`, and resolves the same node made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_path_resolution_stopped_at_its_check_resolves_the_same_node_made_again() {
    let (handle, store_handle_id, _, _, _) = read_tree("check-sweep-resolve-path").await;
    sweep_read(
        |token, callback| resolve_with(handle, token, callback),
        RESOLVE_PATH_FILE,
        1,
        |events, _| assert_cancelled_terminal(events, resolve_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// A path resolution waiting for its handle, held alone as a commit holds it, stops at a cancel and
/// reports it on its terminal, and resolves the same node made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_path_resolution_cancelled_while_its_handle_is_held_exclusively_reports_the_cancel() {
    let (handle, store_handle_id, _, _, _) = read_tree("check-sweep-resolve-path-held").await;
    a_read_cancelled_while_its_handle_is_held(
        handle,
        |token, callback| resolve_with(handle, token, callback),
        (
            RESOLVE_PATH_FILE,
            include_str!("../../../src/revision_tree/resolve_path.rs"),
        ),
        |events| assert_cancelled_terminal(events, resolve_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// The resolution of the empty path answers the root from memory: it makes no check and no
/// cancellable wait, and resolves the root.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resolution_of_the_empty_path_makes_no_check() {
    let (handle, store_handle_id) =
        load_handle("check-sweep-resolve-empty", Partition::from(REPOSITORY)).await;
    let events = made_without_a_check(|token, callback| {
        resolve_path(
            with_token(token),
            LoreRevisionTreeResolvePathArgs {
                id: 3,
                handle,
                path: LoreString::from_str(""),
            },
            callback,
        )
    })
    .await;
    let resolved: Vec<(NodeID, LoreErrorCode)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeResolvePathComplete(data) => {
                Some((data.node_id, data.error_code))
            }
            _ => None,
        })
        .collect();
    assert_eq!(resolved, [(ROOT_NODE, LoreErrorCode::None)], "the root");
    release(handle, store_handle_id);
}

/// The file the node path checks and waits in.
const NODE_PATH_FILE: &str = "lore/src/revision_tree/node_path.rs";

/// The path of `node_id` on `handle`, carrying `token`.
fn node_path_with(
    handle: LoreRevisionTree,
    node_id: NodeID,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    node_path(
        with_token(token),
        LoreRevisionTreeNodePathArgs {
            id: 4,
            handle,
            node_id,
        },
        callback,
    )
}

/// The code `LORE_EVENT_REVISION_TREE_NODE_PATH` reports.
fn node_path_code(event: &LoreEvent) -> Option<LoreErrorCode> {
    match event {
        LoreEvent::RevisionTreeNodePath(data) => Some(data.error_code),
        _ => None,
    }
}

/// The node path checks once, right before it walks the node's parents, and stopped there reports
/// the cancel on its terminal and `COMPLETE`, and reports the same path made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_path_stopped_at_its_check_reports_the_same_path_made_again() {
    let (handle, store_handle_id, _, x, _) = read_tree("check-sweep-node-path").await;
    sweep_read(
        |token, callback| node_path_with(handle, x, token, callback),
        NODE_PATH_FILE,
        1,
        |events, _| assert_cancelled_terminal(events, node_path_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// A node path waiting for its handle, held alone as a commit holds it, stops at a cancel and
/// reports it on its terminal, and reports the same path made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_path_cancelled_while_its_handle_is_held_exclusively_reports_the_cancel() {
    let (handle, store_handle_id, _, x, _) = read_tree("check-sweep-node-path-held").await;
    a_read_cancelled_while_its_handle_is_held(
        handle,
        |token, callback| node_path_with(handle, x, token, callback),
        (
            NODE_PATH_FILE,
            include_str!("../../../src/revision_tree/node_path.rs"),
        ),
        |events| assert_cancelled_terminal(events, node_path_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// The file the node record checks and waits in.
const NODE_INFO_FILE: &str = "lore/src/revision_tree/node_info.rs";

/// The record of `node_id` on `handle`, carrying `token`.
fn node_info_with(
    handle: LoreRevisionTree,
    node_id: NodeID,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    node_info(
        with_token(token),
        LoreRevisionTreeNodeInfoArgs {
            id: 5,
            handle,
            node_id,
        },
        callback,
    )
}

/// The code `LORE_EVENT_REVISION_TREE_NODE_INFO` reports.
fn node_info_code(event: &LoreEvent) -> Option<LoreErrorCode> {
    match event {
        LoreEvent::RevisionTreeNodeInfo(data) => Some(data.error_code),
        _ => None,
    }
}

/// The node record checks once, right before it reads the node, and stopped there reports the
/// cancel on its terminal and `COMPLETE`, and reports the same record made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_record_stopped_at_its_check_reports_the_same_record_made_again() {
    let (handle, store_handle_id, _, x, _) = read_tree("check-sweep-node-info").await;
    sweep_read(
        |token, callback| node_info_with(handle, x, token, callback),
        NODE_INFO_FILE,
        1,
        |events, _| assert_cancelled_terminal(events, node_info_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// A node record waiting for its handle, held alone as a commit holds it, stops at a cancel and
/// reports it on its terminal, and reports the same record made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_record_cancelled_while_its_handle_is_held_exclusively_reports_the_cancel() {
    let (handle, store_handle_id, _, x, _) = read_tree("check-sweep-node-info-held").await;
    a_read_cancelled_while_its_handle_is_held(
        handle,
        |token, callback| node_info_with(handle, x, token, callback),
        (
            NODE_INFO_FILE,
            include_str!("../../../src/revision_tree/node_info.rs"),
        ),
        |events| assert_cancelled_terminal(events, node_info_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// The file the revision record checks and waits in.
const INFO_FILE: &str = "lore/src/revision_tree/info.rs";

/// The record of the revision `handle` is on, carrying `token`.
fn info_with(
    handle: LoreRevisionTree,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    info(
        with_token(token),
        LoreRevisionTreeInfoArgs { id: 6, handle },
        callback,
    )
}

/// The code `LORE_EVENT_REVISION_TREE_INFO` reports.
fn info_code(event: &LoreEvent) -> Option<LoreErrorCode> {
    match event {
        LoreEvent::RevisionTreeInfo(data) => Some(data.error_code),
        _ => None,
    }
}

/// The revision record of a revision with metadata checks once, right before it reads the
/// metadata, and stopped there reports the cancel on its terminal and `COMPLETE`, and reports the
/// same record made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revision_record_stopped_at_its_check_reports_the_same_record_made_again() {
    let (handle, store_handle_id, _, _, _) = read_tree("check-sweep-info").await;
    sweep_read(
        |token, callback| info_with(handle, token, callback),
        INFO_FILE,
        1,
        |events, _| assert_cancelled_terminal(events, info_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// A revision record waiting for its handle, held alone as a commit holds it, stops at a cancel and
/// reports it on its terminal, and reports the same record made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revision_record_cancelled_while_its_handle_is_held_exclusively_reports_the_cancel() {
    let (handle, store_handle_id, _, _, _) = read_tree("check-sweep-info-held").await;
    a_read_cancelled_while_its_handle_is_held(
        handle,
        |token, callback| info_with(handle, token, callback),
        (
            INFO_FILE,
            include_str!("../../../src/revision_tree/info.rs"),
        ),
        |events| assert_cancelled_terminal(events, info_code),
    )
    .await;
    release(handle, store_handle_id);
}

/// The revision record of a revision without metadata makes no check and no cancellable wait, and
/// reports no metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revision_record_without_metadata_makes_no_check() {
    let (handle, store_handle_id) =
        load_handle("check-sweep-info-no-metadata", Partition::from(REPOSITORY)).await;
    assert!(
        handle_state(handle).0.metadata_hash().is_zero(),
        "the revision has no metadata"
    );
    let events = made_without_a_check(|token, callback| info_with(handle, token, callback)).await;
    let records: Vec<(i64, String, u32, LoreErrorCode)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeInfo(data) => Some((
                data.creation_timestamp,
                data.author_identity.as_str().to_string(),
                data.metadata_key_count,
                data.error_code,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        records,
        [(0, String::new(), 0, LoreErrorCode::None)],
        "the record carries no metadata"
    );
    release(handle, store_handle_id);
}

/// The file the metadata get checks and waits in.
const METADATA_GET_FILE: &str = "lore/src/revision_tree/metadata_get.rs";

/// The metadata get on `handle` of the branch the revision the tree is on was committed to, which
/// only that revision holds, and of a key no revision holds, falling back to that revision,
/// carrying `token`.
fn get_with(
    handle: LoreRevisionTree,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    metadata_get(
        with_token(token),
        LoreRevisionTreeMetadataGetArgs {
            batch_id: BATCH_ID,
            handle,
            include_revision: 1,
            entries: LoreArray::from_vec(vec![
                LoreRevisionTreeMetadataGetEntry {
                    entry_id: 1,
                    key: LoreString::from_str(lore_revision::metadata::BRANCH),
                },
                LoreRevisionTreeMetadataGetEntry {
                    entry_id: 2,
                    key: LoreString::from_str("absent"),
                },
            ]),
        },
        callback,
    )
}

/// Asserts that every entry of a metadata get of [`get_with`] reported the cancel once, then the
/// batch terminal reporting the cancel, then `COMPLETE`. Takes the events.
fn assert_every_get_cancelled(events: &Recorded) {
    assert_eq!(
        codes_of(events, 2, LoreErrorCode::Cancelled, |event| match event {
            LoreEvent::RevisionTreeMetadataGetComplete(data) => {
                Some((data.entry_id, data.error_code))
            }
            _ => None,
        }),
        [LoreErrorCode::Cancelled, LoreErrorCode::Cancelled],
        "every entry is reported cancelled"
    );
}

/// A metadata get falling back to the revision the tree is on checks once, right before it reads
/// the revision's metadata, and stopped there reports every entry cancelled, then the batch
/// terminal and `COMPLETE` with the cancelled status, and reads the same value made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metadata_get_stopped_at_its_check_reads_the_same_values_made_again() {
    let (handle, store_handle_id, _, _, _) = read_tree("check-sweep-metadata-get").await;
    let (events, callback) = recording_callback();
    assert_eq!(get_with(handle, 0, callback).await, 0, "the get");
    assert!(
        take_recorded(&events).iter().any(|event| matches!(
            event,
            LoreEvent::RevisionTreeMetadataGetComplete(data)
                if data.entry_id == 1 && data.error_code == LoreErrorCode::None
        )),
        "the get reads the branch from the revision"
    );
    sweep_read(
        |token, callback| get_with(handle, token, callback),
        METADATA_GET_FILE,
        1,
        |events, _| assert_every_get_cancelled(events),
    )
    .await;
    release(handle, store_handle_id);
}

/// A metadata get falling back to the revision the tree is on, waiting for its handle, held alone
/// as a commit holds it, stops at a cancel and reports every entry cancelled, and reads the same
/// values made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metadata_get_cancelled_while_its_handle_is_held_exclusively_reports_every_entry_cancelled()
 {
    let (handle, store_handle_id, _, _, _) = read_tree("check-sweep-metadata-get-held").await;
    a_read_cancelled_while_its_handle_is_held(
        handle,
        |token, callback| get_with(handle, token, callback),
        (
            METADATA_GET_FILE,
            include_str!("../../../src/revision_tree/metadata_get.rs"),
        ),
        assert_every_get_cancelled,
    )
    .await;
    release(handle, store_handle_id);
}

/// The metadata get on `handle` of [`KEY`] and of the branch the revision the tree is on was
/// committed to, without `include_revision`, carrying `token`.
fn get_pending_with(
    handle: LoreRevisionTree,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    metadata_get(
        with_token(token),
        LoreRevisionTreeMetadataGetArgs {
            batch_id: BATCH_ID,
            handle,
            include_revision: 0,
            entries: LoreArray::from_vec(vec![
                LoreRevisionTreeMetadataGetEntry {
                    entry_id: 1,
                    key: LoreString::from_str(KEY),
                },
                LoreRevisionTreeMetadataGetEntry {
                    entry_id: 2,
                    key: LoreString::from_str(lore_revision::metadata::BRANCH),
                },
            ]),
        },
        callback,
    )
}

/// A metadata get without `include_revision` makes no check and no cancellable wait: counted, and
/// swept to stop at its first check, it completes with status `0` and reads [`KEY`] as set on the
/// handle, and not the branch, which only the revision holds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_metadata_get_without_the_revision_makes_no_check_and_reads_the_handles_values() {
    let (handle, store_handle_id, _, _, _) = read_tree("check-sweep-metadata-get-pending").await;
    assert_eq!(set_key(handle, 0, None).await, 0, "the set");
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    for stop in [0, 1] {
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = get_pending_with(handle, token, callback).await;
        end_sweep(&sweep);
        assert_eq!(status, 0, "the get swept to stop at check {stop}");
        assert_completed_once(&events, 0);
        assert!(sweep.sites().is_empty(), "the get checks nowhere");
        assert!(sweep.stopped_at().is_none(), "the get is not stopped");
        let values: Vec<(u64, LoreMetadata, LoreErrorCode)> = take_recorded(&events)
            .iter()
            .filter_map(|event| match event {
                LoreEvent::RevisionTreeMetadataGetComplete(data) => {
                    Some((data.entry_id, data.value.clone(), data.error_code))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            values,
            [(1, LoreMetadata::Numeric(1), LoreErrorCode::None)],
            "the get reads the handle's value alone"
        );
    }
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The file the listing checks and waits in.
const LIST_CHILDREN_FILE: &str = "lore/src/revision_tree/list_children.rs";

/// The listing of the children of `parent` on `handle`, carrying `token`.
fn list_with(
    handle: LoreRevisionTree,
    parent: NodeID,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    list_children(
        with_token(token),
        LoreRevisionTreeListChildrenArgs {
            id: 8,
            handle,
            parent_node_id: parent,
        },
        callback,
    )
}

/// The code `LORE_EVENT_REVISION_TREE_LIST_CHILDREN_BEGIN` reports.
fn begin_code(event: &LoreEvent) -> Option<LoreErrorCode> {
    match event {
        LoreEvent::RevisionTreeListChildrenBegin(data) => Some(data.error_code),
        _ => None,
    }
}

/// The children of the root of the revision [`LINK`] points to: `src` and `readme`.
const LINKED_CHILDREN: usize = 2;

/// The checks of the listing through [`LINK`] before its header: before it reads the link's node,
/// before it reads the linked revision, before it reads that revision's root node, and before it
/// starts the listing.
const LIST_CHECKS_BEFORE_HEADER: usize = 4;

/// The checks of the listing through [`LINK`]: those before its header, and before each child and
/// once it finds none left.
const LIST_CHECKS: usize = LIST_CHECKS_BEFORE_HEADER + LINKED_CHILDREN + 1;

/// The listing through a link checks before it reads the link's node, the linked revision and that
/// revision's root node, before it starts the listing and before each next child. Stopped before
/// the header, it reports the cancel on it and lists nothing; stopped after it, it reports the
/// children before the stop and no more, with the cancelled status on `COMPLETE`. The same listing
/// made again lists the same children.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listing_stopped_at_each_check_lists_the_same_children_made_again() {
    let (handle, store_handle_id, _, _, link) = read_tree("check-sweep-list-children").await;
    sweep_read(
        |token, callback| list_with(handle, link, token, callback),
        LIST_CHILDREN_FILE,
        LIST_CHECKS,
        |events, stop| {
            let events = take_recorded(events);
            let begins: Vec<LoreErrorCode> = events.iter().filter_map(begin_code).collect();
            let children = events
                .iter()
                .filter(|event| matches!(event, LoreEvent::RevisionTreeChild(_)))
                .count();
            if stop <= LIST_CHECKS_BEFORE_HEADER {
                assert_eq!(
                    begins,
                    [LoreErrorCode::Cancelled],
                    "stopped at check {stop}"
                );
                assert_eq!(children, 0, "stopped at check {stop}");
            } else {
                assert_eq!(begins, [LoreErrorCode::None], "stopped at check {stop}");
                assert_eq!(
                    children,
                    stop - LIST_CHECKS_BEFORE_HEADER - 1,
                    "stopped at check {stop}"
                );
            }
        },
    )
    .await;
    assert_eq!(
        listed_children(handle, link).await.len(),
        LINKED_CHILDREN,
        "the listing lists the linked revision's root"
    );
    release(handle, store_handle_id);
}

/// A listing waiting for its handle, held alone as a commit holds it, stops at a cancel and reports
/// it on its header, and lists the same children made again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_listing_cancelled_while_its_handle_is_held_exclusively_reports_the_cancel() {
    let (handle, store_handle_id, base, _, _) = read_tree("check-sweep-list-children-held").await;
    a_read_cancelled_while_its_handle_is_held(
        handle,
        |token, callback| list_with(handle, base, token, callback),
        (
            LIST_CHILDREN_FILE,
            include_str!("../../../src/revision_tree/list_children.rs"),
        ),
        |events| {
            let events = take_recorded(events);
            assert_eq!(
                events.iter().filter_map(begin_code).collect::<Vec<_>>(),
                [LoreErrorCode::Cancelled]
            );
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, LoreEvent::RevisionTreeChild(_))),
                "the listing lists nothing"
            );
        },
    )
    .await;
    release(handle, store_handle_id);
}

/// The load of `revision` on `store`, carrying `token`.
fn load_with(
    store: LoreStore,
    revision: Hash,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> + use<> {
    load(
        with_token(token),
        LoreRevisionTreeLoadArgs {
            store,
            repository: Partition::from(REPOSITORY),
            revision_hash: revision,
        },
        callback,
    )
}

/// The load of a revision checks once, right before it loads it, and stopped there completes with
/// the cancelled status, reports no handle and registers none, and the same load made again loads
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_load_stopped_at_its_check_registers_no_handle() {
    let (handle, store_handle_id, _) = seeded_tree("check-sweep-load").await;
    let store = LoreStore {
        handle_id: store_handle_id,
    };
    let revision = handle_state(handle).0.revision();
    assert!(!revision.is_zero(), "the tree is on a revision");
    let trees = trees_on(store);
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");

    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = load_with(store, revision, token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the load run to its end");
    assert_completed_once(&events, 0);
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([("lore/src/revision_tree/load.rs".to_string(), 1)]),
        "the load checks where it is documented to"
    );
    let loaded = loaded_handle_id(&take_recorded(&events)).expect("the load reports its handle");
    rt_handle::unregister(LoreRevisionTree { handle_id: loaded });

    let sweep = start_sweep(&within, 1);
    let (events, callback) = recording_callback();
    let status = load_with(store, revision, token, callback).await;
    end_sweep(&sweep);
    assert!(sweep.stopped_at().is_some(), "stopped at the check");
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert!(
        loaded_handle_id(&take_recorded(&events)).is_none(),
        "the stopped load reports no handle"
    );
    assert_eq!(
        trees_on(store),
        trees,
        "the stopped load registers no handle"
    );

    let again = load_tree_at(store, Partition::from(REPOSITORY), revision).await;
    assert_eq!(trees_on(store), trees + 1, "the load made again registers");
    rt_handle::unregister(again);
    lore::cancel::destroy(token);
    release(handle, store_handle_id);
}

/// The load of the zero revision makes no check and no cancellable wait on a storage handle without
/// a remote, and loads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_load_of_the_zero_revision_makes_no_check() {
    let (handle, store_handle_id) =
        load_handle("check-sweep-load-zero", Partition::from(REPOSITORY)).await;
    let store = LoreStore {
        handle_id: store_handle_id,
    };
    let events =
        made_without_a_check(|token, callback| load_with(store, Hash::default(), token, callback))
            .await;
    let loaded = loaded_handle_id(&events).expect("the load reports its handle");
    assert_eq!(trees_on(store), 2, "the load registers its handle");
    rt_handle::unregister(LoreRevisionTree { handle_id: loaded });
    release(handle, store_handle_id);
}

/// A load waiting for the connection to the remote of its storage handle stops at a cancel,
/// reports no handle and registers none, and the same load made again once the remote answers
/// loads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_load_cancelled_while_it_waits_for_its_connection_registers_no_handle() {
    let root = lore_base::test_util::TempDir::new("lore-check-sweep-load-connect-");
    crate::call::new_local_repository(root.path()).await;
    let protocol = Arc::new(HeldProtocol::holding_environment());
    let scheme = register_scheme(protocol.clone());
    let store =
        super::storage::open_handle_on_remote(root.path(), &format!("{scheme}://remote.invalid"))
            .await;

    let token = lore::cancel::create();
    let queued = Queued::sweep(token);
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(load_with(store, Hash::default(), token, callback));
    queued.waiting().await;
    assert_eq!(
        queued.cancel(),
        "lore/src/revision_tree/handle.rs",
        "the load waits for its connection"
    );
    let status = within_ten_seconds(call).await;
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert!(
        loaded_handle_id(&take_recorded(&events)).is_none(),
        "the cancelled load reports no handle"
    );
    assert_eq!(trees_on(store), 0, "the cancelled load registers no handle");

    protocol.release();
    let loaded = load_tree(store, Partition::from(REPOSITORY)).await;
    assert_eq!(trees_on(store), 1, "the load made again registers");
    lore::cancel::destroy(token);
    release(loaded, store.handle_id);
}

/// The file the link update checks and waits in.
const MODIFY_SOURCE: &str = include_str!("../../../src/revision_tree/modify.rs");

/// How many entries the swept link update has: the link `a` of the first repository of
/// [`pin_tree`], whose mount `b` moves with it, and the link `t` of the second.
const PIN_ENTRIES: usize = 2;

/// How many linked repositories the entries of the swept link update reach.
const PIN_REPOSITORIES: usize = 2;

/// The checks of the swept link update run to its end: before each entry it plans, before each link
/// entry it checks, before it reads the revision each repository moves to, before each mount of
/// them, three, before it moves the pins, and before each repository whose pin it moves.
const PIN_CHECKS: usize = PIN_ENTRIES + PIN_ENTRIES + PIN_REPOSITORIES + 3 + 1 + PIN_REPOSITORIES;

/// The check or wait of the swept link update at which it waits for the moves permit: counted after
/// every check before it.
const PIN_PERMIT_WAIT: usize = PIN_CHECKS - PIN_REPOSITORIES + 1;

/// The check of the swept link update it makes before it joins its handle to move the pins:
/// counted after every check before it.
const PIN_JOIN_CHECK: usize = PIN_CHECKS - PIN_REPOSITORIES;

/// A tree the swept link update moves the pins of, as [`pin_tree`] builds it.
struct PinTree {
    handle: LoreRevisionTree,
    store_handle_id: u64,
    /// The two repositories the tree links, each at its first revision.
    linked: [LinkedRepository; 2],
    /// Each repository's second revision, holding `docs` and `src`, and the node id of `src` there.
    second: [(Hash, NodeID); 2],
    /// The mounts: `a` and `b` of the first repository, `a` exposing `src`, and `t` of the second.
    mounts: [NodeID; 3],
}

/// A tree loaded on a new store named `label`, committed with the links `a`, exposing the folder
/// `src` of the first repository, `b`, exposing the whole of it, and `t`, exposing the whole of the
/// second, and loaded again at that revision, so the links are links of the loaded revision.
async fn pin_tree(label: &str) -> PinTree {
    let (handle, store_handle_id) = load_handle(label, Partition::from(REPOSITORY)).await;
    let store = LoreStore {
        handle_id: store_handle_id,
    };
    let lib = commit_linked_repository(store, Partition::from([0x7du8; 16])).await;
    let tools = commit_linked_repository(store, Partition::from([0x7eu8; 16])).await;
    let mut second = [(Hash::default(), ROOT_NODE); 2];
    for (slot, repository) in second.iter_mut().zip([lib.repository, tools.repository]) {
        let (revision, folders) = commit_linked_folders(store, repository, &["docs", "src"]).await;
        *slot = (revision, folders[1]);
    }
    let branch = (BranchId::from(LINK_BRANCH), 0);
    let a = link_add_one(
        handle,
        link_add_entry(1, ROOT_NODE, "a", &lib, (branch.0, branch.1, lib.src)),
    )
    .await;
    let b = link_add_one(
        handle,
        link_add_entry(2, ROOT_NODE, "b", &lib, (branch.0, branch.1, ROOT_NODE)),
    )
    .await;
    let t = link_add_one(
        handle,
        link_add_entry(3, ROOT_NODE, "t", &tools, (branch.0, branch.1, ROOT_NODE)),
    )
    .await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    let revision = run_commit(handle, 1).await;
    rt_handle::unregister(handle);
    PinTree {
        handle: load_tree_at(store, Partition::from(REPOSITORY), revision).await,
        store_handle_id,
        linked: [lib, tools],
        second,
        mounts: [a, b, t],
    }
}

/// The stored branch and flags every swept link update sets: no branch, and the link flag.
fn pin_stored() -> (Context, u32) {
    (Context::default(), LinkFlags::DisableAutoFollow.bits())
}

/// The entries of the swept link update, by entry id from 1, on the tree `tree`, that `keep` keeps:
/// `a` moving the first repository to its second revision and `t` the second.
fn pin_batch(tree: &PinTree, keep: &[bool]) -> Vec<LoreRevisionTreeLinkUpdateEntry> {
    let (branch, flags) = pin_stored();
    [(1, tree.mounts[0], 0), (2, tree.mounts[2], 1)]
        .into_iter()
        .zip(keep)
        .filter(|(_, keep)| **keep)
        .map(
            |((entry_id, node_id, repository), _)| LoreRevisionTreeLinkUpdateEntry {
                entry_id,
                node_id,
                revision: tree.second[repository].0,
                branch,
                flags,
            },
        )
        .collect()
}

/// The link update of `entries` to `handle`, carrying `token`.
fn link_update_with(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeLinkUpdateEntry>,
    token: u32,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    link_update(
        LoreGlobalArgs {
            cancel_token: token,
            ..LoreGlobalArgs::default()
        },
        LoreRevisionTreeLinkUpdateArgs {
            batch_id: BATCH_ID,
            handle,
            entries: LoreArray::from_vec(entries),
        },
        callback,
    )
}

/// The pins the tree of `handle` holds: each row of its link list, as [`link_rows`] reads it, and
/// the revision and exposed folder of each link node a row names, in list order.
type Pins = Vec<((Partition, NodeID, Hash, Context, u32), (Hash, NodeID))>;

/// The [`Pins`] of the tree of `handle`.
async fn pins_of(handle: LoreRevisionTree) -> Pins {
    let mut pins = Vec::new();
    for row in link_rows(handle).await {
        let node = stored_node(handle, row.1).await;
        pins.push((row, (node.address.hash, node.child)));
    }
    pins
}

/// The [`Pins`] of a tree of [`pin_tree`] once the swept link update moved the pins of the
/// repositories `moved` says, first and second.
fn expected_pins(tree: &PinTree, moved: [bool; 2]) -> Pins {
    let [lib, tools] = &tree.linked;
    let [a, b, t] = tree.mounts;
    let mounts = [
        (lib, a, 0, lib.src, tree.second[0].1),
        (lib, b, 0, ROOT_NODE, ROOT_NODE),
        (tools, t, 1, ROOT_NODE, ROOT_NODE),
    ];
    mounts
        .into_iter()
        .map(|(linked, node, repository, first_child, second_child)| {
            if moved[repository] {
                let (branch, flags) = pin_stored();
                let revision = tree.second[repository].0;
                (
                    (linked.repository, node, revision, branch, flags),
                    (revision, second_child),
                )
            } else {
                (
                    (
                        linked.repository,
                        node,
                        linked.revision,
                        Context::from(LINK_BRANCH),
                        0,
                    ),
                    (linked.revision, first_child),
                )
            }
        })
        .collect()
}

/// The link update makes the checks it is documented to, and stopped at each of them reports each
/// entry once, its own result or the cancel, then the batch terminal and `COMPLETE` with the
/// cancelled status. The tree then holds exactly the pins reported moved, each on every mount of
/// its repository with its row, and a link update of the entries reported cancelled and a commit on
/// the handle succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_update_stopped_at_each_check_holds_exactly_the_pins_it_reports_moved() {
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let every = [true; PIN_ENTRIES];

    let tree = pin_tree("check-sweep-link-update-count").await;
    let counting = start_sweep(&within, 0);
    let (events, callback) = recording_callback();
    let status = link_update_with(tree.handle, pin_batch(&tree, &every), token, callback).await;
    end_sweep(&counting);
    assert_eq!(status, 0, "the link update run to its end");
    assert_completed_once(&events, 0);
    assert_eq!(
        modify_codes(&events, PIN_ENTRIES, LoreErrorCode::None),
        [LoreErrorCode::None; PIN_ENTRIES]
    );
    assert_eq!(pins_of(tree.handle).await, expected_pins(&tree, [true; 2]));
    assert_eq!(
        by_file(&counting.sites()),
        BTreeMap::from([(MODIFY_FILE.to_string(), PIN_CHECKS)]),
        "the link update checks where it is documented to"
    );
    release(tree.handle, tree.store_handle_id);

    for stop in 1..=PIN_CHECKS {
        let tree = pin_tree(&format!("check-sweep-link-update-stop-{stop}")).await;
        let sweep = start_sweep(&within, stop);
        let (events, callback) = recording_callback();
        let status = link_update_with(tree.handle, pin_batch(&tree, &every), token, callback).await;
        end_sweep(&sweep);
        assert!(sweep.stopped_at().is_some(), "stopped at check {stop}");
        assert_eq!(status, Cancelled.ffi_code(), "stopped at check {stop}");
        assert_completed_once(&events, status);
        let codes = modify_codes(&events, PIN_ENTRIES, LoreErrorCode::Cancelled);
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
        if stop <= PIN_JOIN_CHECK {
            assert_eq!(
                codes,
                [LoreErrorCode::Cancelled; PIN_ENTRIES],
                "stopped in its checks, the link update moves nothing, stopped at check {stop}"
            );
        }
        let moved = [
            codes[0] == LoreErrorCode::None,
            codes[1] == LoreErrorCode::None,
        ];
        assert_eq!(
            pins_of(tree.handle).await,
            expected_pins(&tree, moved),
            "the tree holds exactly the pins reported moved, stopped at check {stop}"
        );

        let rest: Vec<bool> = moved.iter().map(|moved| !moved).collect();
        let (events, callback) = recording_callback();
        assert_eq!(
            link_update_with(tree.handle, pin_batch(&tree, &rest), 0, callback).await,
            0,
            "a link update of the cancelled entries succeeds, stopped at check {stop}: {:?}",
            take_recorded(&events)
        );
        assert_eq!(
            pins_of(tree.handle).await,
            expected_pins(&tree, [true; 2]),
            "stopped at check {stop}"
        );
        run_commit(tree.handle, 2).await;
        release(tree.handle, tree.store_handle_id);
    }
    lore::cancel::destroy(token);
}

/// A link update waiting for the tree's moves permit, which a delete or a move holds for its batch,
/// stops at a cancel, reports every entry cancelled and moves no pin, and the link update made again
/// once the permit is given back moves every pin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_update_cancelled_while_another_call_holds_the_moves_permit_moves_no_pin() {
    let tree = pin_tree("check-sweep-link-update-permit").await;
    let every = [true; PIN_ENTRIES];
    let (state, _) = handle_state(tree.handle);
    let permit = state.moves_permit().await.expect("the moves permit");
    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, PIN_PERMIT_WAIT);
    let (events, callback) = recording_callback();
    let call = lore_base::lore_spawn!(link_update_with(
        tree.handle,
        pin_batch(&tree, &every),
        token,
        callback
    ));
    queued.waiting().await;
    assert_eq!(
        queued.cancel_at(),
        wait_site(
            MODIFY_FILE,
            MODIFY_SOURCE,
            "unless_cancelled(state.moves_permit())"
        ),
        "the link update waits for the moves permit"
    );
    let status = within_ten_seconds(call).await;
    drop(permit);
    assert_eq!(status, Cancelled.ffi_code());
    assert_completed_once(&events, status);
    assert_eq!(
        modify_codes(&events, PIN_ENTRIES, LoreErrorCode::Cancelled),
        [LoreErrorCode::Cancelled; PIN_ENTRIES],
        "every entry is reported cancelled"
    );
    assert_eq!(
        pins_of(tree.handle).await,
        expected_pins(&tree, [false; 2]),
        "the link update moves nothing"
    );

    let (events, callback) = recording_callback();
    assert_eq!(
        link_update_with(tree.handle, pin_batch(&tree, &every), 0, callback).await,
        0,
        "got {:?}",
        take_recorded(&events)
    );
    assert_eq!(pins_of(tree.handle).await, expected_pins(&tree, [true; 2]));
    run_commit(tree.handle, 2).await;
    lore::cancel::destroy(token);
    release(tree.handle, tree.store_handle_id);
}

/// A link update dropped while it waits for the tree's moves permit still moves every pin, each
/// with its rows, once the permit is given back: its pins move in a task the call waits for, which
/// a dropped call leaves running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_update_dropped_while_it_waits_for_the_moves_permit_still_moves_its_pins() {
    let tree = pin_tree("check-sweep-link-update-dropped").await;
    let every = [true; PIN_ENTRIES];
    let (state, _) = handle_state(tree.handle);
    let permit = state.moves_permit().await.expect("the moves permit");
    let token = lore::cancel::create();
    let queued = Queued::sweep_from(token, PIN_PERMIT_WAIT);
    let call = lore_base::lore_spawn!(link_update_with(
        tree.handle,
        pin_batch(&tree, &every),
        token,
        None
    ));
    queued.waiting().await;
    end_sweep(&queued.sweep);

    call.abort();
    assert!(
        call.await.is_err_and(|error| error.is_cancelled()),
        "the call is dropped"
    );
    drop(permit);

    let expected = expected_pins(&tree, [true; 2]);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while pins_of(tree.handle).await != expected {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the dropped call moves every pin, each with its rows");
    run_commit(tree.handle, 2).await;
    lore::cancel::destroy(token);
    release(tree.handle, tree.store_handle_id);
}

/// A link update whose handle a close marks invalid once the entries are checked, before the pins
/// move, fails each entry with `INTERNAL` and moves no pin, and the handle made valid again then
/// moves them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_update_whose_handle_closes_before_it_moves_its_pins_fails_each_entry() {
    let tree = pin_tree("check-sweep-link-update-closed").await;
    let every = [true; PIN_ENTRIES];
    let internal = rt_handle::lookup(tree.handle).expect("the handle resolves");
    let token = lore::cancel::create();
    let within = lore::cancel::find(token).expect("the token exists");
    let closing = internal.clone();
    let sweep = start_sweep_with(&within, PIN_JOIN_CHECK, move |_| {
        closing.invalid.store(true, Ordering::SeqCst);
    });
    let (events, callback) = recording_callback();
    let status = link_update_with(tree.handle, pin_batch(&tree, &every), token, callback).await;
    end_sweep(&sweep);
    internal.invalid.store(false, Ordering::SeqCst);
    assert!(
        sweep.stopped_at().is_some(),
        "the link update reaches the check"
    );
    assert_eq!(status, Internal::FFI_CODE);
    assert_completed_once(&events, status);
    assert_eq!(
        modify_codes(&events, PIN_ENTRIES, LoreErrorCode::Internal),
        [LoreErrorCode::Internal; PIN_ENTRIES],
        "every entry fails"
    );
    assert_eq!(
        pins_of(tree.handle).await,
        expected_pins(&tree, [false; 2]),
        "the link update moves nothing"
    );

    let (events, callback) = recording_callback();
    assert_eq!(
        link_update_with(tree.handle, pin_batch(&tree, &every), 0, callback).await,
        0,
        "got {:?}",
        take_recorded(&events)
    );
    assert_eq!(pins_of(tree.handle).await, expected_pins(&tree, [true; 2]));
    lore::cancel::destroy(token);
    release(tree.handle, tree.store_handle_id);
}
