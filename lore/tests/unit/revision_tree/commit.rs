// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering as AtomicOrdering;

use lore::interface::LoreGlobalArgs;
use lore::revision_graph::locations::local_read_context;
use lore::revision_graph::locations::local_write_context;
use lore::revision_tree::add::LoreRevisionTreeAddArgs;
use lore::revision_tree::add::LoreRevisionTreeAddEntry;
use lore::revision_tree::add::add;
use lore::revision_tree::commit::*;
use lore::revision_tree::delete::LoreRevisionTreeDeleteArgs;
use lore::revision_tree::delete::LoreRevisionTreeDeleteEntry;
use lore::revision_tree::delete::delete;
use lore::revision_tree::handle as rt_handle;
use lore::revision_tree::handle::LoreRevisionTree;
use lore::revision_tree::list_children::LoreRevisionTreeListChildrenArgs;
use lore::revision_tree::list_children::list_children;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetArgs;
use lore::revision_tree::metadata_set::LoreRevisionTreeMetadataSetEntry;
use lore::revision_tree::metadata_set::metadata_set;
use lore::revision_tree::modify::LoreRevisionTreeModifyArgs;
use lore::revision_tree::modify::LoreRevisionTreeModifyEntry;
use lore::revision_tree::modify::modify;
use lore::storage::handle as storage_handle;
use lore::storage::handle::LoreStore;
use lore::storage::store::in_memory_for_tests;
use lore_base::error::BranchNotFound;
use lore_base::error::InvalidArguments;
use lore_base::error::NotAuthorized;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_base::types::TypedBytes as _;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::change;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreMetadata;
use lore_revision::interface::LoreNodeStagedAction;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::metadata::MESSAGE;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeDelta;
use lore_revision::node::NodeFileMetadata;
use lore_revision::node::NodeFileMetadataBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::node::node_to_file_metadata;
use lore_revision::state::Ext;
use lore_revision::state::Mark;
use lore_revision::state::State;
use lore_storage::StoreError;
use lore_storage::hash::hash_string;
use lore_storage::test_util::StoreCall;
use lore_transport::test_util::MemoryPeer;

use crate::call::test_support::Recorded;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;
use crate::revision_graph::support::NamingRevision;
use crate::revision_graph::support::QueryAnswer;
use crate::revision_graph::support::create;
use crate::revision_graph::support::handle_failing;
use crate::revision_graph::support::handle_failing_with;
use crate::revision_graph::support::in_setup_context;
use crate::revision_graph::support::latest_in;
use crate::revision_graph::support::store_with_remote_storage;
use crate::revision_tree::support::add_outcome;
use crate::revision_tree::support::load_handle;
use crate::revision_tree::support::load_tree;
use crate::revision_tree::support::load_tree_at;
use crate::revision_tree::support::move_into;
use crate::revision_tree::support::release;
use crate::revision_tree::support::set_branch;

/// The revision, parents, branch and number of every `RevisionCommitRevision` event in `events`.
fn commit_revisions(events: &[LoreEvent]) -> Vec<(Hash, [Hash; 2], BranchId, u64)> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionCommitRevision(data) => Some((
                data.revision,
                [data.parent, data.parent_other],
                data.branch,
                data.revision_number,
            )),
            _ => None,
        })
        .collect()
}

fn handle_state(handle: LoreRevisionTree) -> Arc<State> {
    rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered")
        .state_for_tests()
}

fn pending_metadata_keys(handle: LoreRevisionTree) -> usize {
    let entry = rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered");
    let pending = entry.pending_metadata.read();
    let mut count = 0usize;
    pending.walk(|_, _, _| count += 1);
    count
}

fn is_poisoned(handle: LoreRevisionTree) -> bool {
    rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered")
        .invalid
        .load(AtomicOrdering::Acquire)
}

/// Add one file under the root, returning its node id. `content_hash` of zero
/// produces the node `rehash_directory` refuses, which is the reachable post-freeze
/// failure.
async fn add_file(
    handle: LoreRevisionTree,
    entry_id: u64,
    name: &str,
    content_hash: u64,
) -> NodeID {
    add_file_holding(
        handle,
        entry_id,
        name,
        Address {
            hash: Hash::from_u64(content_hash),
            context: Context::from(uuid::Uuid::now_v7()),
        },
    )
    .await
}

/// [`add_file`], the file holding `address`, its content and its file ID.
async fn add_file_holding(
    handle: LoreRevisionTree,
    entry_id: u64,
    name: &str,
    address: Address,
) -> NodeID {
    let (sink, callback) = recording_callback();
    let status = add(
        LoreGlobalArgs::default(),
        LoreRevisionTreeAddArgs {
            batch_id: 900 + entry_id,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeAddEntry {
                entry_id,
                parent_node_id: ROOT_NODE,
                parent_entry_index: 0,
                name: LoreString::from_str(name),
                kind: LoreNodeType::File as u32,
                mode: 0o644,
                size: 12,
                address,
            }]),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(status, 0, "adding {name} must succeed, got {events:?}");
    add_outcome(&events, entry_id)
        .unwrap_or_else(|| panic!("adding {name} must report a node id, got {events:?}"))
        .0
}

/// Give a leaf a content address, so a tree the rehash refused can be corrected.
async fn modify_file(handle: LoreRevisionTree, entry_id: u64, node_id: NodeID, content_hash: u64) {
    let (sink, callback) = recording_callback();
    let status = modify(
        LoreGlobalArgs::default(),
        LoreRevisionTreeModifyArgs {
            batch_id: 700 + entry_id,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeModifyEntry {
                entry_id,
                node_id,
                mode: 0o644,
                size: 12,
                address: Address {
                    hash: Hash::from_u64(content_hash),
                    context: Context::default(),
                },
            }]),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(status, 0, "modifying the node must succeed, got {events:?}");
}

async fn set_message(handle: LoreRevisionTree, message: &str) {
    let (sink, callback) = recording_callback();
    let status = metadata_set(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMetadataSetArgs {
            batch_id: 810,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeMetadataSetEntry {
                entry_id: 2,
                key: LoreString::from_str(MESSAGE),
                value: LoreMetadata::String(LoreString::from_str(message)),
            }]),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(
        status, 0,
        "setting the message must succeed, got {events:?}"
    );
}

async fn run_commit(handle: LoreRevisionTree, id: u64) -> (i32, Recorded) {
    run_commit_with(
        handle,
        id,
        LoreGlobalArgs::default(),
        LoreRevisionTreeCommitOptions::default(),
    )
    .await
}

