// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The link entries of `modify` and the entries of `link_update`, which share one implementation:
//! each moves the pin of the linked repository of the link it names, on every mount of it, link
//! node and link list row together, checked against the revisions it moves between and the other
//! entries of its batch.

use std::sync::Arc;
use std::sync::Mutex;

use lore::call::setup_execution;
use lore::interface::LoreGlobalArgs;
use lore::revision_tree::call::emit_batch_complete;
use lore::revision_tree::call::reject_internal;
use lore::revision_tree::call::reject_link;
use lore::revision_tree::call::reject_unreadable;
use lore::revision_tree::call::revision_tree_call;
use lore::revision_tree::commit::LoreRevisionTreeCommitArgs;
use lore::revision_tree::commit::LoreRevisionTreeCommitOptions;
use lore::revision_tree::commit::commit;
use lore::revision_tree::handle as rt_handle;
use lore::revision_tree::handle::LoreRevisionTree;
use lore::revision_tree::handle::RevisionTreeInternal;
use lore::revision_tree::link_update::LoreRevisionTreeLinkUpdateEntry;
use lore::revision_tree::modify::LoreRevisionTreeModifyArgs;
use lore::revision_tree::modify::LoreRevisionTreeModifyEntry;
use lore::revision_tree::modify::ModifyError;
use lore::revision_tree::modify::apply_plan;
use lore::revision_tree::modify::modify;
use lore::revision_tree::modify::plan_entries;
use lore::revision_tree::modify::plan_pins;
use lore::revision_tree::move_node::LoreRevisionTreeMoveArgs;
use lore::revision_tree::move_node::LoreRevisionTreeMoveEntry;
use lore::revision_tree::move_node::move_node;
use lore::storage::handle::LoreStore;
use lore_base::cancellation::CancellationCheck;
use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_base::error::NotAuthorized;
use lore_base::error::NotFound;
use lore_base::error::SlowDown;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_base::types::RepositoryId;
use lore_revision::event::LoreErrorCode;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreNodeStagedAction;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::link::LinkError;
use lore_revision::link::LinkFlags;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::state::LinkPin;
use lore_revision::state::LinkReference;
use lore_revision::state::StateError;

use crate::call::test_support::Recorded;
use crate::call::test_support::complete_statuses;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;
use crate::revision_tree::support::LINKED_TREE;
use crate::revision_tree::support::LinkedRepository;
use crate::revision_tree::support::MODIFY_BATCH_ID;
use crate::revision_tree::support::add_bare_link_node;
use crate::revision_tree::support::add_one;
use crate::revision_tree::support::batch_outcomes;
use crate::revision_tree::support::commit_linked_folders;
use crate::revision_tree::support::commit_linked_repository;
use crate::revision_tree::support::commit_on_new_branch;
use crate::revision_tree::support::fetch_node_info;
use crate::revision_tree::support::handle_state;
use crate::revision_tree::support::link_add_entry;
use crate::revision_tree::support::link_add_one;
use crate::revision_tree::support::link_entry;
use crate::revision_tree::support::link_events;
use crate::revision_tree::support::link_rows;
use crate::revision_tree::support::load_handle;
use crate::revision_tree::support::load_tree;
use crate::revision_tree::support::load_tree_at;
use crate::revision_tree::support::modify_outcomes;
use crate::revision_tree::support::register_link_row;
use crate::revision_tree::support::release;
use crate::revision_tree::support::run_commit;
use crate::revision_tree::support::run_link_list;
use crate::revision_tree::support::run_link_update;
use crate::revision_tree::support::run_modify;
use crate::revision_tree::support::seed;
use crate::revision_tree::support::set_branch;
use crate::revision_tree::support::stored_node;
use crate::revision_tree::support::tree_with_linked;

/// The repository every test links.
const LIB: [u8; 16] = [0x61; 16];

/// The branch the mounts of [`mounted`] follow.
const BRANCH: [u8; 16] = [0xb5; 16];

/// A tree mounting one revision of a linked repository twice, with another revision of it, as
/// [`mounted`] builds it.
struct Mounted {
    handle: LoreRevisionTree,
    store: LoreStore,
    /// The revision the mounts pin, holding the folder `src`.
    first: LinkedRepository,
    /// Another revision, holding the folders `docs` and `src`, so `src` has another node id there.
    second: Hash,
    /// The node id of `src` in `second`.
    second_src: NodeID,
    /// The mount `a`, exposing `src`.
    a: NodeID,
    /// The mount `b`, exposing the whole repository.
    b: NodeID,
}

/// A tree on a new store named `label` mounting the revision `first` of [`LIB`] twice: `a`, added
/// through `link_add`, exposing `src` on [`BRANCH`] with the link flag set, and `b`, added through
/// the add, exposing the whole repository and taking that branch and flag. Where `committed`, the
/// tree is committed and loaded again, so the mounts are links of the loaded revision.
async fn mounted(label: &str, committed: bool) -> Mounted {
    let (handle, store, linked) = tree_with_linked(label, &[LIB]).await;
    let first = linked[0];
    let (second, folders) = commit_linked_folders(store, first.repository, &["docs", "src"]).await;
    assert_ne!(
        folders[1], first.src,
        "src has another node id in the second revision"
    );
    let a = link_add_one(
        handle,
        link_add_entry(
            1,
            ROOT_NODE,
            "a",
            &first,
            (
                BranchId::from(BRANCH),
                LinkFlags::DisableAutoFollow.bits(),
                first.src,
            ),
        ),
    )
    .await;
    let b = add_one(
        handle,
        link_entry(2, ROOT_NODE, "b", (first.repository, first.revision)),
    )
    .await;
    let mut mounted = Mounted {
        handle,
        store,
        first,
        second,
        second_src: folders[1],
        a,
        b,
    };
    if committed {
        set_branch(handle, BranchId::from(uuid::Uuid::now_v7())).await;
        let revision = run_commit(handle, 3).await;
        rt_handle::unregister(handle);
        mounted.handle = load_tree_at(store, Partition::from(LINKED_TREE), revision).await;
    }
    mounted
}

/// The rows of the link list, as [`link_rows`] reads them, that the mounts `a` and `b` of
/// [`mounted`] hold where they pin `revision` with `stored`.
fn mount_rows(
    mounted: &Mounted,
    revision: Hash,
    (branch, flags): (BranchId, u32),
) -> Vec<(RepositoryId, NodeID, Hash, BranchId, u32)> {
    vec![
        (mounted.first.repository, mounted.a, revision, branch, flags),
        (mounted.first.repository, mounted.b, revision, branch, flags),
    ]
}

/// The branch and flags the mounts of [`mounted`] carry.
fn mounted_stored() -> (BranchId, u32) {
    (BranchId::from(BRANCH), LinkFlags::DisableAutoFollow.bits())
}

/// The revision each mount of [`mounted`] pins in its link node, and the node id of the folder it
/// exposes.
async fn mount_targets(mounted: &Mounted) -> [(Hash, NodeID); 2] {
    let a = stored_node(mounted.handle, mounted.a).await;
    let b = stored_node(mounted.handle, mounted.b).await;
    assert_eq!(
        RepositoryId::from(a.address.context),
        mounted.first.repository
    );
    assert_eq!(
        RepositoryId::from(b.address.context),
        mounted.first.repository
    );
    [(a.address.hash, a.child), (b.address.hash, b.child)]
}

/// A modify entry, `entry_id`, moving the link `node_id` to `revision`, keeping its repository.
fn move_entry(entry_id: u64, node_id: NodeID, revision: Hash) -> LoreRevisionTreeModifyEntry {
    LoreRevisionTreeModifyEntry {
        entry_id,
        node_id,
        mode: 0,
        size: 0,
        address: Address {
            hash: revision,
            context: Context::default(),
        },
    }
}

/// A `link_update` entry, `entry_id`, setting `revision`, `branch` and `flags` on the linked
/// repository of the link `node_id`.
fn update_entry(
    entry_id: u64,
    node_id: NodeID,
    revision: Hash,
    (branch, flags): (BranchId, u32),
) -> LoreRevisionTreeLinkUpdateEntry {
    LoreRevisionTreeLinkUpdateEntry {
        entry_id,
        node_id,
        revision,
        branch,
        flags,
    }
}

/// Asserts that `events` and `status` reject the batch for entry `entry_id` alone with `code`, on
/// the entry, the batch terminal and the call.
fn assert_rejected(status: i32, events: &Recorded, entry_id: u64, code: LoreErrorCode) {
    assert_eq!(status, code as i32, "got {events:?}");
    assert_eq!(
        modify_outcomes(events),
        vec![(entry_id, INVALID_NODE, code)],
        "got {events:?}"
    );
    assert_eq!(batch_outcomes(events), vec![(MODIFY_BATCH_ID, code)]);
    assert_eq!(complete_statuses(events), vec![code as i32]);
}

/// Asserts that the mounts of `mounted` still pin `first` with their branch and flag, nodes and
/// rows, after a rejected batch.
async fn assert_unmoved(mounted: &Mounted) {
    assert_eq!(
        link_rows(mounted.handle).await,
        mount_rows(mounted, mounted.first.revision, mounted_stored())
    );
    assert_eq!(
        mount_targets(mounted).await,
        [
            (mounted.first.revision, mounted.first.src),
            (mounted.first.revision, ROOT_NODE)
        ]
    );
}

/// The status of a commit of the tree behind `handle`, on a new branch.
async fn commit_status(handle: LoreRevisionTree) -> i32 {
    set_branch(handle, BranchId::from(uuid::Uuid::now_v7())).await;
    let (sink, callback) = recording_callback();
    let status = commit(
        LoreGlobalArgs::default(),
        LoreRevisionTreeCommitArgs {
            id: 4,
            handle,
            options: LoreRevisionTreeCommitOptions::default(),
        },
        callback,
    )
    .await;
    take_recorded(&sink);
    status
}

/// A modify entry naming a link of the loaded revision moves every mount of its repository, node
/// and row together: each keeps its branch and flag, exposes its folder found again by path in the
/// new revision, and is staged as modified. The link keeps its mode and size whatever the entry
/// gives. The link list reports the move and the commit records it.
#[tokio::test]
async fn a_modified_link_moves_every_mount_of_its_repository_and_the_commit_records_it() {
    let mounted = mounted("link-update-modify", true).await;
    let handle = mounted.handle;
    let before = stored_node(handle, mounted.a).await;
    let entry = LoreRevisionTreeModifyEntry {
        mode: 0o755,
        size: 4096,
        ..move_entry(5, mounted.a, mounted.second)
    };

    let (status, events) = run_modify(handle, vec![entry]).await;

    assert_eq!(status, 0, "the modify succeeds, got {events:?}");
    assert_eq!(
        modify_outcomes(&events),
        vec![(5, mounted.a, LoreErrorCode::None)]
    );
    let moved = mount_rows(&mounted, mounted.second, mounted_stored());
    assert_eq!(link_rows(handle).await, moved);
    assert_eq!(
        mount_targets(&mounted).await,
        [
            (mounted.second, mounted.second_src),
            (mounted.second, ROOT_NODE)
        ]
    );
    for mount in [mounted.a, mounted.b] {
        assert_eq!(
            fetch_node_info(handle, mount).await.staged_action,
            LoreNodeStagedAction::Modify as u32
        );
    }
    let after = stored_node(handle, mounted.a).await;
    assert_eq!((after.mode, after.size), (before.mode, before.size));
    let (status, listed) = run_link_list(handle, 6).await;
    assert_eq!(status, 0);
    let (branch, flags) = mounted_stored();
    assert_eq!(
        link_events(&listed),
        vec![
            (
                6,
                mounted.a,
                mounted.first.repository,
                mounted.second,
                branch,
                flags,
                mounted.second_src,
                LoreErrorCode::None
            ),
            (
                6,
                mounted.b,
                mounted.first.repository,
                mounted.second,
                branch,
                flags,
                ROOT_NODE,
                LoreErrorCode::None
            ),
        ]
    );

    let committed = run_commit(handle, 7).await;
    let reloaded = load_tree_at(mounted.store, Partition::from(LINKED_TREE), committed).await;
    assert_eq!(
        link_rows(reloaded).await,
        moved,
        "the commit records the rows"
    );
    let a = stored_node(reloaded, mounted.a).await;
    assert_eq!(
        (a.address.hash, a.child),
        (mounted.second, mounted.second_src),
        "the commit records the link node"
    );
    rt_handle::unregister(reloaded);
    release(handle, mounted.store.handle_id);
}

/// A modify moving a link of the loaded revision to the revision it pins, and a link update giving
/// the pin, branch and flags its repository holds, succeed and leave every mount unstaged and as
/// it is.
#[tokio::test]
async fn a_link_entry_giving_the_pin_its_repository_holds_changes_nothing() {
    let mounted = mounted("link-update-same-pin", true).await;
    let handle = mounted.handle;

    let (status, events) = run_modify(
        handle,
        vec![move_entry(1, mounted.b, mounted.first.revision)],
    )
    .await;
    assert_eq!(status, 0, "got {events:?}");
    let (status, events) = run_link_update(
        handle,
        vec![update_entry(
            2,
            mounted.a,
            mounted.first.revision,
            mounted_stored(),
        )],
    )
    .await;
    assert_eq!(status, 0, "got {events:?}");

    for mount in [mounted.a, mounted.b] {
        assert_eq!(
            fetch_node_info(handle, mount).await.staged_action,
            LoreNodeStagedAction::None as u32
        );
    }
    assert_unmoved(&mounted).await;
    release(handle, mounted.store.handle_id);
}

/// A link added through the handle stays staged as added when its pin moves.
#[tokio::test]
async fn a_link_added_through_the_handle_stays_an_addition_when_its_pin_moves() {
    let mounted = mounted("link-update-added", false).await;
    let handle = mounted.handle;

    let (status, events) = run_modify(handle, vec![move_entry(2, mounted.b, mounted.second)]).await;
    assert_eq!(status, 0, "got {events:?}");
    for mount in [mounted.a, mounted.b] {
        assert_eq!(
            fetch_node_info(handle, mount).await.staged_action,
            LoreNodeStagedAction::Add as u32
        );
    }
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, mounted.second, mounted_stored())
    );
    release(handle, mounted.store.handle_id);
}