/// Commit with chosen globals and options. `resolve_upload` reads the globals
/// from the execution context, which `revision_tree_call` installs from the
/// ones passed here.
async fn run_commit_with(
    handle: LoreRevisionTree,
    id: u64,
    globals: LoreGlobalArgs,
    options: LoreRevisionTreeCommitOptions,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = commit(
        globals,
        LoreRevisionTreeCommitArgs {
            id,
            handle,
            options,
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    (status, events)
}

/// Whether the handle's context will upload what it writes. Defaults to
/// disabled, so only a commit that resolved an upload clears it.
fn upload_disabled(handle: LoreRevisionTree) -> bool {
    rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered")
        .repository_context
        .disable_upload()
}

fn commit_outcome(events: &Recorded, id: u64) -> (Hash, Hash, LoreErrorCode) {
    events
        .iter()
        .find_map(|event| match event {
            LoreEvent::RevisionTreeCommitComplete(data) if data.id == id => {
                Some((data.revision_hash, data.new_tip_hash, data.error_code))
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("CommitComplete must fire for {id}, got {events:?}"))
}

#[tokio::test]
async fn commit_publishes_the_tree_and_reports_the_revision() {
    let (handle, store_handle_id) =
        load_handle("commit-publish", Partition::from([0x41u8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0x11).await;
    set_branch(handle, branch).await;

    let (status, events) = run_commit(handle, 5).await;

    assert_eq!(status, 0, "committing must succeed, got {events:?}");
    let (revision, new_tip, code) = commit_outcome(&events, 5);
    assert_eq!(code, LoreErrorCode::None, "got {events:?}");
    assert!(!revision.is_zero(), "got {events:?}");
    assert!(
        new_tip.is_zero(),
        "a successful commit reports no advanced tip, got {events:?}"
    );
    assert_eq!(
        handle_state(handle).revision(),
        revision,
        "the handle must be left on the revision it published"
    );
    assert!(
        commit_revisions(&events).contains(&(revision, [Hash::default(); 2], branch, 1)),
        "the revision event file-system consumers watch must fire, got {events:?}"
    );
    let commit_pos = events
        .iter()
        .position(|event| matches!(event, LoreEvent::RevisionTreeCommitComplete(..)))
        .expect("CommitComplete must fire");
    let complete_pos = events
        .iter()
        .position(|event| matches!(event, LoreEvent::Complete(_)))
        .expect("Complete must fire");
    assert!(
        commit_pos < complete_pos,
        "CommitComplete must fire before Complete, got {events:?}"
    );

    release(handle, store_handle_id);
}

#[tokio::test]
async fn commit_on_unknown_handle_emits_commit_complete_with_invalid_arguments() {
    let (status, events) = run_commit(LoreRevisionTree::INVALID, 6).await;

    assert_eq!(
        status,
        InvalidArguments::FFI_CODE,
        "committing an unknown handle must fail"
    );
    let (revision, new_tip, code) = commit_outcome(&events, 6);
    assert_eq!(code, LoreErrorCode::InvalidArguments, "got {events:?}");
    assert!(revision.is_zero() && new_tip.is_zero(), "got {events:?}");
}

/// A handle nobody edited is a caller mistake, not a corrupted tree, so the
/// handle survives it and a following commit can succeed.
///
/// Setting the branch is itself a metadata edit, so the first commit clears
/// that and the second is the one running against a genuinely empty handle.
#[tokio::test]
async fn commit_with_no_edits_leaves_the_handle_usable() {
    let (handle, store_handle_id) =
        load_handle("commit-no-edits", Partition::from([0x42u8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    set_branch(handle, branch).await;
    let (first_status, _) = run_commit(handle, 7).await;
    assert_eq!(first_status, 0, "the metadata-only revision must commit");

    let (status, events) = run_commit(handle, 8).await;

    assert_eq!(
        status, -1,
        "an unedited handle must not commit, got {events:?}"
    );
    let (revision, new_tip, code) = commit_outcome(&events, 8);
    assert_eq!(code, LoreErrorCode::Internal, "got {events:?}");
    assert!(revision.is_zero() && new_tip.is_zero(), "got {events:?}");
    assert!(
        !is_poisoned(handle),
        "a rejection before any write must not poison the handle"
    );

    add_file(handle, 2, "a.bin", 0x22).await;
    let (retry_status, retry_events) = run_commit(handle, 9).await;
    assert_eq!(
        retry_status, 0,
        "the handle must still commit after a no-op, got {retry_events:?}"
    );

    release(handle, store_handle_id);
}

#[tokio::test]
async fn commit_without_a_branch_on_an_empty_handle_is_rejected() {
    let (handle, store_handle_id) =
        load_handle("commit-no-branch", Partition::from([0x43u8; 16])).await;
    add_file(handle, 1, "a.bin", 0x33).await;

    let (status, events) = run_commit(handle, 10).await;

    assert_eq!(
        status,
        InvalidArguments::FFI_CODE,
        "an initial revision needs a branch, got {events:?}"
    );
    let (_revision, _new_tip, code) = commit_outcome(&events, 10);
    assert_eq!(code, LoreErrorCode::InvalidArguments, "got {events:?}");
    assert!(
        !is_poisoned(handle),
        "a rejected argument must not poison the handle"
    );

    release(handle, store_handle_id);
}

/// The atomicity contract, on the one failure that reaches past the freeze: a file
/// whose content address is zero gets past the validator, which checks no
/// addresses, and the rehash refuses it once flags have been cleared and nodes
/// discarded. The handle must come back on the revision it was on, dirty, with the
/// edits still staged and still committable — not poisoned.
///
/// The handle commits once first so the restored revision is a real one rather than
/// the zero hash an empty handle would report either way.
#[tokio::test]
async fn a_commit_the_rehash_refuses_restores_the_pre_commit_state() {
    let (handle, store_handle_id) =
        load_handle("commit-restore", Partition::from([0x44u8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0x11).await;
    set_branch(handle, branch).await;
    let (first_status, first_events) = run_commit(handle, 11).await;
    assert_eq!(
        first_status, 0,
        "the first revision must commit, got {first_events:?}"
    );
    let (published, _, _) = commit_outcome(&first_events, 11);

    let node_id = add_file(handle, 2, "b.bin", 0).await;
    set_message(handle, "the message must survive").await;
    let (status, events) = run_commit(handle, 12).await;

    assert_eq!(
        status, -1,
        "a tree with a zero content hash must not commit, got {events:?}"
    );
    let (revision, _new_tip, code) = commit_outcome(&events, 12);
    assert_eq!(code, LoreErrorCode::Internal, "got {events:?}");
    assert!(revision.is_zero(), "got {events:?}");
    assert!(
        !is_poisoned(handle),
        "a restored handle must not be poisoned"
    );

    let state = handle_state(handle);
    assert_eq!(
        state.revision(),
        published,
        "the restored state must sit on the revision the handle was on"
    );
    assert!(
        state.is_dirty(),
        "the restored state carries unserialized edits again"
    );
    assert!(
        !state.has_unfinished_change(),
        "the restored state notes no unfinished change the state it replaces did not"
    );
    assert_eq!(
        pending_metadata_keys(handle),
        1,
        "a failed commit must not consume the pending metadata"
    );

    modify_file(handle, 3, node_id, 0x22).await;
    let (retry_status, retry_events) = run_commit(handle, 13).await;
    assert_eq!(
        retry_status, 0,
        "the restored tree must commit once corrected, got {retry_events:?}"
    );
    let (second, _, _) = commit_outcome(&retry_events, 13);
    assert!(
        commit_revisions(&retry_events).contains(&(
            second,
            [published, Hash::default()],
            branch,
            2
        )),
        "the retry must chain onto the revision the restore came back to, got {retry_events:?}"
    );

    release(handle, store_handle_id);
}

/// With `remote_write = 1`, a commit the rehash refuses restores the handle from the snapshot it
/// keeps in the local store, uploading none of it: the handle comes back on its revision with the
/// edit staged, and commits once the edit is corrected.
#[tokio::test]
async fn a_commit_with_remote_write_the_rehash_refuses_restores_the_pre_commit_state() {
    let repository = Partition::from([0x4eu8; 16]);
    let peer = MemoryPeer::new();
    let store = storage_handle::register(Arc::new(
        store_with_remote_storage(
            repository,
            NamingRevision::new(QueryAnswer::NotFound),
            vec![peer.clone()],
        )
        .await,
    ));
    let handle = load_tree(store, repository).await;
    let uploading = || LoreRevisionTreeCommitOptions {
        remote_write: 1,
        ..Default::default()
    };
    add_file(handle, 1, "a.bin", 0x11).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    let (first_status, first_events) =
        run_commit_with(handle, 11, LoreGlobalArgs::default(), uploading()).await;
    assert_eq!(first_status, 0, "got {first_events:?}");
    let (published, _, _) = commit_outcome(&first_events, 11);

    let uploaded = peer.addresses();
    assert!(
        !uploaded.is_empty(),
        "the first commit must upload its revision"
    );

    let node_id = add_file(handle, 2, "b.bin", 0).await;
    let (status, events) =
        run_commit_with(handle, 12, LoreGlobalArgs::default(), uploading()).await;
    assert_eq!(status, -1, "got {events:?}");
    assert_eq!(
        peer.addresses(),
        uploaded,
        "the snapshot of a refused commit must stay in the local store"
    );
    assert!(
        !upload_disabled(handle),
        "the commit must ask for the upload"
    );
    assert!(
        !is_poisoned(handle),
        "a restored handle must not be poisoned"
    );
    let state = handle_state(handle);
    assert_eq!(state.revision(), published);
    assert!(state.is_dirty(), "the restored state carries the edit");

    modify_file(handle, 3, node_id, 0x22).await;
    let (retry_status, retry_events) =
        run_commit_with(handle, 13, LoreGlobalArgs::default(), uploading()).await;
    assert_eq!(retry_status, 0, "got {retry_events:?}");

    release(handle, store.handle_id);
}

/// A metadata edit must not land inside a commit: the commit clones the pending
/// metadata and empties it on success, so an edit arriving between those two points
/// would be recorded on the handle and then dropped without reaching any revision.
/// The claim `metadata_set` takes is what makes that impossible, and this pins it at
/// the lock, since a race cannot be scheduled deterministically.
#[tokio::test]
async fn a_metadata_edit_cannot_land_inside_a_commit() {
    let (handle, store_handle_id) =
        load_handle("commit-metadata-exclusion", Partition::from([0x4du8; 16])).await;
    let internal = rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered")
        .clone();

    let commit_claim = internal.access_exclusive().await;
    let blocked = tokio::time::timeout(
        std::time::Duration::from_millis(50),
        set_message(handle, "must wait for the commit"),
    )
    .await;
    assert!(
        blocked.is_err(),
        "a metadata edit must not run while a commit holds the handle"
    );
    drop(commit_claim);

    set_message(handle, "lands once the commit is done").await;
    assert_eq!(
        pending_metadata_keys(handle),
        1,
        "the edit must land once the handle is free"
    );

    release(handle, store_handle_id);
}

/// The exclusion the atomicity rests on, at the lock rather than through a race:
/// while a commit holds the handle no other call can take it, and every call can
/// again once it lets go.
#[tokio::test]
async fn a_commit_holds_the_handle_against_every_other_call() {
    let (handle, store_handle_id) =
        load_handle("commit-exclusive", Partition::from([0x4cu8; 16])).await;
    let internal = rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered")
        .clone();

    let commit_claim = internal.access_exclusive().await;
    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            internal.access_shared()
        )
        .await
        .is_err(),
        "a commit holding the handle must block every other call"
    );
    drop(commit_claim);

    assert!(
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            internal.access_shared()
        )
        .await
        .is_ok(),
        "the handle must be usable again once the commit lets go"
    );

    release(handle, store_handle_id);
}

/// Two handles on one store racing the same branch: the loser is told which tip
/// to reload from rather than having to ask.
#[tokio::test]
async fn commit_reports_the_new_tip_when_the_branch_advanced() {
    let (winner, store_handle_id) =
        load_handle("commit-advanced", Partition::from([0x45u8; 16])).await;
    let loser = load_tree(
        LoreStore {
            handle_id: store_handle_id,
        },
        Partition::from([0x45u8; 16]),
    )
    .await;
    let branch = Context::from(uuid::Uuid::now_v7());

    add_file(winner, 1, "a.bin", 0x44).await;
    set_branch(winner, branch).await;
    let (winner_status, winner_events) = run_commit(winner, 13).await;
    assert_eq!(
        winner_status, 0,
        "the first commit must publish, got {winner_events:?}"
    );
    let (published, _, _) = commit_outcome(&winner_events, 13);

    add_file(loser, 2, "b.bin", 0x45).await;
    set_branch(loser, branch).await;
    let (status, events) = run_commit(loser, 14).await;

    assert_eq!(status, -1, "a branch that moved must reject the commit");
    let (revision, new_tip, code) = commit_outcome(&events, 14);
    assert_eq!(code, LoreErrorCode::Internal, "got {events:?}");
    assert!(revision.is_zero(), "got {events:?}");
    assert_eq!(
        new_tip, published,
        "the terminal must carry the tip to reload from, got {events:?}"
    );
    assert!(
        !is_poisoned(loser),
        "a tip collision is caught before any write, so the handle survives"
    );

    rt_handle::unregister(loser);
    release(winner, store_handle_id);
}

/// Pending metadata is per revision: the second commit must not re-record the
/// first's keys.
#[tokio::test]
async fn commit_empties_the_pending_metadata() {
    let (handle, store_handle_id) =
        load_handle("commit-metadata-reset", Partition::from([0x46u8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0x55).await;
    set_branch(handle, branch).await;

    let (status, events) = run_commit(handle, 14).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    let pending_keys = {
        let entry = rt_handle::REGISTRY
            .get(&handle.handle_id)
            .expect("handle registered");
        let pending = entry.pending_metadata.read();
        let mut count = 0usize;
        pending.walk(|_, _, _| count += 1);
        count
    };
    assert_eq!(
        pending_keys, 0,
        "a successful commit must leave the next revision's metadata empty"
    );

    release(handle, store_handle_id);
}

/// The branch key was consumed by the first commit, so the second has to derive
/// the branch from the parent revision — which is the whole point of resolving it
/// from the tree rather than taking it as an argument.
#[tokio::test]
async fn a_second_commit_chains_onto_the_first_without_restating_the_branch() {
    let (handle, store_handle_id) =
        load_handle("commit-chain", Partition::from([0x47u8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0x66).await;
    set_branch(handle, branch).await;
    let (first_status, first_events) = run_commit(handle, 15).await;
    assert_eq!(
        first_status, 0,
        "the first revision must commit, got {first_events:?}"
    );
    let (first, _, _) = commit_outcome(&first_events, 15);

    add_file(handle, 2, "b.bin", 0x77).await;
    let (status, events) = run_commit(handle, 16).await;

    assert_eq!(status, 0, "the second revision must commit, got {events:?}");
    let (second, _, code) = commit_outcome(&events, 16);
    assert_eq!(code, LoreErrorCode::None, "got {events:?}");
    assert!(
        commit_revisions(&events).contains(&(second, [first, Hash::default()], branch, 2)),
        "the second revision must record the first as its parent on the same branch, \
             got {events:?}"
    );

    release(handle, store_handle_id);
}

/// Per-call flags that contradict each other are refused before the commit
/// reads the tree, and the caller learns which call failed from the terminal
/// rather than only from the status. Nothing is written, so the handle survives.
#[tokio::test]
async fn commit_with_contradictory_flags_is_rejected_before_any_write() {
    let (handle, store_handle_id) =
        load_handle("commit-flag-clash", Partition::from([0x48u8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0x88).await;
    set_branch(handle, branch).await;

    let globals = LoreGlobalArgs {
        local: 1,
        remote: 1,
        ..Default::default()
    };
    let (status, events) = run_commit_with(
        handle,
        17,
        globals,
        LoreRevisionTreeCommitOptions {
            remote_write: 1,
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        status,
        InvalidArguments::FFI_CODE,
        "local=1 with remote=1 must reject the commit, got {events:?}"
    );
    let (revision, new_tip, code) = commit_outcome(&events, 17);
    assert_eq!(code, LoreErrorCode::InvalidArguments, "got {events:?}");
    assert!(revision.is_zero() && new_tip.is_zero(), "got {events:?}");
    assert!(
        !is_poisoned(handle),
        "a rejection before the freeze must not poison the handle"
    );

    let (retry_status, retry_events) = run_commit(handle, 18).await;
    assert_eq!(
        retry_status, 0,
        "the same tree must commit once the flags agree, got {retry_events:?}"
    );

    release(handle, store_handle_id);
}

/// `remote_write` is a request, not a guarantee: a call that is local-only
/// commits local-only and still succeeds, rather than failing on a contradiction
/// the caller did not state in the options.
#[tokio::test]
async fn remote_write_is_demoted_when_the_call_is_local_only() {
    let (handle, store_handle_id) =
        load_handle("commit-demoted", Partition::from([0x49u8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0x99).await;
    set_branch(handle, branch).await;

    let globals = LoreGlobalArgs {
        local: 1,
        ..Default::default()
    };
    let (status, events) = run_commit_with(
        handle,
        19,
        globals,
        LoreRevisionTreeCommitOptions {
            remote_write: 1,
            ..Default::default()
        },
    )
    .await;

    assert_eq!(
        status, 0,
        "a local-only call must still commit, got {events:?}"
    );
    let (revision, _new_tip, code) = commit_outcome(&events, 19);
    assert_eq!(code, LoreErrorCode::None, "got {events:?}");
    assert!(!revision.is_zero(), "got {events:?}");
    assert!(
        upload_disabled(handle),
        "globals.local must demote remote_write=1 to a local-only commit"
    );

    release(handle, store_handle_id);
}

/// A pipeline subscribed to `RevisionCommit*` must see the same telemetry from
/// this surface as from the file-system commit. Three of the four events come
/// from the freeze in `lore-revision`, so without this nothing on either side
/// notices if that stops sending them.
///
/// Positions rather than an exact stream: a freeze that reports progress more
/// than once stays valid, while a dropped or reordered event does not.
#[tokio::test]
async fn commit_emits_the_revision_commit_telemetry_in_order() {
    let (handle, store_handle_id) =
        load_handle("commit-telemetry", Partition::from([0x4bu8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0xbb).await;
    set_branch(handle, branch).await;

    let (status, events) = run_commit(handle, 21).await;
    assert_eq!(status, 0, "the commit must succeed, got {events:?}");

    let first = |wanted: &str, is_wanted: fn(&LoreEvent) -> bool| {
        events
            .iter()
            .position(is_wanted)
            .unwrap_or_else(|| panic!("{wanted} must be emitted, got {events:?}"))
    };
    let begin = first("CommitBegin", |event| {
        matches!(event, LoreEvent::RevisionCommitBegin(_))
    });
    let progress = first("CommitProgress", |event| {
        matches!(event, LoreEvent::RevisionCommitProgress(_))
    });
    let end = first("CommitEnd", |event| {
        matches!(event, LoreEvent::RevisionCommitEnd(_))
    });
    let revision = events
        .iter()
        .position(|event| matches!(event, LoreEvent::RevisionCommitRevision(..)))
        .unwrap_or_else(|| panic!("the revision event must be emitted, got {events:?}"));

    assert!(
        begin < progress && progress < end && end < revision,
        "telemetry must run begin -> progress -> end -> revision, got {events:?}"
    );

    release(handle, store_handle_id);
}

/// The other side of the demotion: nothing forbidding a remote leaves
/// `remote_write = 1` asking for the upload, which is what makes the demotion
/// above an observable decision rather than the default doing nothing.
#[tokio::test]
async fn remote_write_requests_the_upload_when_nothing_forbids_a_remote() {
    let (handle, store_handle_id) =
        load_handle("commit-upload", Partition::from([0x4au8; 16])).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0xaa).await;
    set_branch(handle, branch).await;

    let (status, events) = run_commit_with(
        handle,
        20,
        LoreGlobalArgs::default(),
        LoreRevisionTreeCommitOptions {
            remote_write: 1,
            ..Default::default()
        },
    )
    .await;

    assert!(
        !upload_disabled(handle),
        "remote_write=1 on an unrestricted call must ask for the upload"
    );
    assert_eq!(status, 0, "the commit must succeed, got {events:?}");

    release(handle, store_handle_id);
}

/// Add one node of `kind` under `parent`, returning its node id.
async fn add_node(
    handle: LoreRevisionTree,
    entry_id: u64,
    parent: NodeID,
    name: &str,
    kind: LoreNodeType,
) -> NodeID {
    let (sink, callback) = recording_callback();
    let status = add(
        LoreGlobalArgs::default(),
        LoreRevisionTreeAddArgs {
            batch_id: 950 + entry_id,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeAddEntry {
                entry_id,
                parent_node_id: parent,
                parent_entry_index: 0,
                name: LoreString::from_str(name),
                kind: kind as u32,
                mode: 0o644,
                size: 12,
                address: Address {
                    hash: Hash::from_u64(0x5000 + entry_id),
                    context: Context::default(),
                },
            }]),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(status, 0, "adding {name} must succeed, got {events:?}");
    add_outcome(&events, entry_id)
        .unwrap_or_else(|| panic!("adding {name} must report a node id, got {events:?}"))
        .0
}

/// Delete `node_id` in a call of its own, which must succeed.
async fn delete_node(handle: LoreRevisionTree, node_id: NodeID) {
    let (sink, callback) = recording_callback();
    let status = delete(
        LoreGlobalArgs::default(),
        LoreRevisionTreeDeleteArgs {
            batch_id: 960,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeDeleteEntry {
                entry_id: 1,
                node_id,
            }]),
        },
        callback,
    )
    .await;
    let events = take_recorded(&sink);
    assert_eq!(status, 0, "deleting {node_id} must succeed, got {events:?}");
}

/// The children listed under `parent`, each with its staged action.
async fn listed(handle: LoreRevisionTree, parent: NodeID) -> Vec<(NodeID, u32)> {
    listed_named(handle, parent)
        .await
        .into_iter()
        .map(|(node_id, staged_action, _, _)| (node_id, staged_action))
        .collect()
}

/// The children listed under `parent`, each with its staged action, name and kind.
async fn listed_named(handle: LoreRevisionTree, parent: NodeID) -> Vec<(NodeID, u32, String, u32)> {
    let (sink, callback) = recording_callback();
    let status = list_children(
        LoreGlobalArgs::default(),
        LoreRevisionTreeListChildrenArgs {
            id: 970,
            handle,
            parent_node_id: parent,
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "listing must succeed");
    let events = take_recorded(&sink);
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeChild(data) => Some((
                data.node_id,
                data.staged_action,
                data.name.as_str().to_string(),
                data.kind,
            )),
            _ => None,
        })
        .collect()
}

/// Whether `node_id`'s slot is on its block's free list in the handle's tree.
async fn freed(handle: LoreRevisionTree, node_id: NodeID) -> bool {
    let entry = rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered");
    let state = entry.state_for_tests();
    let block = state
        .block(entry.repository_context.clone(), NodeBlock::index(node_id))
        .await
        .expect("the node's block");
    let reader = block.read();
    let data = reader.node_block();
    let mut at = data.node_unused as usize;
    for _ in 0..data.node_unused_count {
        if at == Node::index(node_id) {
            return true;
        }
        at = data.node[at].sibling as usize;
    }
    false
}

/// Every path revision `revision` holds, read from a tree loaded afresh at it.
async fn published(
    store_handle_id: u64,
    repository: Partition,
    revision: Hash,
) -> std::collections::BTreeSet<String> {
    let tree = load_tree_at(
        LoreStore {
            handle_id: store_handle_id,
        },
        repository,
        revision,
    )
    .await;
    let mut paths = std::collections::BTreeSet::new();
    let mut pending = vec![(ROOT_NODE, String::new())];
    while let Some((parent, prefix)) = pending.pop() {
        for (node_id, _, name, kind) in listed_named(tree, parent).await {
            let path = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if kind == LoreNodeType::Directory as u32 {
                pending.push((node_id, path.clone()));
            }
            paths.insert(path);
        }
    }
    rt_handle::unregister(tree);
    paths
}

/// The set of `paths`.
fn paths(paths: &[&str]) -> std::collections::BTreeSet<String> {
    paths.iter().map(|path| (*path).to_string()).collect()
}

/// A delete of an added subtree leaves its slots to the next commit that goes through, which
/// frees them; a commit refused for having nothing staged frees nothing.
#[tokio::test]
async fn a_commit_frees_what_deletes_left_and_one_refused_frees_nothing() {
    let partition = Partition::from([0xd2u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-frees-pending", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let keep = add_file(handle, 1, "keep.bin", 0x11).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 21).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    let directory = add_node(handle, 2, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let child = add_node(handle, 3, directory, "c.bin", LoreNodeType::File).await;
    delete_node(handle, directory).await;
    let (status, events) = run_commit(handle, 22).await;
    assert_ne!(status, 0, "nothing is staged, got {events:?}");
    for node in [directory, child] {
        assert!(!freed(handle, node).await, "a refused commit frees nothing");
    }

    modify_file(handle, 4, keep, 0x12).await;
    let (status, events) = run_commit(handle, 23).await;
    assert_eq!(status, 0, "the second revision must commit, got {events:?}");
    for node in [directory, child] {
        assert!(
            freed(handle, node).await,
            "the commit frees what the delete left"
        );
    }
    let (revision, _, _) = commit_outcome(&events, 23);
    assert_eq!(
        published(store_handle_id, partition, revision).await,
        paths(&["keep.bin"]),
        "the revision holds none of the deleted subtree"
    );
    release(handle, store_handle_id);
}

/// A delete of a tracked directory stages it, still listed and restorable through an add, and
/// leaves the file added below it to the commit, which frees it.
#[tokio::test]
async fn a_deleted_tracked_directory_stays_restorable_and_its_added_child_is_freed() {
    let partition = Partition::from([0xd3u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-tracked-delete", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let directory = add_node(handle, 1, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let tracked = add_node(handle, 2, directory, "a.bin", LoreNodeType::File).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 31).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    let added = add_node(handle, 3, directory, "x.bin", LoreNodeType::File).await;
    delete_node(handle, directory).await;
    assert_eq!(
        listed(handle, ROOT_NODE).await,
        vec![(directory, LoreNodeStagedAction::Delete as u32)],
        "the directory stays listed, staged for deletion"
    );
    assert_eq!(
        listed(handle, directory).await,
        vec![(tracked, LoreNodeStagedAction::Delete as u32)],
        "its tracked file is staged too, its added one gone"
    );

    let restored = add_node(handle, 4, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    assert_eq!(restored, directory, "the add restores the directory");
    assert!(
        !freed(handle, added).await,
        "the added file waits for the commit"
    );
    let (status, events) = run_commit(handle, 32).await;
    assert_eq!(status, 0, "the second revision must commit, got {events:?}");
    assert!(
        freed(handle, added).await,
        "the commit frees the added file"
    );
    assert!(listed(handle, directory).await.is_empty());
    let (revision, _, _) = commit_outcome(&events, 32);
    assert_eq!(
        published(store_handle_id, partition, revision).await,
        paths(&["dir"]),
        "the revision holds the restored directory, its deleted file gone"
    );
    release(handle, store_handle_id);
}

/// An added directory deleted and added again under its name is a new node; the commit keeps the
/// new one and frees the old.
#[tokio::test]
async fn a_delete_a_re_add_and_a_commit_keep_the_new_node() {
    let partition = Partition::from([0xd4u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-delete-readd", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "keep.bin", 0x11).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 41).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    let old = add_node(handle, 2, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let old_child = add_node(handle, 3, old, "c.bin", LoreNodeType::File).await;
    delete_node(handle, old).await;
    let new = add_node(handle, 4, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    assert_ne!(
        new, old,
        "a slot left for the commit is not handed out again"
    );
    let new_child = add_node(handle, 5, new, "c.bin", LoreNodeType::File).await;

    let (status, events) = run_commit(handle, 42).await;
    assert_eq!(status, 0, "the second revision must commit, got {events:?}");
    for node in [old, old_child] {
        assert!(freed(handle, node).await, "the old nodes are freed");
    }
    assert_eq!(
        listed(handle, new).await,
        vec![(new_child, LoreNodeStagedAction::None as u32)]
    );
    let (revision, _, _) = commit_outcome(&events, 42);
    assert_eq!(
        published(store_handle_id, partition, revision).await,
        paths(&["dir", "dir/c.bin", "keep.bin"]),
        "the revision holds the new directory, once"
    );
    release(handle, store_handle_id);
}

/// A commit refused before it reaches the tree, here for a branch that moved, frees nothing a
/// delete left, and the deleted directory is still restorable after it.
#[tokio::test]
async fn a_commit_refused_before_the_tree_frees_nothing_and_a_restore_follows() {
    let partition = Partition::from([0xd5u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-refused-delete", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let directory = add_node(handle, 1, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 51).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");
    let (published, _, _) = commit_outcome(&events, 51);

    let other = load_tree_at(
        LoreStore {
            handle_id: store_handle_id,
        },
        partition,
        published,
    )
    .await;
    add_file(other, 2, "b.bin", 0x22).await;
    let (status, events) = run_commit(other, 52).await;
    assert_eq!(
        status, 0,
        "the other handle's commit must publish, got {events:?}"
    );

    let added = add_node(handle, 3, directory, "x.bin", LoreNodeType::File).await;
    delete_node(handle, directory).await;
    let (status, events) = run_commit(handle, 53).await;
    assert_ne!(status, 0, "the branch moved, got {events:?}");
    assert!(
        !freed(handle, added).await,
        "a refused commit frees nothing"
    );

    let restored = add_node(handle, 4, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    assert_eq!(
        restored, directory,
        "the directory is restored after the refusal"
    );
    rt_handle::unregister(other);
    release(handle, store_handle_id);
}

/// A commit the validator refuses, here for two live children of one name, frees nothing a delete
/// left: the slots go only once the last refusal has passed.
#[tokio::test]
async fn a_commit_the_validator_refuses_frees_nothing() {
    let partition = Partition::from([0xe5u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-validator-refuses", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "keep.bin", 0x11).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 91).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    let directory = add_node(handle, 2, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let child = add_node(handle, 3, directory, "c.bin", LoreNodeType::File).await;
    delete_node(handle, directory).await;
    add_file(handle, 4, "twin.bin", 0x44).await;
    let twin = Node {
        flags: NodeFlags::File.bits(),
        name_hash: hash_string("twin.bin"),
        ..Default::default()
    };
    handle_state(handle)
        .node_add_staged(handle_repository(handle), ROOT_NODE, twin, "twin.bin")
        .await
        .expect("the State adds a second child of the name");
    let (status, events) = run_commit(handle, 92).await;
    assert_ne!(status, 0, "the validator refuses the twins, got {events:?}");
    for node in [directory, child] {
        assert!(!freed(handle, node).await, "a refused commit frees nothing");
    }
    release(handle, store_handle_id);
}

/// A commit that fails after its freeze began comes back from its snapshot, taken once what
/// deletes left was freed: the tree it comes back to holds none of it, and a restore and a
/// commit follow.
#[tokio::test]
async fn a_commit_failing_past_its_freeze_comes_back_with_the_deleted_freed() {
    let partition = Partition::from([0xd6u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-failed-delete", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let directory = add_node(handle, 1, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 61).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    let added = add_node(handle, 2, directory, "x.bin", LoreNodeType::File).await;
    delete_node(handle, directory).await;
    let refused = add_file(handle, 3, "zero.bin", 0).await;
    let (status, events) = run_commit(handle, 62).await;
    assert_eq!(status, -1, "the rehash refuses a zero hash, got {events:?}");
    assert!(
        !is_poisoned(handle),
        "the tree comes back from its snapshot"
    );
    assert!(
        freed(handle, added).await,
        "the snapshot holds the added file freed"
    );

    let restored = add_node(handle, 4, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    assert_eq!(restored, directory, "the directory is restored");
    modify_file(handle, 5, refused, 0x33).await;
    let (status, events) = run_commit(handle, 63).await;
    assert_eq!(status, 0, "the corrected tree must commit, got {events:?}");
    let (revision, _, _) = commit_outcome(&events, 63);
    assert_eq!(
        published(store_handle_id, partition, revision).await,
        paths(&["dir", "zero.bin"]),
        "the revision holds the restored directory, the added file gone"
    );
    release(handle, store_handle_id);
}

/// The handle's repository context.
fn handle_repository(
    handle: LoreRevisionTree,
) -> Arc<lore_revision::repository::RepositoryContext> {
    rt_handle::REGISTRY
        .get(&handle.handle_id)
        .expect("handle registered")
        .repository_context
        .clone()
}

/// The marks a staged move leaves where it is dropped after them, before it moves its node: the
/// directory staged and dirty with its ancestors, and the move noted unfinished.
async fn leave_unfinished_move(handle: LoreRevisionTree, directory: NodeID) {
    let state = handle_state(handle);
    let left = Mark {
        staged: Some((NodeFlags::Staged, false)),
        dirty: Some((NodeFlags::Dirty, Ext::Keep, false)),
    };
    state
        .node_mark(&handle_repository(handle), directory, left)
        .await
        .expect("the mark");
    state.note_unfinished_change();
}

/// After an unfinished change, a commit counts only nodes carrying an action as staged: marks alone
/// commit nothing and keep the note, a change two staged levels down commits and clears it, and
/// then marks alone commit as before, as an add and a delete below a tracked directory leave them.
#[tokio::test]
async fn a_commit_after_an_unfinished_change_counts_only_staged_actions() {
    let partition = Partition::from([0xe1u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-unfinished-move", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let directory = add_node(handle, 1, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    let nested = add_node(handle, 2, directory, "sub", LoreNodeType::Directory).await;
    let file = add_node(handle, 3, nested, "a.bin", LoreNodeType::File).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 61).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    leave_unfinished_move(handle, nested).await;
    let marked = handle_state(handle);
    let (status, events) = run_commit(handle, 62).await;
    assert_ne!(status, 0, "marks alone commit nothing, got {events:?}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, LoreEvent::RevisionCommitBegin(_)))
            && Arc::ptr_eq(&marked, &handle_state(handle)),
        "the commit is refused as nothing staged, before its freeze, got {events:?}"
    );
    assert!(
        marked.has_unfinished_change(),
        "a commit refused for having nothing staged keeps the note"
    );

    modify_file(handle, 4, file, 0x33).await;
    let (status, events) = run_commit(handle, 63).await;
    assert_eq!(
        status, 0,
        "a change below the marked directories commits, got {events:?}"
    );
    assert!(
        !handle_state(handle).has_unfinished_change(),
        "the commit clears the note"
    );

    let added = add_node(handle, 5, nested, "b.bin", LoreNodeType::File).await;
    delete_node(handle, added).await;
    let (status, events) = run_commit(handle, 64).await;
    assert_eq!(
        status, 0,
        "an add and a delete below a tracked directory commit, got {events:?}"
    );
    release(handle, store_handle_id);
}

/// Without an unfinished change, a staged directory commits whatever it holds: the note alone
/// decides the deeper count.
#[tokio::test]
async fn marks_alone_commit_with_no_unfinished_change() {
    let partition = Partition::from([0xe2u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-marks-alone", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let directory = add_node(handle, 1, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    add_node(handle, 2, directory, "a.bin", LoreNodeType::File).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 71).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    let state = handle_state(handle);
    let left = Mark {
        staged: Some((NodeFlags::Staged, false)),
        dirty: Some((NodeFlags::Dirty, Ext::Keep, false)),
    };
    state
        .node_mark(&handle_repository(handle), directory, left)
        .await
        .expect("the mark");
    let (status, events) = run_commit(handle, 72).await;
    assert_eq!(status, 0, "a staged directory commits, got {events:?}");
    release(handle, store_handle_id);
}

/// A commit that fails after its snapshot replaces the State with the snapshot's, which keeps a
/// move below an added directory the State it replaces noted; the commit that then succeeds clears
/// it.
#[tokio::test]
async fn a_restored_tree_keeps_a_move_below_an_added_directory() {
    let partition = Partition::from([0xeau8; 16]);
    let (handle, store_handle_id) = load_handle("commit-restore-below-added", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    add_node(handle, 1, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 91).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    handle_state(handle).note_tracked_below_added();
    let refused = add_file(handle, 2, "b.bin", 0).await;
    let (status, events) = run_commit(handle, 92).await;
    assert_eq!(
        status, -1,
        "a zero content hash fails the freeze, got {events:?}"
    );
    assert!(
        handle_state(handle).may_hold_tracked_below_added(),
        "the restored State keeps the note"
    );

    modify_file(handle, 3, refused, 0x22).await;
    let (status, events) = run_commit(handle, 93).await;
    assert_eq!(status, 0, "the corrected tree commits, got {events:?}");
    assert!(
        !handle_state(handle).may_hold_tracked_below_added(),
        "the commit clears the note"
    );
    release(handle, store_handle_id);
}

/// A commit that fails after its snapshot replaces the State with the snapshot's, which keeps an
/// unfinished change the State it replaces noted; the commit that then succeeds clears it.
#[tokio::test]
async fn a_restored_tree_keeps_an_unfinished_change() {
    let partition = Partition::from([0xe3u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-restore-unfinished", partition).await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let directory = add_node(handle, 1, ROOT_NODE, "dir", LoreNodeType::Directory).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 81).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");

    leave_unfinished_move(handle, directory).await;
    let replaced = handle_state(handle);
    let refused = add_file(handle, 2, "b.bin", 0).await;
    let (status, events) = run_commit(handle, 82).await;
    assert_eq!(
        status, -1,
        "a zero content hash fails the freeze, got {events:?}"
    );
    let restored = handle_state(handle);
    assert!(
        !Arc::ptr_eq(&replaced, &restored),
        "the failed commit restores a new State"
    );
    assert!(
        restored.has_unfinished_change(),
        "the restored State keeps the note"
    );

    modify_file(handle, 3, refused, 0x22).await;
    let (status, events) = run_commit(handle, 83).await;
    assert_eq!(status, 0, "the corrected tree commits, got {events:?}");
    assert!(
        !handle_state(handle).has_unfinished_change(),
        "the commit clears the note"
    );
    release(handle, store_handle_id);
}

/// Commits, on a handle of its own over the store `store_handle_id`, the line merging brings in:
/// an initial revision of `repository` on a branch of its own adding `x.bin`, and on it a revision
/// adding `theirs.bin`. Returns both revisions, the initial one first.
async fn commit_other_line(store_handle_id: u64, repository: Partition) -> (Hash, Hash) {
    let other = load_tree(
        LoreStore {
            handle_id: store_handle_id,
        },
        repository,
    )
    .await;
    add_file(other, 50, "x.bin", 0x50).await;
    set_branch(other, Context::from(uuid::Uuid::now_v7())).await;
    let (status, events) = run_commit(other, 51).await;
    assert_eq!(
        status, 0,
        "committing the other line must succeed, got {events:?}"
    );
    let initial = commit_outcome(&events, 51).0;
    add_file(other, 52, "theirs.bin", 0x55).await;
    let (status, events) = run_commit(other, 53).await;
    assert_eq!(
        status, 0,
        "committing the other line must succeed, got {events:?}"
    );
    rt_handle::unregister(other);
    (initial, commit_outcome(&events, 53).0)
}

/// Commits `handle` with `parent_other` as its second parent.
async fn run_merge_commit(
    handle: LoreRevisionTree,
    id: u64,
    parent_other: Hash,
) -> (i32, Recorded) {
    run_commit_with(
        handle,
        id,
        LoreGlobalArgs::default(),
        LoreRevisionTreeCommitOptions {
            parent_other,
            ..Default::default()
        },
    )
    .await
}

/// Loads a handle on a store of its own and commits on a branch of its own the initial revision,
/// holding `a.bin`, and the other line [`commit_other_line`] commits. Returns the handle, on its
/// initial revision, the store's handle id, and the other line's two revisions.
async fn merge_fixture(
    label: &str,
    repository: Partition,
) -> (LoreRevisionTree, u64, (Hash, Hash)) {
    let (handle, store_handle_id) = load_handle(label, repository).await;
    add_file(handle, 1, "a.bin", 0x11).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;
    let (status, events) = run_commit(handle, 2).await;
    assert_eq!(
        status, 0,
        "the initial revision must commit, got {events:?}"
    );
    let other = commit_other_line(store_handle_id, repository).await;
    (handle, store_handle_id, other)
}

/// The revision the second-parent history of the file at `path` names, in the tree of `handle`.
async fn second_parent_history(handle: LoreRevisionTree, path: &str) -> Hash {
    second_parent_record(handle, path).await.0
}

/// The revision and the node in it that the second-parent history of the file at `path` names, in
/// the tree of `handle`.
async fn second_parent_record(handle: LoreRevisionTree, path: &str) -> (Hash, NodeID) {
    let state = handle_state(handle);
    let repository = handle_repository(handle);
    let node = state
        .find_node_link(repository.clone(), path)
        .await
        .expect("the file")
        .node;
    let metadata_node = node_to_file_metadata(node);
    let block = state
        .block_file_metadata(repository, NodeFileMetadataBlock::index(metadata_node))
        .await
        .expect("the file's history");
    let history = *block.read().node(NodeFileMetadata::index(metadata_node));
    (history.revision[1], history.node[1])
}

/// Committing with a second parent records a merge revision: both parents, the number one above the
/// higher of theirs, and the handle's edits as its change from the first parent, each marked as
/// merged. A merged file takes the history the second parent holds for it: `x.bin`, which the other
/// line's initial revision added, records that revision on the second-parent line, and
/// `theirs.bin`, which the second parent's own revision added, records the second parent.
#[tokio::test]
async fn committing_with_a_second_parent_records_a_merge() {
    let repository = Partition::from([0x51u8; 16]);
    let (handle, store_handle_id, (other_initial, other)) =
        merge_fixture("commit-merge", repository).await;
    let first = handle_state(handle).revision();
    add_file(handle, 3, "x.bin", 0x50).await;
    add_file(handle, 5, "theirs.bin", 0x55).await;

    let (status, events) = run_merge_commit(handle, 4, other).await;

    assert_eq!(status, 0, "the merge revision must commit, got {events:?}");
    let (revision, _, code) = commit_outcome(&events, 4);
    assert_eq!(code, LoreErrorCode::None, "got {events:?}");
    let state = handle_state(handle);
    assert_eq!(state.revision(), revision);
    assert_eq!(state.parents(), [first, other]);
    assert_eq!(state.revision_number(), 3);
    assert_eq!(
        commit_revisions(&events)
            .iter()
            .map(|(_, parents, _, _)| *parents)
            .collect::<Vec<_>>(),
        [[first, other]]
    );

    let delta = state
        .delta_block(handle_repository(handle))
        .await
        .expect("the merge revision's delta");
    let entries = delta.as_type_slice::<NodeDelta>();
    assert!(!entries.is_empty(), "the merge revision records its change");
    assert!(
        entries
            .iter()
            .all(|entry| entry.flags & change::Flags::Merge.bits() != 0),
        "every change of a merge revision is marked merged, got {entries:?}"
    );
    assert_eq!(second_parent_history(handle, "x.bin").await, other_initial);
    assert_eq!(second_parent_history(handle, "theirs.bin").await, other);

    release(handle, store_handle_id);
}

/// Committing with a second parent whose revision edited a file records the edit on the file where
/// the handle's tree moved it, onto another node by a delete and an add of the file, or keeping its
/// node by a move, and not on another file the tree put at the path the file left: the edit finds
/// the file in the handle's tree by its node ID, or by its file ID where the node ID misses, before
/// its path.
#[tokio::test]
async fn committing_with_a_second_parent_records_its_edit_on_a_file_the_tree_moved() {
    for (label, on_another_node) in [
        ("commit-merge-moved-to-another-node", true),
        ("commit-merge-moved", false),
    ] {
        let repository = Partition::from([0x5au8; 16]);
        let store = in_memory_for_tests(label).await;
        let store_handle = storage_handle::register(store.clone());
        let handle = load_tree(store_handle, repository).await;
        let address = Address {
            hash: Hash::from_u64(0x11),
            context: Context::from(uuid::Uuid::now_v7()),
        };
        let edited = add_file_holding(handle, 1, "a.bin", address).await;
        let main = Context::from(uuid::Uuid::now_v7());
        set_branch(handle, main).await;
        let (status, events) = run_commit(handle, 2).await;
        assert_eq!(
            status, 0,
            "{label}: the initial revision must commit, got {events:?}"
        );
        let initial = commit_outcome(&events, 2).0;

        let feature = Context::from(uuid::Uuid::now_v7());
        in_setup_context(create(
            &local_write_context(&store, repository),
            feature,
            "feature",
            "tests",
            vec![BranchPoint {
                branch: main,
                revision: initial,
            }],
            initial,
            BranchLatestStatus::Convergent,
        ))
        .await;
        let other = load_tree_at(store_handle, repository, initial).await;
        modify_file(other, 3, edited, 0x33).await;
        set_branch(other, feature).await;
        let (status, events) = run_commit(other, 4).await;
        assert_eq!(status, 0, "{label}: the edit must commit, got {events:?}");
        let edit = commit_outcome(&events, 4).0;
        rt_handle::unregister(other);

        let moved = if on_another_node {
            delete_node(handle, edited).await;
            add_file_holding(handle, 5, "z.bin", address).await
        } else {
            move_into(handle, edited, ROOT_NODE, "z.bin").await;
            edited
        };
        assert_eq!(moved != edited, on_another_node, "{label}: the file's node");
        add_file(handle, 6, "a.bin", 0x66).await;

        let (status, events) = run_merge_commit(handle, 7, edit).await;

        assert_eq!(status, 0, "{label}: the merge must commit, got {events:?}");
        assert_eq!(
            second_parent_record(handle, "z.bin").await,
            (edit, edited),
            "{label}: the moved file's second-parent history"
        );
        assert_ne!(
            second_parent_history(handle, "a.bin").await,
            edit,
            "{label}: the other file's second-parent history"
        );

        release(handle, store_handle.handle_id);
    }
}

/// A second parent alone is something to commit: a merge revision that changes no file, with no
/// metadata set, records its parents.
#[tokio::test]
async fn committing_a_second_parent_with_no_edits_records_the_merge() {
    let repository = Partition::from([0x52u8; 16]);
    let (handle, store_handle_id, (_, other)) =
        merge_fixture("commit-merge-no-edits", repository).await;
    let first = handle_state(handle).revision();

    let (status, events) = run_merge_commit(handle, 5, other).await;

    assert_eq!(status, 0, "the merge revision must commit, got {events:?}");
    let state = handle_state(handle);
    assert_eq!(state.revision(), commit_outcome(&events, 5).0);
    assert_eq!(state.parents(), [first, other]);

    release(handle, store_handle_id);
}

/// A second parent that is the loaded revision, or one the store doesn't hold, is refused as an
/// invalid argument before anything is written: the handle stays on its revision, usable.
#[tokio::test]
async fn a_second_parent_the_loaded_revision_or_one_the_store_lacks_is_refused() {
    let repository = Partition::from([0x53u8; 16]);
    let (handle, store_handle_id, _other) = merge_fixture("commit-merge-refused", repository).await;
    let first = handle_state(handle).revision();
    add_file(handle, 6, "b.bin", 0x66).await;

    for (id, parent_other) in [(7, first), (8, Hash::from_u64(0xdead))] {
        let (status, events) = run_merge_commit(handle, id, parent_other).await;

        assert_eq!(status, InvalidArguments::FFI_CODE, "got {events:?}");
        let (revision, new_tip, code) = commit_outcome(&events, id);
        assert_eq!(code, LoreErrorCode::InvalidArguments, "got {events:?}");
        assert!(revision.is_zero() && new_tip.is_zero(), "got {events:?}");
        assert_eq!(handle_state(handle).revision(), first);
        assert!(!is_poisoned(handle));
    }

    let (status, events) = run_commit(handle, 9).await;
    assert_eq!(status, 0, "the handle still commits, got {events:?}");

    release(handle, store_handle_id);
}

/// A handle loaded from the zero revision takes no second parent, as a merge revision needs a first parent:
/// the call is refused as an invalid argument before anything is written, and the handle stays
/// usable.
#[tokio::test]
async fn a_second_parent_on_a_handle_loaded_from_no_revision_is_refused() {
    let repository = Partition::from([0x54u8; 16]);
    let (handle, store_handle_id) = load_handle("commit-merge-from-zero", repository).await;
    let (_, other) = commit_other_line(store_handle_id, repository).await;
    add_file(handle, 1, "a.bin", 0x11).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;

    let (status, events) = run_merge_commit(handle, 2, other).await;

    assert_eq!(status, InvalidArguments::FFI_CODE, "got {events:?}");
    let (revision, new_tip, code) = commit_outcome(&events, 2);
    assert_eq!(code, LoreErrorCode::InvalidArguments, "got {events:?}");
    assert!(revision.is_zero() && new_tip.is_zero(), "got {events:?}");
    assert!(handle_state(handle).revision().is_zero());
    assert!(!is_poisoned(handle));

    let (status, events) = run_commit(handle, 3).await;
    assert_eq!(status, 0, "the handle still commits, got {events:?}");

    release(handle, store_handle_id);
}

/// A revision tree loaded from the zero revision on a new in-memory store named `label`, whose
/// mutable store fails each load of the key `failed` holds with `failure`, and the store's handle
/// id.
async fn load_failing_handle(
    label: &str,
    repository: Partition,
    failed: Arc<Mutex<Option<Hash>>>,
    failure: StoreError,
) -> (LoreRevisionTree, u64) {
    let store = in_memory_for_tests(label).await;
    let store_handle = handle_failing_with(&store, failure, move |call, key, _| {
        call == StoreCall::Load && *failed.lock().unwrap() == Some(key)
    });
    (
        load_tree(store_handle, repository).await,
        store_handle.handle_id,
    )
}

/// The key of the `function` value of `branch` in the mutable store of `handle`.
fn branch_key(handle: LoreRevisionTree, function: &str, branch: BranchId) -> Hash {
    let repository = handle_repository(handle);
    branch::mutable_key(repository.salt(), function, repository.id, branch).0
}

/// Commits one file on a new branch, asserting that the commit succeeds, and returns the branch
/// and the revision.
async fn commit_on_new_branch(handle: LoreRevisionTree, id: u64) -> (BranchId, Hash) {
    let branch = Context::from(uuid::Uuid::now_v7());
    add_file(handle, 1, "a.bin", 0x81).await;
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, id).await;
    assert_eq!(status, 0, "the first revision must commit, got {events:?}");
    (branch, commit_outcome(&events, id).0)
}

/// Asserts that the commit `id` reported the status and code of `expected` and published nothing,
/// leaving `handle` on `revision` and usable.
fn assert_committed_nothing(
    handle: LoreRevisionTree,
    revision: Hash,
    (status, events): (i32, Recorded),
    id: u64,
    expected: (i32, LoreErrorCode),
) {
    assert_eq!(status, expected.0, "got {events:?}");
    let (committed, new_tip, code) = commit_outcome(&events, id);
    assert_eq!(code, expected.1, "got {events:?}");
    assert!(committed.is_zero() && new_tip.is_zero(), "got {events:?}");
    assert!(
        commit_revisions(&events).is_empty(),
        "nothing must be published, got {events:?}"
    );
    assert_eq!(handle_state(handle).revision(), revision);
    assert!(!is_poisoned(handle));
}

/// A commit whose metadata names a branch that doesn't exist reports `BRANCH_NOT_FOUND` and
/// publishes nothing, and the handle commits once the metadata names its branch.
#[tokio::test]
async fn a_commit_naming_a_branch_that_does_not_exist_reports_branch_not_found() {
    let (handle, store_handle_id) =
        load_handle("commit-branch-not-found", Partition::from([0x55u8; 16])).await;
    let (branch, first) = commit_on_new_branch(handle, 40).await;
    add_file(handle, 2, "b.bin", 0x82).await;
    set_branch(handle, Context::from(uuid::Uuid::now_v7())).await;

    let outcome = run_commit(handle, 41).await;

    assert_committed_nothing(
        handle,
        first,
        outcome,
        41,
        (BranchNotFound::FFI_CODE, LoreErrorCode::BranchNotFound),
    );
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 42).await;
    assert_eq!(status, 0, "the handle still commits, got {events:?}");

    release(handle, store_handle_id);
}

/// A refused read of the metadata of the branch a commit names reports `NOT_AUTHORIZED` and
/// publishes nothing.
#[tokio::test]
async fn a_commit_whose_branch_metadata_read_is_refused_reports_not_authorized() {
    let refused = Arc::new(Mutex::new(None));
    let (handle, store_handle_id) = load_failing_handle(
        "commit-branch-metadata-refused",
        Partition::from([0x56u8; 16]),
        refused.clone(),
        StoreError::from(NotAuthorized),
    )
    .await;
    let (_, first) = commit_on_new_branch(handle, 43).await;
    add_file(handle, 2, "b.bin", 0x83).await;
    let named = Context::from(uuid::Uuid::now_v7());
    set_branch(handle, named).await;
    *refused.lock().unwrap() = Some(branch_key(handle, branch::METADATA, named));

    let outcome = run_commit(handle, 44).await;

    assert_committed_nothing(
        handle,
        first,
        outcome,
        44,
        (NotAuthorized::FFI_CODE, LoreErrorCode::NotAuthorized),
    );

    release(handle, store_handle_id);
}

/// A store failure, neither a refusal nor an absence, reading the metadata of the branch a commit
/// names reports `INTERNAL` and publishes nothing, and the handle commits once the metadata names
/// its branch.
#[tokio::test]
async fn a_commit_whose_branch_metadata_read_fails_in_the_store_reports_internal() {
    let failed = Arc::new(Mutex::new(None));
    let (handle, store_handle_id) = load_failing_handle(
        "commit-branch-metadata-store-failure",
        Partition::from([0x58u8; 16]),
        failed.clone(),
        StoreError::internal("the test fails this read"),
    )
    .await;
    let (branch, first) = commit_on_new_branch(handle, 48).await;
    add_file(handle, 2, "b.bin", 0x85).await;
    let named = Context::from(uuid::Uuid::now_v7());
    set_branch(handle, named).await;
    *failed.lock().unwrap() = Some(branch_key(handle, branch::METADATA, named));

    let outcome = run_commit(handle, 49).await;

    assert_committed_nothing(handle, first, outcome, 49, (-1, LoreErrorCode::Internal));
    set_branch(handle, branch).await;
    let (status, events) = run_commit(handle, 50).await;
    assert_eq!(status, 0, "the handle still commits, got {events:?}");

    release(handle, store_handle_id);
}

/// A refused read of the latest revision of the branch a commit continues reports
/// `NOT_AUTHORIZED` and publishes nothing, and the handle commits once the read is answered.
#[tokio::test]
async fn a_commit_whose_branch_latest_read_is_refused_reports_not_authorized() {
    let refused = Arc::new(Mutex::new(None));
    let (handle, store_handle_id) = load_failing_handle(
        "commit-branch-latest-refused",
        Partition::from([0x57u8; 16]),
        refused.clone(),
        StoreError::from(NotAuthorized),
    )
    .await;
    let (branch, first) = commit_on_new_branch(handle, 45).await;
    add_file(handle, 2, "b.bin", 0x84).await;
    *refused.lock().unwrap() = Some(branch_key(handle, branch::LATEST, branch));

    let outcome = run_commit(handle, 46).await;

    assert_committed_nothing(
        handle,
        first,
        outcome,
        46,
        (NotAuthorized::FFI_CODE, LoreErrorCode::NotAuthorized),
    );
    *refused.lock().unwrap() = None;
    let (status, events) = run_commit(handle, 47).await;
    assert_eq!(status, 0, "the handle still commits, got {events:?}");

    release(handle, store_handle_id);
}

/// A commit whose write of the branch's latest history fails after the latest moved reports the
/// new revision as any successful commit does. The handle is left on that revision with nothing
/// staged, and the next commit on it succeeds.
#[tokio::test]
async fn a_commit_whose_latest_history_write_fails_reports_the_new_revision() {
    let repository = Partition::from([0x55u8; 16]);
    let store = in_memory_for_tests("commit-history-write-fails").await;
    let branch = Context::from(uuid::Uuid::now_v7());
    let history_key = branch::mutable_key(
        local_read_context(&store, repository).salt(),
        branch::LATEST_HISTORY,
        repository,
        branch,
    )
    .0;
    let armed = Arc::new(AtomicBool::new(false));
    let refuses = armed.clone();
    let store_handle = handle_failing(&store, move |call, key, _| {
        call == StoreCall::Store && key == history_key && refuses.load(AtomicOrdering::SeqCst)
    });
    let handle = load_tree(store_handle, repository).await;
    add_file(handle, 1, "a.bin", 0x11).await;
    set_branch(handle, branch).await;
    let (first_status, first_events) = run_commit(handle, 21).await;
    assert_eq!(first_status, 0, "got {first_events:?}");
    let (first, _, _) = commit_outcome(&first_events, 21);
    add_file(handle, 2, "b.bin", 0x22).await;
    set_message(handle, "recorded with the revision").await;
    armed.store(true, AtomicOrdering::SeqCst);

    let (status, events) = run_commit(handle, 22).await;

    assert_eq!(status, 0, "got {events:?}");
    let (revision, new_tip, code) = commit_outcome(&events, 22);
    assert_eq!(code, LoreErrorCode::None, "got {events:?}");
    assert!(new_tip.is_zero(), "got {events:?}");
    let latest = latest_in(&store, repository, branch)
        .await
        .expect("the branch has a latest");
    assert_ne!(latest, first, "the latest moved to the new revision");
    assert_eq!(revision, latest, "got {events:?}");
    assert!(
        commit_revisions(&events).contains(&(latest, [first, Hash::default()], branch, 2)),
        "got {events:?}"
    );
    assert_eq!(
        published(store_handle.handle_id, repository, latest).await,
        paths(&["a.bin", "b.bin"])
    );
    let state = handle_state(handle);
    assert_eq!(state.revision(), latest);
    assert!(!state.is_dirty());
    assert!(
        listed(handle, ROOT_NODE)
            .await
            .iter()
            .all(|&(_, action)| action == LoreNodeStagedAction::None as u32)
    );
    assert_eq!(pending_metadata_keys(handle), 0);
    assert!(!is_poisoned(handle));
    armed.store(false, AtomicOrdering::SeqCst);
    add_file(handle, 3, "c.bin", 0x33).await;

    let (next_status, next_events) = run_commit(handle, 23).await;

    assert_eq!(next_status, 0, "got {next_events:?}");
    let (next_revision, _, next_code) = commit_outcome(&next_events, 23);
    assert_eq!(next_code, LoreErrorCode::None, "got {next_events:?}");
    assert_eq!(
        latest_in(&store, repository, branch).await,
        Some(next_revision)
    );

    release(handle, store_handle.handle_id);
}