/// A link of the loaded revision moved through the handle stays staged as moved when its pin
/// moves.
#[tokio::test]
async fn a_link_moved_through_the_handle_stays_a_move_when_its_pin_moves() {
    let mounted = mounted("link-update-moved", true).await;
    let handle = mounted.handle;
    let status = move_node(
        LoreGlobalArgs::default(),
        LoreRevisionTreeMoveArgs {
            batch_id: 1,
            handle,
            entries: LoreArray::from_vec(vec![LoreRevisionTreeMoveEntry {
                entry_id: 1,
                node_id: mounted.a,
                destination_parent_id: ROOT_NODE,
                dst_name: LoreString::from_str("moved"),
            }]),
        },
        None,
    )
    .await;
    assert_eq!(status, 0, "the move of the link succeeds");

    let (status, events) = run_modify(handle, vec![move_entry(2, mounted.a, mounted.second)]).await;

    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        fetch_node_info(handle, mounted.a).await.staged_action,
        LoreNodeStagedAction::Move as u32
    );
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, mounted.second, mounted_stored())
    );
    release(handle, mounted.store.handle_id);
}

/// `link_update` sets the revision, the branch and the flags its entry gives on every mount of the
/// repository of the link it names, each exposing its folder found again in the new revision.
#[tokio::test]
async fn link_update_sets_revision_branch_and_flags_on_every_mount() {
    let mounted = mounted("link-update-sets", true).await;
    let handle = mounted.handle;
    let stored = (BranchId::default(), LinkFlags::NoFlags.bits());

    let (status, events) = run_link_update(
        handle,
        vec![update_entry(3, mounted.b, mounted.second, stored)],
    )
    .await;

    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        modify_outcomes(&events),
        vec![(3, mounted.b, LoreErrorCode::None)]
    );
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, mounted.second, stored)
    );
    assert_eq!(
        mount_targets(&mounted).await,
        [
            (mounted.second, mounted.second_src),
            (mounted.second, ROOT_NODE)
        ]
    );
    release(handle, mounted.store.handle_id);
}

/// A `link_update` changing the branch and flags alone stages every mount as modified, each keeping
/// its pin, and a commit with no metadata records the change.
#[tokio::test]
async fn a_link_update_of_the_branch_and_flags_alone_stages_every_mount() {
    let mounted = mounted("link-update-branch-alone", true).await;
    let handle = mounted.handle;
    let stored = (BranchId::default(), LinkFlags::NoFlags.bits());

    let (status, events) = run_link_update(
        handle,
        vec![update_entry(3, mounted.b, mounted.first.revision, stored)],
    )
    .await;

    assert_eq!(status, 0, "got {events:?}");
    for mount in [mounted.a, mounted.b] {
        assert_eq!(
            fetch_node_info(handle, mount).await.staged_action,
            LoreNodeStagedAction::Modify as u32
        );
    }
    assert_eq!(
        mount_targets(&mounted).await,
        [
            (mounted.first.revision, mounted.first.src),
            (mounted.first.revision, ROOT_NODE)
        ]
    );
    let updated = mount_rows(&mounted, mounted.first.revision, stored);
    let committed = run_commit(handle, 4).await;
    let reloaded = load_tree_at(mounted.store, Partition::from(LINKED_TREE), committed).await;
    assert_eq!(
        link_rows(reloaded).await,
        updated,
        "the commit records the branch and flags"
    );
    rt_handle::unregister(reloaded);
    release(handle, mounted.store.handle_id);
}

/// Entries naming mounts of one repository with one revision, and one branch and flags where they
/// give them, are applied once, each reporting its own success; entries giving other values reject
/// the batch.
#[tokio::test]
async fn entries_reaching_one_repository_must_give_one_pin() {
    let mounted = mounted("link-update-one-pin", true).await;
    let handle = mounted.handle;
    let (third, _) = commit_linked_folders(mounted.store, mounted.first.repository, &["src"]).await;

    let (status, events) = run_modify(
        handle,
        vec![
            move_entry(1, mounted.a, mounted.second),
            move_entry(2, mounted.b, third),
        ],
    )
    .await;
    assert_rejected(status, &events, 2, LoreErrorCode::InvalidArguments);
    assert_unmoved(&mounted).await;

    let other = (BranchId::default(), LinkFlags::DisableAutoFollow.bits());
    let (status, events) = run_link_update(
        handle,
        vec![
            update_entry(3, mounted.a, mounted.second, mounted_stored()),
            update_entry(4, mounted.b, mounted.second, other),
        ],
    )
    .await;
    assert_rejected(status, &events, 4, LoreErrorCode::InvalidArguments);
    assert_unmoved(&mounted).await;

    let (branch, _) = mounted_stored();
    let (status, events) = run_link_update(
        handle,
        vec![
            update_entry(9, mounted.a, mounted.second, mounted_stored()),
            update_entry(10, mounted.b, mounted.second, (branch, 0)),
        ],
    )
    .await;
    assert_rejected(status, &events, 10, LoreErrorCode::InvalidArguments);
    assert_unmoved(&mounted).await;

    let (status, events) = run_modify(
        handle,
        vec![
            move_entry(5, mounted.a, mounted.second),
            move_entry(6, mounted.b, mounted.second),
        ],
    )
    .await;
    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        modify_outcomes(&events),
        vec![
            (5, mounted.a, LoreErrorCode::None),
            (6, mounted.b, LoreErrorCode::None)
        ]
    );
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, mounted.second, mounted_stored())
    );

    let (status, events) = run_link_update(
        handle,
        vec![
            update_entry(7, mounted.a, third, other),
            update_entry(8, mounted.b, third, other),
        ],
    )
    .await;
    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        modify_outcomes(&events),
        vec![
            (7, mounted.a, LoreErrorCode::None),
            (8, mounted.b, LoreErrorCode::None)
        ]
    );
    assert_eq!(link_rows(handle).await, mount_rows(&mounted, third, other));
    release(handle, mounted.store.handle_id);
}

/// A link node with no row in the link list, as a writer that keeps no link list leaves it, is
/// rejected by both calls, alone and after an entry that moves a mount of its repository, and the
/// node keeps its pin.
#[tokio::test]
async fn a_link_with_no_row_is_rejected() {
    let mounted = mounted("link-update-no-row", false).await;
    let handle = mounted.handle;
    let bare = add_bare_link_node(
        handle,
        ROOT_NODE,
        "bare",
        (mounted.first.repository, mounted.first.revision, ROOT_NODE),
    )
    .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, bare, mounted.second)]).await;
    assert_rejected(status, &events, 1, LoreErrorCode::InvalidArguments);
    let (status, events) = run_link_update(
        handle,
        vec![update_entry(2, bare, mounted.second, mounted_stored())],
    )
    .await;
    assert_rejected(status, &events, 2, LoreErrorCode::InvalidArguments);
    let (status, events) = run_modify(
        handle,
        vec![
            move_entry(3, mounted.a, mounted.second),
            move_entry(4, bare, mounted.second),
        ],
    )
    .await;
    assert_rejected(status, &events, 4, LoreErrorCode::InvalidArguments);

    assert_eq!(
        stored_node(handle, bare).await.address.hash,
        mounted.first.revision
    );
    assert_unmoved(&mounted).await;
    release(handle, mounted.store.handle_id);
}

/// The fields of a link entry are checked: an address naming another repository than the link's,
/// a revision the store does not hold, a mode setting a bit reserved for Lore, link flags holding a
/// bit that is not a link flag, and a `link_update` naming a file each reject the batch, and
/// nothing moves. An address naming the link's own repository moves the pin.
#[tokio::test]
async fn a_link_entry_with_a_bad_field_is_rejected() {
    let mounted = mounted("link-update-fields", false).await;
    let handle = mounted.handle;
    let file = seed(handle, ROOT_NODE, "file", LoreNodeType::File).await;

    let mut other_repository = move_entry(2, mounted.a, mounted.second);
    other_repository.address.context = Context::from(RepositoryId::from([0x62u8; 16]));
    let (status, events) = run_modify(handle, vec![other_repository]).await;
    assert_rejected(status, &events, 2, LoreErrorCode::InvalidArguments);

    let mut unheld_revision = move_entry(3, mounted.a, Hash::from_u64(77));
    unheld_revision.address.context = Context::from(mounted.first.repository);
    let (status, events) = run_modify(handle, vec![unheld_revision]).await;
    assert_rejected(status, &events, 3, LoreErrorCode::InvalidArguments);

    let mut reserved_mode = move_entry(7, mounted.a, mounted.second);
    reserved_mode.mode = 0x2000;
    let (status, events) = run_modify(handle, vec![reserved_mode]).await;
    assert_rejected(status, &events, 7, LoreErrorCode::InvalidArguments);

    let (status, events) = run_link_update(
        handle,
        vec![update_entry(
            4,
            mounted.a,
            mounted.second,
            (BranchId::from(BRANCH), 0b10),
        )],
    )
    .await;
    assert_rejected(status, &events, 4, LoreErrorCode::InvalidArguments);

    let (status, events) = run_link_update(
        handle,
        vec![update_entry(5, file, mounted.second, mounted_stored())],
    )
    .await;
    assert_rejected(status, &events, 5, LoreErrorCode::InvalidArguments);

    assert_unmoved(&mounted).await;
    let mut own_repository = move_entry(6, mounted.a, mounted.second);
    own_repository.address.context = Context::from(mounted.first.repository);
    let (status, events) = run_modify(handle, vec![own_repository]).await;
    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, mounted.second, mounted_stored())
    );
    release(handle, mounted.store.handle_id);
}

/// The zero revision rejects the batch, even for a repository whose one mount exposes its root,
/// which any revision holds, and the mount keeps its pin.
#[tokio::test]
async fn a_move_to_the_zero_revision_is_rejected() {
    let (handle, store, linked) = tree_with_linked("link-update-zero", &[LIB]).await;
    let lib = linked[0];
    let only = add_one(
        handle,
        link_entry(1, ROOT_NODE, "only", (lib.repository, lib.revision)),
    )
    .await;

    let (status, events) = run_modify(handle, vec![move_entry(2, only, Hash::default())]).await;

    assert_rejected(status, &events, 2, LoreErrorCode::InvalidArguments);
    assert_eq!(stored_node(handle, only).await.address.hash, lib.revision);
    release(handle, store.handle_id);
}

/// A revision that does not hold the folder a mount exposes at its path rejects the batch, and no
/// mount moves, not even one exposing the whole repository.
#[tokio::test]
async fn a_folder_missing_in_the_new_revision_is_rejected() {
    let mounted = mounted("link-update-missing", true).await;
    let handle = mounted.handle;
    let (third, _) =
        commit_linked_folders(mounted.store, mounted.first.repository, &["docs"]).await;

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.b, third)]).await;

    assert_rejected(status, &events, 1, LoreErrorCode::InvalidArguments);
    assert_unmoved(&mounted).await;
    release(handle, mounted.store.handle_id);
}

/// A revision that holds a file at the path of the folder a mount exposes rejects the batch, and
/// no mount moves.
#[tokio::test]
async fn a_file_where_a_mounted_folder_was_is_rejected() {
    let mounted = mounted("link-update-file", true).await;
    let handle = mounted.handle;
    let linked = load_tree(mounted.store, mounted.first.repository).await;
    seed(linked, ROOT_NODE, "src", LoreNodeType::File).await;
    let third = commit_on_new_branch(linked).await;
    rt_handle::unregister(linked);

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.b, third)]).await;

    assert_rejected(status, &events, 1, LoreErrorCode::InvalidArguments);
    assert_unmoved(&mounted).await;
    release(handle, mounted.store.handle_id);
}

/// A mount pinning a revision the store does not hold, which the move reads to find the folder the
/// mount exposes, rejects the batch with `INVALID_ARGUMENTS`, and no mount moves.
#[tokio::test]
async fn a_mount_pinning_a_revision_the_store_does_not_hold_is_rejected() {
    let mounted = mounted("link-update-unheld-pin", false).await;
    let handle = mounted.handle;
    let unheld = Hash::from_u64(77);
    let c = add_bare_link_node(
        handle,
        ROOT_NODE,
        "c",
        (mounted.first.repository, unheld, ROOT_NODE),
    )
    .await;
    register_link_row(
        handle,
        c,
        (mounted.first.repository, unheld, BranchId::from(BRANCH)),
        LinkFlags::DisableAutoFollow,
    )
    .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.a, mounted.second)]).await;

    assert_rejected(status, &events, 1, LoreErrorCode::InvalidArguments);
    assert_eq!(
        mount_targets(&mounted).await,
        [
            (mounted.first.revision, mounted.first.src),
            (mounted.first.revision, ROOT_NODE)
        ]
    );
    assert_eq!(stored_node(handle, c).await.address.hash, unheld);
    release(handle, mounted.store.handle_id);
}

/// A mount whose link node exposes a file of the revision it pins, which the move cannot carry by
/// path, rejects the batch with `NODE_NOT_FOUND` on the entry and `INTERNAL` on the batch and the
/// call, and no mount moves.
#[tokio::test]
async fn a_mount_exposing_no_folder_of_the_revision_it_pins_is_rejected() {
    let mounted = mounted("link-update-file-mount", false).await;
    let handle = mounted.handle;
    let first = mounted.first;
    let c = add_bare_link_node(
        handle,
        ROOT_NODE,
        "c",
        (first.repository, first.revision, first.readme),
    )
    .await;
    register_link_row(
        handle,
        c,
        (first.repository, first.revision, BranchId::from(BRANCH)),
        LinkFlags::DisableAutoFollow,
    )
    .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.a, mounted.second)]).await;

    assert_eq!(status, LoreErrorCode::Internal as i32, "got {events:?}");
    assert_eq!(
        modify_outcomes(&events),
        vec![(1, INVALID_NODE, LoreErrorCode::NodeNotFound)]
    );
    assert_eq!(
        batch_outcomes(&events),
        vec![(MODIFY_BATCH_ID, LoreErrorCode::Internal)]
    );
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (first.revision, ROOT_NODE)]
    );
    let kept = stored_node(handle, c).await;
    assert_eq!(
        (kept.address.hash, kept.child),
        (first.revision, first.readme)
    );
    release(handle, mounted.store.handle_id);
}

/// A mount whose link node pins another revision than its row, as a row write that failed after
/// its node moved leaves it, takes the new pin in its node where its row holds it already.
#[tokio::test]
async fn a_mount_whose_row_holds_the_new_pin_moves_its_node() {
    let mounted = mounted("link-update-row-ahead", false).await;
    let handle = mounted.handle;
    let first = mounted.first;
    let c = add_bare_link_node(
        handle,
        ROOT_NODE,
        "c",
        (first.repository, first.revision, first.src),
    )
    .await;
    register_link_row(
        handle,
        c,
        (first.repository, mounted.second, BranchId::from(BRANCH)),
        LinkFlags::DisableAutoFollow,
    )
    .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.a, mounted.second)]).await;

    assert_eq!(status, 0, "got {events:?}");
    let moved = stored_node(handle, c).await;
    assert_eq!(
        (moved.address.hash, moved.child),
        (mounted.second, mounted.second_src)
    );
    let (branch, flags) = mounted_stored();
    let mut rows = mount_rows(&mounted, mounted.second, mounted_stored());
    rows.push((first.repository, c, mounted.second, branch, flags));
    assert_eq!(link_rows(handle).await, rows);
    release(handle, mounted.store.handle_id);
}

/// A link of the tree's own repository, as a revision written without the link checks can hold
/// one, rejects the batch, even moving to a revision of that repository that links nothing.
#[tokio::test]
async fn a_link_of_the_trees_own_repository_is_rejected() {
    let (handle, store) = load_handle("link-update-own", Partition::from(LINKED_TREE)).await;
    let own = commit_linked_repository(
        LoreStore { handle_id: store },
        RepositoryId::from(LINKED_TREE),
    )
    .await;
    let link = add_bare_link_node(
        handle,
        ROOT_NODE,
        "own",
        (own.repository, own.revision, ROOT_NODE),
    )
    .await;
    register_link_row(
        handle,
        link,
        (own.repository, own.revision, BranchId::default()),
        LinkFlags::NoFlags,
    )
    .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, link, own.revision)]).await;

    assert_rejected(status, &events, 1, LoreErrorCode::InvalidArguments);
    release(handle, store);
}

/// A revision that links the tree's own repository would link it into itself, and rejects the
/// batch.
#[tokio::test]
async fn a_revision_linking_the_trees_repository_is_rejected() {
    let mounted = mounted("link-update-cycle", false).await;
    let handle = mounted.handle;
    let own = commit_linked_repository(mounted.store, RepositoryId::from(LINKED_TREE)).await;
    let holder = load_tree_at(
        mounted.store,
        mounted.first.repository,
        mounted.first.revision,
    )
    .await;
    link_add_one(
        holder,
        link_add_entry(
            1,
            ROOT_NODE,
            "back",
            &own,
            (BranchId::default(), 0, ROOT_NODE),
        ),
    )
    .await;
    let cycling = run_commit(holder, 2).await;
    rt_handle::unregister(holder);

    let (status, events) = run_link_update(
        handle,
        vec![update_entry(3, mounted.a, cycling, mounted_stored())],
    )
    .await;

    assert_rejected(status, &events, 3, LoreErrorCode::InvalidArguments);
    assert_unmoved(&mounted).await;
    release(handle, mounted.store.handle_id);
}

/// A row of the link list whose node is not a link is no mount: it keeps its pin while the mounts
/// move, and the commit then fails, as it reports rows of one repository that disagree.
#[tokio::test]
async fn a_row_whose_node_is_not_a_link_keeps_its_pin_and_fails_the_commit() {
    let mounted = mounted("link-update-stale-row", false).await;
    let handle = mounted.handle;
    let file = seed(handle, ROOT_NODE, "file", LoreNodeType::File).await;
    let (branch, _) = mounted_stored();
    register_link_row(
        handle,
        file,
        (mounted.first.repository, mounted.first.revision, branch),
        LinkFlags::DisableAutoFollow,
    )
    .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.a, mounted.second)]).await;

    assert_eq!(status, 0, "got {events:?}");
    let mut rows = mount_rows(&mounted, mounted.second, mounted_stored());
    rows.push((
        mounted.first.repository,
        file,
        mounted.first.revision,
        branch,
        LinkFlags::DisableAutoFollow.bits(),
    ));
    assert_eq!(
        link_rows(handle).await,
        rows,
        "the mounts move and the row keeps its pin"
    );
    assert_eq!(
        commit_status(handle).await,
        LoreErrorCode::Internal as i32,
        "the commit refuses the rows that disagree"
    );
    release(handle, mounted.store.handle_id);
}

/// Where the mounts of a repository disagree on their branch, as a revision written by an earlier
/// release can hold them, a modify moves each keeping its own branch, and a link update sets one
/// branch on every mount.
#[tokio::test]
async fn mounts_that_disagree_on_their_branch_keep_it_on_a_modify_and_take_one_on_a_link_update() {
    let mounted = mounted("link-update-disagree", false).await;
    let handle = mounted.handle;
    let (b, first) = (mounted.b, mounted.first);
    let other = BranchId::from([0xc4u8; 16]);
    let (state, context) = handle_state(handle);
    LORE_CONTEXT
        .scope(
            setup_execution(LoreGlobalArgs::default(), None),
            async move {
                state
                    .link_update(context, first.repository, other, first.revision, b)
                    .await
                    .expect("the row is updated");
            },
        )
        .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.a, mounted.second)]).await;

    assert_eq!(status, 0, "got {events:?}");
    let (branch, flags) = mounted_stored();
    assert_eq!(
        link_rows(handle).await,
        vec![
            (first.repository, mounted.a, mounted.second, branch, flags),
            (first.repository, b, mounted.second, other, flags),
        ]
    );
    let (status, events) = run_link_update(
        handle,
        vec![update_entry(2, b, first.revision, mounted_stored())],
    )
    .await;
    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, first.revision, mounted_stored())
    );
    release(handle, mounted.store.handle_id);
}

/// Mounts of one repository pinning different revisions, as a revision written before every mount
/// of a repository shared one pin may hold them, each find their folder by its path in the revision
/// they pin, and a modify moves every one of them to the new revision.
#[tokio::test]
async fn mounts_pinning_different_revisions_each_carry_their_folder_from_the_revision_they_pin() {
    let mounted = mounted("link-update-two-revisions", false).await;
    let handle = mounted.handle;
    let (b, first) = (mounted.b, mounted.first);
    let (second, second_src) = (mounted.second, mounted.second_src);
    let (third, folders) =
        commit_linked_folders(mounted.store, first.repository, &["docs", "lib", "src"]).await;
    let third_src = folders[2];
    assert!(
        third_src != first.src && third_src != second_src,
        "src has another node id in each revision"
    );
    let (state, context) = handle_state(handle);
    LORE_CONTEXT
        .scope(
            setup_execution(LoreGlobalArgs::default(), None),
            async move {
                state
                    .node_set_link_target(
                        &context,
                        b,
                        LinkPin::Whole {
                            address: Address {
                                hash: second,
                                context: Context::from(first.repository),
                            },
                            child: second_src,
                        },
                    )
                    .await
                    .expect("the target is set");
                state
                    .link_update(context, first.repository, BranchId::from(BRANCH), second, b)
                    .await
                    .expect("the row is updated");
            },
        )
        .await;

    let (status, events) = run_modify(handle, vec![move_entry(1, mounted.a, third)]).await;

    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        mount_targets(&mounted).await,
        [(third, third_src), (third, third_src)]
    );
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, third, mounted_stored())
    );
    release(handle, mounted.store.handle_id);
}

/// A link entry its checks reject rejects a modify before any file entry of it is rewritten, and
/// file entries and link entries of one modify that pass apply together.
#[tokio::test]
async fn a_modify_rewrites_files_and_moves_pins_in_one_batch() {
    let mounted = mounted("link-update-mixed", false).await;
    let handle = mounted.handle;
    let file = seed(handle, ROOT_NODE, "file", LoreNodeType::File).await;
    let rewrite = LoreRevisionTreeModifyEntry {
        entry_id: 1,
        node_id: file,
        mode: 0o600,
        size: 4096,
        address: Address {
            hash: Hash::from_u64(9),
            context: Context::default(),
        },
    };
    let seeded = stored_node(handle, file).await;

    let (status, events) = run_modify(
        handle,
        vec![rewrite, move_entry(2, mounted.a, Hash::default())],
    )
    .await;

    assert_rejected(status, &events, 2, LoreErrorCode::InvalidArguments);
    let kept = stored_node(handle, file).await;
    assert_eq!(
        (kept.mode, kept.size, kept.address),
        (seeded.mode, seeded.size, seeded.address),
        "the file entry is not rewritten"
    );
    assert_unmoved(&mounted).await;

    let (status, events) = run_modify(
        handle,
        vec![rewrite, move_entry(2, mounted.a, mounted.second)],
    )
    .await;

    assert_eq!(status, 0, "got {events:?}");
    let mut outcomes = modify_outcomes(&events);
    outcomes.sort_unstable_by_key(|(entry_id, ..)| *entry_id);
    assert_eq!(
        outcomes,
        vec![
            (1, file, LoreErrorCode::None),
            (2, mounted.a, LoreErrorCode::None)
        ]
    );
    assert_eq!(stored_node(handle, file).await.size, 4096);
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, mounted.second, mounted_stored())
    );
    release(handle, mounted.store.handle_id);
}

/// A `link_update` on an unknown handle completes with `INVALID_ARGUMENTS` and the batch terminal,
/// and an empty one succeeds.
#[tokio::test]
async fn link_update_on_an_unknown_handle_fails_and_an_empty_one_succeeds() {
    let (status, events) = run_link_update(
        LoreRevisionTree::INVALID,
        vec![update_entry(1, 1, Hash::from_u64(1), mounted_stored())],
    )
    .await;
    assert_eq!(status, LoreErrorCode::InvalidArguments as i32);
    assert!(modify_outcomes(&events).is_empty());
    assert_eq!(
        batch_outcomes(&events),
        vec![(MODIFY_BATCH_ID, LoreErrorCode::InvalidArguments)]
    );

    let mounted = mounted("link-update-empty", false).await;
    let (status, events) = run_link_update(mounted.handle, Vec::new()).await;
    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        batch_outcomes(&events),
        vec![(MODIFY_BATCH_ID, LoreErrorCode::None)]
    );
    release(mounted.handle, mounted.store.handle_id);
}

/// Runs `reject`, a rejection of the modify's entry at batch index 3, reporting through the
/// closure it is given, in a call's context, completes the call with the error it answers, and
/// answers the code the call completes with and each code reported for the entry.
async fn modify_rejection_codes(
    reject: impl FnOnce(&dyn Fn(LoreErrorCode)) -> ModifyError,
) -> (LoreErrorCode, Vec<LoreErrorCode>) {
    let (_, callback) = recording_callback();
    let execution = setup_execution(LoreGlobalArgs::default(), callback);
    let reported = Mutex::new(Vec::new());
    let report = |code| reported.lock().unwrap().push(code);
    let error = LORE_CONTEXT
        .scope(execution.clone(), async { reject(&report) })
        .await;
    let status = execution
        .dispatcher
        .complete_result(Err::<(), _>(error))
        .await;
    (
        LoreErrorCode::from_ffi_code(status),
        reported.into_inner().unwrap(),
    )
}

/// The link checks of a pin move reject with the codes the add's do: a revision the store does not
/// hold, and a link refused as linking a repository into itself, `INVALID_ARGUMENTS` on the entry
/// and the call; a read failing otherwise its own code on the entry, and `SLOW_DOWN` or `INTERNAL`
/// on the call; a read answering `CANCELLED` nothing on the entry and `CANCELLED` on the call.
#[tokio::test]
async fn a_refused_pin_move_rejects_with_the_code_its_read_decides() {
    for (error, entry, call) in [
        (
            StateError::from(NotFound),
            LoreErrorCode::InvalidArguments,
            LoreErrorCode::InvalidArguments,
        ),
        (
            StateError::from(SlowDown),
            LoreErrorCode::SlowDown,
            LoreErrorCode::SlowDown,
        ),
        (
            StateError::from(NotAuthorized),
            LoreErrorCode::NotAuthorized,
            LoreErrorCode::Internal,
        ),
    ] {
        let described = error.to_string();
        let codes = modify_rejection_codes(|report| {
            reject_unreadable(
                report,
                3,
                error,
                "read the revision the entry moves the link to",
            )
        })
        .await;
        assert_eq!(codes, (call, vec![entry]), "{described}");
    }
    let codes = modify_rejection_codes(|report| {
        reject_internal(report, 3, StateError::from(Cancelled), "read a link node")
    })
    .await;
    assert_eq!(codes, (LoreErrorCode::Cancelled, Vec::new()));
    let refused = LinkError::from(InvalidArguments {
        reason: "a cycle".into(),
    });
    let codes = modify_rejection_codes(|report| reject_link(report, 3, refused)).await;
    assert_eq!(
        codes,
        (
            LoreErrorCode::InvalidArguments,
            vec![LoreErrorCode::InvalidArguments]
        )
    );
}

/// Runs a modify of `entries` on the tree of `handle`, with `step` run on the tree after the checks
/// and before the apply, and answers the call's status and events.
async fn modify_with_step_after_the_checks(
    handle: LoreRevisionTree,
    entries: Vec<LoreRevisionTreeModifyEntry>,
    step: impl AsyncFnOnce(Arc<RevisionTreeInternal>) + 'static,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = revision_tree_call(
        LoreGlobalArgs::default(),
        callback,
        handle,
        MODIFY_BATCH_ID,
        modify,
        |_: &u64| {},
        async move |internal: Arc<RevisionTreeInternal>, batch_id: u64| {
            let args = LoreRevisionTreeModifyArgs {
                entries: LoreArray::from_vec(entries),
                ..Default::default()
            };
            let plan = plan_entries(
                &internal.state_for_tests(),
                &internal.repository_context,
                &args,
                &CancellationCheck::current(),
            )
            .await?;
            step(internal.clone()).await;
            let result = apply_plan(
                &internal,
                internal.claim_shared().await,
                internal.repository_context.clone(),
                &CancellationCheck::current(),
                plan,
            )
            .await;
            emit_batch_complete(batch_id, LoreErrorCode::of(&result));
            result
        },
    )
    .await;
    (status, take_recorded(&sink))
}

/// Runs a modify moving the mount `a` of `mounted` to `second`, with `step` run on the tree after
/// the checks and before the apply ([`modify_with_step_after_the_checks`]).
async fn move_with_step_after_the_checks(
    mounted: &Mounted,
    step: impl AsyncFnOnce(Arc<RevisionTreeInternal>) + 'static,
) -> (i32, Recorded) {
    let entries = vec![move_entry(1, mounted.a, mounted.second)];
    modify_with_step_after_the_checks(mounted.handle, entries, step).await
}

/// Asserts that `status` and `events` fail the move of [`move_with_step_after_the_checks`] after its
/// checks with `SLOW_DOWN`: its entry, the batch and the call.
fn assert_failed_after_the_checks(status: i32, events: &Recorded) {
    assert_eq!(status, LoreErrorCode::SlowDown as i32, "got {events:?}");
    assert_eq!(
        modify_outcomes(events),
        vec![(1, INVALID_NODE, LoreErrorCode::SlowDown)]
    );
    assert_eq!(
        batch_outcomes(events),
        vec![(MODIFY_BATCH_ID, LoreErrorCode::SlowDown)]
    );
}

/// A mount staged for deletion between the checks and the move fails the move of its repository
/// before any mount of it moves: the entry and the call report `SLOW_DOWN`, and the mount stays
/// staged for deletion with its pin, where a move would have taken the deletion off it.
#[tokio::test]
async fn a_mount_deleted_after_the_checks_fails_the_move_and_stays_deleted() {
    let mounted = mounted("link-update-deleted-after", true).await;
    let handle = mounted.handle;
    let b = mounted.b;
    let (status, events) = move_with_step_after_the_checks(&mounted, async move |internal| {
        internal
            .state_for_tests()
            .node_delete(internal.repository_context.clone(), b)
            .await
            .expect("the delete stages");
    })
    .await;

    assert_failed_after_the_checks(status, &events);
    let deleted = stored_node(handle, b).await;
    assert!(
        deleted.is_staged_delete(),
        "the mount stays staged for deletion"
    );
    assert_eq!(
        mount_targets(&mounted).await,
        [
            (mounted.first.revision, mounted.first.src),
            (mounted.first.revision, ROOT_NODE)
        ],
        "no mount moves"
    );
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, mounted.first.revision, mounted_stored()),
        "every mount keeps its row"
    );
    release(handle, mounted.store.handle_id);
}

/// A mount of the repository added after the checks fails the move of its repository before any
/// mount moves, and keeps its pin and row.
#[tokio::test]
async fn a_mount_added_after_the_checks_fails_the_move_and_keeps_its_pin() {
    let mounted = mounted("link-update-added-after", true).await;
    let handle = mounted.handle;
    let first = mounted.first;
    let (status, events) = move_with_step_after_the_checks(&mounted, async move |_| {
        let added = add_bare_link_node(
            handle,
            ROOT_NODE,
            "c",
            (first.repository, first.revision, ROOT_NODE),
        )
        .await;
        register_link_row(
            handle,
            added,
            (first.repository, first.revision, BranchId::from(BRANCH)),
            LinkFlags::DisableAutoFollow,
        )
        .await;
    })
    .await;

    assert_failed_after_the_checks(status, &events);
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (first.revision, ROOT_NODE)],
        "no mount moves"
    );
    let rows = link_rows(handle).await;
    assert_eq!(rows.len(), 3, "got {rows:?}");
    assert_eq!(
        rows[..2],
        mount_rows(&mounted, first.revision, mounted_stored()),
        "every mount keeps its row"
    );
    let added = rows[2].1;
    let (branch, flags) = mounted_stored();
    assert_eq!(
        rows[2],
        (first.repository, added, first.revision, branch, flags)
    );
    let node = stored_node(handle, added).await;
    assert_eq!(
        (node.address.hash, node.child),
        (first.revision, ROOT_NODE),
        "the added mount keeps its pin"
    );
    release(handle, mounted.store.handle_id);
}

/// A mount whose row another call changes after the checks, as a link update setting another
/// branch does, fails the move of its repository before any mount moves, and keeps that row.
#[tokio::test]
async fn a_mount_whose_row_changed_after_the_checks_fails_the_move() {
    let mounted = mounted("link-update-row-changed-after", true).await;
    let handle = mounted.handle;
    let (b, first) = (mounted.b, mounted.first);
    let other = BranchId::from([0xc4u8; 16]);
    let (status, events) = move_with_step_after_the_checks(&mounted, async move |internal| {
        internal
            .state_for_tests()
            .link_update(
                internal.repository_context.clone(),
                first.repository,
                other,
                first.revision,
                b,
            )
            .await
            .expect("the row is updated");
    })
    .await;

    assert_failed_after_the_checks(status, &events);
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (first.revision, ROOT_NODE)],
        "no mount moves"
    );
    let (branch, flags) = mounted_stored();
    assert_eq!(
        link_rows(handle).await,
        vec![
            (first.repository, mounted.a, first.revision, branch, flags),
            (first.repository, b, first.revision, other, flags),
        ],
        "each mount keeps its row"
    );
    release(handle, mounted.store.handle_id);
}

/// A mount whose link flags alone another call changes after the checks fails the move of its
/// repository before any mount moves, and keeps those flags.
#[tokio::test]
async fn a_mount_whose_flags_changed_after_the_checks_fails_the_move() {
    let mounted = mounted("link-update-flags-changed-after", true).await;
    let handle = mounted.handle;
    let (b, first) = (mounted.b, mounted.first);
    let (branch, flags) = mounted_stored();
    let cleared = LinkReference::new(first.repository, branch, first.revision, b, 0);
    let (status, events) = move_with_step_after_the_checks(&mounted, async move |internal| {
        internal
            .state_for_tests()
            .link_register(internal.repository_context.clone(), &[cleared])
            .await
            .expect("the row is registered");
    })
    .await;

    assert_failed_after_the_checks(status, &events);
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (first.revision, ROOT_NODE)],
        "no mount moves"
    );
    assert_eq!(
        link_rows(handle).await,
        vec![
            (first.repository, mounted.a, first.revision, branch, flags),
            (first.repository, b, first.revision, branch, 0),
        ],
        "each mount keeps its row"
    );
    release(handle, mounted.store.handle_id);
}

/// A mount whose row another call moves to another revision after the checks, keeping its branch
/// and flags, fails the move of its repository before any mount moves, and keeps that row.
#[tokio::test]
async fn a_mount_whose_row_revision_changed_after_the_checks_fails_the_move() {
    let mounted = mounted("link-update-row-revision-changed-after", true).await;
    let handle = mounted.handle;
    let (b, first, second) = (mounted.b, mounted.first, mounted.second);
    let (branch, flags) = mounted_stored();
    let (status, events) = move_with_step_after_the_checks(&mounted, async move |internal| {
        internal
            .state_for_tests()
            .link_update(
                internal.repository_context.clone(),
                first.repository,
                BranchId::from(BRANCH),
                second,
                b,
            )
            .await
            .expect("the row is updated");
    })
    .await;

    assert_failed_after_the_checks(status, &events);
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (first.revision, ROOT_NODE)],
        "no mount moves"
    );
    assert_eq!(
        link_rows(handle).await,
        vec![
            (first.repository, mounted.a, first.revision, branch, flags),
            (first.repository, b, second, branch, flags),
        ],
        "each mount keeps its row"
    );
    release(handle, mounted.store.handle_id);
}

/// A mount whose link node another call points at another revision after the checks, exposing the
/// same folder, fails the move of its repository before any mount moves.
#[tokio::test]
async fn a_mount_whose_pinned_revision_changed_after_the_checks_fails_the_move() {
    let mounted = mounted("link-update-pinned-revision-changed-after", true).await;
    let handle = mounted.handle;
    let (b, first, second) = (mounted.b, mounted.first, mounted.second);
    let (status, events) = move_with_step_after_the_checks(&mounted, async move |internal| {
        internal
            .state_for_tests()
            .node_set_link_target(
                &internal.repository_context,
                b,
                LinkPin::Whole {
                    address: Address {
                        hash: second,
                        context: Context::from(first.repository),
                    },
                    child: ROOT_NODE,
                },
            )
            .await
            .expect("the target is set");
    })
    .await;

    assert_failed_after_the_checks(status, &events);
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (second, ROOT_NODE)],
        "no other mount moves"
    );
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, first.revision, mounted_stored()),
        "every mount keeps its row"
    );
    release(handle, mounted.store.handle_id);
}

/// A mount that exposes another folder after the checks, as a mount deleted and restored with
/// another target does, fails the move of its repository before any mount moves.
#[tokio::test]
async fn a_mount_repinned_after_the_checks_fails_the_move() {
    let mounted = mounted("link-update-repinned-after", true).await;
    let handle = mounted.handle;
    let (b, first) = (mounted.b, mounted.first);
    let (status, events) = move_with_step_after_the_checks(&mounted, async move |internal| {
        internal
            .state_for_tests()
            .node_set_link_target(
                &internal.repository_context,
                b,
                LinkPin::Whole {
                    address: Address {
                        hash: first.revision,
                        context: Context::from(first.repository),
                    },
                    child: first.src,
                },
            )
            .await
            .expect("the target is set");
    })
    .await;

    assert_failed_after_the_checks(status, &events);
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (first.revision, first.src)],
        "no mount moves"
    );
    assert_eq!(
        link_rows(handle).await,
        mount_rows(&mounted, first.revision, mounted_stored()),
        "every mount keeps its row"
    );
    release(handle, mounted.store.handle_id);
}

/// A mount changed between the checks and the move fails the move of its repository alone: each
/// entry naming the repository reports `SLOW_DOWN`, the entry naming another repository of the
/// batch moves its pin, and the batch and the call report `SLOW_DOWN`.
#[tokio::test]
async fn a_mount_changed_after_the_checks_fails_only_the_move_of_its_repository() {
    let mounted = mounted("link-update-changed-one-of-two", true).await;
    let handle = mounted.handle;
    let (b, first) = (mounted.b, mounted.first);
    let other = commit_linked_repository(mounted.store, RepositoryId::from([0x62u8; 16])).await;
    let (other_second, _) =
        commit_linked_folders(mounted.store, other.repository, &["docs", "src"]).await;
    let t = add_one(
        handle,
        link_entry(3, ROOT_NODE, "t", (other.repository, other.revision)),
    )
    .await;
    let entries = vec![
        move_entry(1, mounted.a, mounted.second),
        move_entry(2, t, other_second),
        move_entry(4, b, mounted.second),
    ];

    let (status, events) =
        modify_with_step_after_the_checks(handle, entries, async move |internal| {
            internal
                .state_for_tests()
                .node_set_link_target(
                    &internal.repository_context,
                    b,
                    LinkPin::Whole {
                        address: Address {
                            hash: first.revision,
                            context: Context::from(first.repository),
                        },
                        child: first.src,
                    },
                )
                .await
                .expect("the target is set");
        })
        .await;

    assert_eq!(status, LoreErrorCode::SlowDown as i32, "got {events:?}");
    assert_eq!(
        modify_outcomes(&events),
        vec![
            (1, INVALID_NODE, LoreErrorCode::SlowDown),
            (2, t, LoreErrorCode::None),
            (4, INVALID_NODE, LoreErrorCode::SlowDown)
        ]
    );
    assert_eq!(
        batch_outcomes(&events),
        vec![(MODIFY_BATCH_ID, LoreErrorCode::SlowDown)]
    );
    assert_eq!(
        mount_targets(&mounted).await,
        [(first.revision, first.src), (first.revision, first.src)],
        "no mount of the changed repository moves"
    );
    let moved = stored_node(handle, t).await;
    assert_eq!((moved.address.hash, moved.child), (other_second, ROOT_NODE));
    let mut rows = mount_rows(&mounted, first.revision, mounted_stored());
    rows.push((other.repository, t, other_second, BranchId::default(), 0));
    assert_eq!(link_rows(handle).await, rows);
    release(handle, mounted.store.handle_id);
}

/// The checks of a modify build the future of the link checks only for a batch naming a link node:
/// it is boxed, so the future of the checks holds none of it.
#[tokio::test]
async fn the_checks_of_a_modify_hold_no_future_of_the_link_checks() {
    let (handle, store) = load_handle("link-update-sizes", Partition::from(LINKED_TREE)).await;
    let (state, context) = handle_state(handle);
    let args = LoreRevisionTreeModifyArgs::default();
    let cancellation = CancellationCheck::current();

    let checks = plan_entries(&state, &context, &args, &cancellation);
    let link_checks = plan_pins(&state, &context, &args, &[], &cancellation);

    assert!(
        size_of_val(&checks) < size_of_val(&link_checks),
        "the checks hold {} bytes, the link checks {}",
        size_of_val(&checks),
        size_of_val(&link_checks)
    );
    drop((checks, link_checks));
    release(handle, store);
}
