// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The link entries of `add` and the entries of `link_add`, which share one implementation: each
//! adds its link node and its row of the link list together, checked against the tree's mounts of
//! its repository, the revision it pins and the other entries of its batch.

use std::sync::Arc;

use lore::call::setup_execution;
use lore::interface::LoreGlobalArgs;
use lore::revision_tree::add::AddError;
use lore::revision_tree::add::LoreRevisionTreeAddArgs;
use lore::revision_tree::add::NodeAdds;
use lore::revision_tree::add::add;
use lore::revision_tree::add::apply_plan;
use lore::revision_tree::add::plan_entries;
use lore::revision_tree::add::reject_link;
use lore::revision_tree::add::reject_unreadable;
use lore::revision_tree::call::emit_batch_complete;
use lore::revision_tree::call::revision_tree_call;
use lore::revision_tree::delete::LoreRevisionTreeDeleteEntry;
use lore::revision_tree::handle as rt_handle;
use lore::revision_tree::handle::LoreRevisionTree;
use lore::revision_tree::handle::RevisionTreeInternal;
use lore::revision_tree::link_add::LoreRevisionTreeLinkAddArgs;
use lore::revision_tree::link_add::LoreRevisionTreeLinkAddEntry;
use lore::revision_tree::modify::LoreRevisionTreeModifyEntry;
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
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreNodeStagedAction;
use lore_revision::interface::LoreNodeType;
use lore_revision::interface::LoreString;
use lore_revision::link::LinkError;
use lore_revision::link::LinkFlags;
use lore_revision::node::INVALID_NODE;
use lore_revision::node::ROOT_NODE;
use lore_revision::state::MAX_LINK_COUNT;
use lore_revision::state::StateError;

use crate::call::test_support::Recorded;
use crate::call::test_support::complete_statuses;
use crate::call::test_support::completes;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;
use crate::revision_tree::support::ADD_BATCH_ID;
use crate::revision_tree::support::add_one;
use crate::revision_tree::support::add_outcome;
use crate::revision_tree::support::batch_outcomes;
use crate::revision_tree::support::children_of;
use crate::revision_tree::support::commit_linked_repository;
use crate::revision_tree::support::fill_link_list;
use crate::revision_tree::support::link_add_entry;
use crate::revision_tree::support::link_add_one;
use crate::revision_tree::support::link_entry;
use crate::revision_tree::support::link_events;
use crate::revision_tree::support::link_rows;
use crate::revision_tree::support::load_tree_at;
use crate::revision_tree::support::register_link_row;
use crate::revision_tree::support::release;
use crate::revision_tree::support::run_add;
use crate::revision_tree::support::run_commit;
use crate::revision_tree::support::run_delete;
use crate::revision_tree::support::run_link_add;
use crate::revision_tree::support::run_link_list;
use crate::revision_tree::support::run_modify;
use crate::revision_tree::support::seed;
use crate::revision_tree::support::set_branch;
use crate::revision_tree::support::stored_node;
use crate::revision_tree::support::tree_with_linked;

/// The branch the tests give a link of `link_add`.
const BRANCH: [u8; 16] = [0xb7; 16];

/// The entry id and code of every `RevisionTreeAddComplete` event in `events`, in order.
fn entry_codes(events: &[LoreEvent]) -> Vec<(u64, LoreErrorCode)> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::RevisionTreeAddComplete(data) => Some((data.entry_id, data.error_code)),
            _ => None,
        })
        .collect()
}

/// Asserts that `events` and `status` reject the batch for entry `entry_id` alone with `code`, on
/// the entry, the batch terminal and the call.
fn assert_rejected(status: i32, events: &Recorded, entry_id: u64, code: LoreErrorCode) {
    assert_eq!(status, code as i32, "got {events:?}");
    assert_eq!(
        entry_codes(events),
        vec![(entry_id, code)],
        "got {events:?}"
    );
    assert_eq!(batch_outcomes(events), vec![(ADD_BATCH_ID, code)]);
    assert_eq!(complete_statuses(events), vec![code as i32]);
}

/// Whether the trace on the `COMPLETE` of `events` names a location in `lore-revision`, where the
/// refusal or the failed read a rejection reports arose.
fn traced_into_lore_revision(events: &Recorded) -> bool {
    completes(events).iter().any(|data| {
        data.error
            .trace_locations
            .as_slice()
            .iter()
            .any(|location| {
                location
                    .file
                    .as_str()
                    .replace('\\', "/")
                    .starts_with("lore-revision/")
            })
    })
}

/// A link entry of `add` adds its link node and its row, exposing the whole linked repository,
/// following the branch of the revision holding it and carrying no link flags; the link is listed,
/// and the commit records the row.
#[tokio::test]
async fn an_added_link_registers_its_row_and_the_commit_records_it() {
    let (handle, store, linked) = tree_with_linked("link-add-row", &[[0x41; 16]]).await;
    let lib = linked[0];

    let (status, events) = run_add(
        handle,
        vec![link_entry(
            1,
            ROOT_NODE,
            "lib",
            (lib.repository, lib.revision),
        )],
    )
    .await;

    assert_eq!(status, 0, "adding the link must succeed, got {events:?}");
    let (node, code) = add_outcome(&events, 1).expect("the entry reports");
    assert_eq!(code, LoreErrorCode::None);
    let row = (
        lib.repository,
        node,
        lib.revision,
        BranchId::default(),
        LinkFlags::NoFlags.bits(),
    );
    assert_eq!(link_rows(handle).await, vec![row]);
    let (status, listed) = run_link_list(handle, 2).await;
    assert_eq!(status, 0);
    assert_eq!(
        link_events(&listed),
        vec![(
            2,
            node,
            lib.repository,
            lib.revision,
            BranchId::default(),
            0,
            ROOT_NODE,
            LoreErrorCode::None
        )]
    );

    set_branch(handle, BranchId::from(uuid::Uuid::now_v7())).await;
    let committed = run_commit(handle, 3).await;
    let reloaded = load_tree_at(store, Partition::from([0x3cu8; 16]), committed).await;
    assert_eq!(
        link_rows(reloaded).await,
        vec![row],
        "the commit records it"
    );
    rt_handle::unregister(reloaded);
    release(handle, store.handle_id);
}

/// A link entry of `add` for a repository the tree already mounts takes the branch and link flags
/// of those mounts, where the tree mounts it once and where it mounts it twice.
#[tokio::test]
async fn an_added_link_takes_the_branch_and_flags_of_the_repositorys_mounts() {
    let (handle, store, linked) = tree_with_linked("link-add-mounted", &[[0x42; 16]]).await;
    let lib = linked[0];
    let first = link_add_one(
        handle,
        link_add_entry(
            1,
            ROOT_NODE,
            "first",
            &lib,
            (
                BranchId::from(BRANCH),
                LinkFlags::DisableAutoFollow.bits(),
                lib.src,
            ),
        ),
    )
    .await;

    let (status, events) = run_add(
        handle,
        vec![link_entry(
            2,
            ROOT_NODE,
            "second",
            (lib.repository, lib.revision),
        )],
    )
    .await;

    assert_eq!(status, 0, "adding the link must succeed, got {events:?}");
    let (second, _) = add_outcome(&events, 2).expect("the entry reports");
    let (status, events) = run_add(
        handle,
        vec![link_entry(
            3,
            ROOT_NODE,
            "third",
            (lib.repository, lib.revision),
        )],
    )
    .await;
    assert_eq!(status, 0, "adding the link must succeed, got {events:?}");
    let (third, _) = add_outcome(&events, 3).expect("the entry reports");
    let stored = (BranchId::from(BRANCH), LinkFlags::DisableAutoFollow.bits());
    assert_eq!(
        link_rows(handle).await,
        vec![
            (lib.repository, first, lib.revision, stored.0, stored.1),
            (lib.repository, second, lib.revision, stored.0, stored.1),
            (lib.repository, third, lib.revision, stored.0, stored.1),
        ]
    );
    assert_eq!(stored_node(handle, second).await.child, ROOT_NODE);
    assert_eq!(stored_node(handle, third).await.child, ROOT_NODE);
    release(handle, store.handle_id);
}

/// A row of the link list whose node is not a link mounts nothing: a link of its repository is
/// added at another revision, and a link entry of `add` then takes the pin of that link.
#[tokio::test]
async fn a_row_whose_node_is_not_a_link_is_no_mount_of_its_repository() {
    let (handle, store, linked) = tree_with_linked("link-add-stale-row", &[[0x4c; 16]]).await;
    let lib = linked[0];
    let file = seed(handle, ROOT_NODE, "file.txt", LoreNodeType::File).await;
    let stale = (lib.repository, Hash::from_u64(0x4c), BranchId::default());
    register_link_row(handle, file, stale, LinkFlags::NoFlags).await;
    let given = (BranchId::from(BRANCH), LinkFlags::DisableAutoFollow.bits());

    let first = link_add_one(
        handle,
        link_add_entry(1, ROOT_NODE, "first", &lib, (given.0, given.1, ROOT_NODE)),
    )
    .await;
    let second = add_one(
        handle,
        link_entry(2, ROOT_NODE, "second", (lib.repository, lib.revision)),
    )
    .await;

    assert_eq!(
        link_rows(handle).await,
        vec![
            (lib.repository, file, stale.1, stale.2, 0),
            (lib.repository, first, lib.revision, given.0, given.1),
            (lib.repository, second, lib.revision, given.0, given.1),
        ]
    );
    release(handle, store.handle_id);
}

/// A link pinning another revision than the tree's mounts of its repository rejects the batch,
/// through `add` and through `link_add`, and adds nothing.
#[tokio::test]
async fn a_link_pinning_another_revision_than_the_mounts_is_rejected() {
    let (handle, store, linked) =
        tree_with_linked("link-add-other-revision", &[[0x43; 16], [0x43; 16]]).await;
    let (mounted, other) = (linked[0], linked[1]);
    assert_ne!(mounted.revision, other.revision);
    let first = link_add_one(
        handle,
        link_add_entry(
            1,
            ROOT_NODE,
            "first",
            &mounted,
            (BranchId::default(), 0, ROOT_NODE),
        ),
    )
    .await;
    let before = link_rows(handle).await;

    let (status, events) = run_add(
        handle,
        vec![
            link_entry(2, ROOT_NODE, "ok", (mounted.repository, mounted.revision)),
            link_entry(3, ROOT_NODE, "other", (other.repository, other.revision)),
        ],
    )
    .await;
    assert_rejected(status, &events, 3, LoreErrorCode::InvalidArguments);

    let (status, events) = run_link_add(
        handle,
        vec![link_add_entry(
            4,
            ROOT_NODE,
            "other",
            &other,
            (BranchId::default(), 0, ROOT_NODE),
        )],
    )
    .await;
    assert_rejected(status, &events, 4, LoreErrorCode::InvalidArguments);

    assert_eq!(link_rows(handle).await, before);
    assert_eq!(
        children_of(handle, ROOT_NODE).await,
        vec![(first, LoreNodeStagedAction::Add as u32)]
    );
    release(handle, store.handle_id);
}

/// A link pinning a revision the store does not hold, or the zero revision, rejects the batch with
/// `INVALID_ARGUMENTS` and adds nothing; the rejection of the first keeps the trace of the read.
#[tokio::test]
async fn a_link_pinning_no_revision_or_one_the_store_does_not_hold_is_rejected() {
    let (handle, store, linked) = tree_with_linked("link-add-unread", &[[0x44; 16]]).await;
    let lib = linked[0];

    for (entry_id, revision, read) in [(1, Hash::from_u64(0x44), true), (2, Hash::default(), false)]
    {
        let (status, events) = run_add(
            handle,
            vec![link_entry(
                entry_id,
                ROOT_NODE,
                "lib",
                (lib.repository, revision),
            )],
        )
        .await;
        assert_rejected(status, &events, entry_id, LoreErrorCode::InvalidArguments);
        assert_eq!(traced_into_lore_revision(&events), read, "got {events:?}");
    }

    assert!(link_rows(handle).await.is_empty());
    assert!(children_of(handle, ROOT_NODE).await.is_empty());
    release(handle, store.handle_id);
}

/// A link naming the zero repository rejects the batch with `INVALID_ARGUMENTS` and adds nothing,
/// though the store holds the revision it pins.
#[tokio::test]
async fn a_link_naming_no_repository_is_rejected() {
    let (handle, store, linked) = tree_with_linked("link-add-no-repository", &[[0x4f; 16]]).await;
    let lib = linked[0];

    let (status, events) = run_add(
        handle,
        vec![link_entry(
            1,
            ROOT_NODE,
            "lib",
            (RepositoryId::default(), lib.revision),
        )],
    )
    .await;

    assert_rejected(status, &events, 1, LoreErrorCode::InvalidArguments);
    assert!(link_rows(handle).await.is_empty());
    assert!(children_of(handle, ROOT_NODE).await.is_empty());
    release(handle, store.handle_id);
}

/// Runs `reject`, a rejection of entry 7, batch index 3, in a call's context, completes the call
/// with the error it answers, and answers the code the call completes with and the code of each
/// entry event it sends.
async fn rejection_codes(
    reject: impl FnOnce() -> AddError,
) -> (LoreErrorCode, Vec<(u64, LoreErrorCode)>) {
    let (sink, callback) = recording_callback();
    let execution = setup_execution(LoreGlobalArgs::default(), callback);
    let error = LORE_CONTEXT
        .scope(execution.clone(), async { reject() })
        .await;
    let status = execution
        .dispatcher
        .complete_result(Err::<(), _>(error))
        .await;
    (
        LoreErrorCode::from_ffi_code(status),
        entry_codes(&take_recorded(&sink)),
    )
}

/// A revision a link pins that the store does not hold rejects the entry and the call with
/// `INVALID_ARGUMENTS`. A read failing otherwise puts the read's own code on the entry, and the
/// call completes with `SLOW_DOWN` for a slow-down and `INTERNAL` otherwise. A read answering
/// `CANCELLED` reports no entry, which the batch's cancel reports, and the call completes with
/// `CANCELLED`.
#[tokio::test]
async fn an_unreadable_pinned_revision_rejects_with_the_code_its_read_decides() {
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
        let codes =
            rejection_codes(|| reject_unreadable(7, 3, error, "read the revision the link pins"))
                .await;
        assert_eq!(codes, (call, vec![(7, entry)]), "{described}");
    }
    let error = StateError::from(Cancelled);
    let codes =
        rejection_codes(|| reject_unreadable(7, 3, error, "read the revision the link pins")).await;
    assert_eq!(codes, (LoreErrorCode::Cancelled, Vec::new()));
}

/// A link the link checks refuse as linking a repository into itself, or reaching a revision the
/// store does not hold, rejects the entry and the call with `INVALID_ARGUMENTS`. A read of a
/// revision the checks reach failing otherwise puts the read's own code on the entry, and the call
/// completes with `SLOW_DOWN` for a slow-down and `INTERNAL` otherwise. A read answering
/// `CANCELLED` reports no entry, which the batch's cancel reports, and the call completes with
/// `CANCELLED`.
#[tokio::test]
async fn a_refused_link_rejects_with_the_code_its_refusal_decides() {
    for (error, entry, call) in [
        (
            LinkError::from(InvalidArguments {
                reason: "a cycle".into(),
            }),
            LoreErrorCode::InvalidArguments,
            LoreErrorCode::InvalidArguments,
        ),
        (
            LinkError::from(NotFound),
            LoreErrorCode::InvalidArguments,
            LoreErrorCode::InvalidArguments,
        ),
        (
            LinkError::from(SlowDown),
            LoreErrorCode::SlowDown,
            LoreErrorCode::SlowDown,
        ),
        (
            LinkError::from(NotAuthorized),
            LoreErrorCode::NotAuthorized,
            LoreErrorCode::Internal,
        ),
    ] {
        let described = error.to_string();
        let codes = rejection_codes(|| reject_link(7, 3, error)).await;
        assert_eq!(codes, (call, vec![(7, entry)]), "{described}");
    }
    let codes = rejection_codes(|| reject_link(7, 3, LinkError::from(Cancelled))).await;
    assert_eq!(codes, (LoreErrorCode::Cancelled, Vec::new()));
}

/// A link into the tree's own repository, and a link to a repository whose pinned revision links
/// the tree's repository, would link it into itself, and reject the batch.
#[tokio::test]
async fn a_link_that_would_link_the_trees_repository_into_itself_is_rejected() {
    let (handle, store, linked) = tree_with_linked("link-add-cycle", &[[0x3c; 16]]).await;
    let own = linked[0];
    let outer = commit_linked_repository(store, RepositoryId::from([0x45u8; 16])).await;
    let holder = load_tree_at(store, outer.repository, outer.revision).await;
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

    let (status, events) = run_add(
        handle,
        vec![link_entry(
            3,
            ROOT_NODE,
            "own",
            (own.repository, own.revision),
        )],
    )
    .await;
    assert_rejected(status, &events, 3, LoreErrorCode::InvalidArguments);
    assert!(traced_into_lore_revision(&events), "got {events:?}");

    let (status, events) = run_add(
        handle,
        vec![link_entry(
            4,
            ROOT_NODE,
            "outer",
            (outer.repository, cycling),
        )],
    )
    .await;
    assert_rejected(status, &events, 4, LoreErrorCode::InvalidArguments);
    assert!(traced_into_lore_revision(&events), "got {events:?}");

    assert!(link_rows(handle).await.is_empty());
    assert!(children_of(handle, ROOT_NODE).await.is_empty());
    release(handle, store.handle_id);
}

/// A link the link list has no room for, counting the links of the batch before it, rejects the
/// batch with `OVERSIZED` and adds nothing; a link pinning the zero revision is rejected as such on
/// a full list too.
#[tokio::test]
async fn a_link_the_link_list_has_no_room_for_is_rejected_as_oversized() {
    let (handle, store, linked) = tree_with_linked("link-add-full", &[[0x4d; 16]]).await;
    let pin = (linked[0].repository, linked[0].revision);
    fill_link_list(handle, 0..MAX_LINK_COUNT as u32 - 1).await;

    let (status, events) = run_add(
        handle,
        vec![
            link_entry(1, ROOT_NODE, "lib", pin),
            link_entry(2, ROOT_NODE, "lib2", pin),
        ],
    )
    .await;
    assert_rejected(status, &events, 2, LoreErrorCode::Oversized);
    assert_eq!(link_rows(handle).await.len(), MAX_LINK_COUNT - 1);

    fill_link_list(handle, MAX_LINK_COUNT as u32 - 1..MAX_LINK_COUNT as u32).await;
    let (status, events) = run_add(handle, vec![link_entry(3, ROOT_NODE, "lib", pin)]).await;
    assert_rejected(status, &events, 3, LoreErrorCode::Oversized);
    let (status, events) = run_add(
        handle,
        vec![link_entry(4, ROOT_NODE, "lib", (pin.0, Hash::default()))],
    )
    .await;
    assert_rejected(status, &events, 4, LoreErrorCode::InvalidArguments);

    assert!(children_of(handle, ROOT_NODE).await.is_empty());
    assert_eq!(link_rows(handle).await.len(), MAX_LINK_COUNT);
    release(handle, store.handle_id);
}

/// Entries linking one repository at one revision are accepted, each adding its own link and row
/// and reporting its own completion; entries linking it at different revisions reject the batch.
#[tokio::test]
async fn entries_linking_one_repository_must_pin_one_revision() {
    let (handle, store, linked) =
        tree_with_linked("link-add-same-repository", &[[0x46; 16], [0x46; 16]]).await;
    let (lib, other) = (linked[0], linked[1]);

    let (status, events) = run_add(
        handle,
        vec![
            link_entry(1, ROOT_NODE, "a", (lib.repository, lib.revision)),
            link_entry(2, ROOT_NODE, "b", (other.repository, other.revision)),
        ],
    )
    .await;
    assert_rejected(status, &events, 2, LoreErrorCode::InvalidArguments);
    assert!(link_rows(handle).await.is_empty());

    let (status, events) = run_add(
        handle,
        vec![
            link_entry(3, ROOT_NODE, "a", (lib.repository, lib.revision)),
            link_entry(4, ROOT_NODE, "b", (lib.repository, lib.revision)),
        ],
    )
    .await;
    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        entry_codes(&events),
        vec![(3, LoreErrorCode::None), (4, LoreErrorCode::None)]
    );
    let (a, _) = add_outcome(&events, 3).expect("the first entry reports");
    let (b, _) = add_outcome(&events, 4).expect("the second entry reports");
    assert_eq!(
        link_rows(handle).await,
        vec![
            (lib.repository, a, lib.revision, BranchId::default(), 0),
            (lib.repository, b, lib.revision, BranchId::default(), 0),
        ]
    );
    release(handle, store.handle_id);
}

/// A link under a directory the same batch adds is added once the directory is, with its row.
#[tokio::test]
async fn a_link_under_a_directory_the_batch_adds_is_added_with_its_row() {
    let (handle, store, linked) = tree_with_linked("link-add-nested", &[[0x47; 16]]).await;
    let lib = linked[0];
    let directory = lore::revision_tree::add::LoreRevisionTreeAddEntry {
        entry_id: 1,
        parent_node_id: ROOT_NODE,
        parent_entry_index: 0,
        name: LoreString::from_str("vendor"),
        kind: LoreNodeType::Directory as u32,
        ..Default::default()
    };
    let link = lore::revision_tree::add::LoreRevisionTreeAddEntry {
        parent_node_id: INVALID_NODE,
        parent_entry_index: 0,
        ..link_entry(2, ROOT_NODE, "lib", (lib.repository, lib.revision))
    };

    let (status, events) = run_add(handle, vec![directory, link]).await;

    assert_eq!(status, 0, "got {events:?}");
    let (vendor, _) = add_outcome(&events, 1).expect("the directory reports");
    let (node, _) = add_outcome(&events, 2).expect("the link reports");
    assert_eq!(stored_node(handle, node).await.parent, vendor);
    assert_eq!(
        link_rows(handle).await,
        vec![(lib.repository, node, lib.revision, BranchId::default(), 0)]
    );
    release(handle, store.handle_id);
}

/// `link_add` adds each link with the branch, the link flags and the exposed folder its entry
/// gives, on the row and the node.
#[tokio::test]
async fn link_add_registers_the_branch_flags_and_folder_its_entry_gives() {
    let (handle, store, linked) = tree_with_linked("link-add-given", &[[0x48; 16]]).await;
    let lib = linked[0];

    let node = link_add_one(
        handle,
        link_add_entry(
            7,
            ROOT_NODE,
            "lib",
            &lib,
            (
                BranchId::from(BRANCH),
                LinkFlags::DisableAutoFollow.bits(),
                lib.src,
            ),
        ),
    )
    .await;

    let (status, listed) = run_link_list(handle, 8).await;
    assert_eq!(status, 0);
    assert_eq!(
        link_events(&listed),
        vec![(
            8,
            node,
            lib.repository,
            lib.revision,
            BranchId::from(BRANCH),
            LinkFlags::DisableAutoFollow.bits(),
            lib.src,
            LoreErrorCode::None
        )]
    );
    let stored = stored_node(handle, node).await;
    assert!(stored.is_link());
    assert_eq!(
        (stored.address.hash, stored.child, stored.mode),
        (lib.revision, lib.src, 0)
    );
    release(handle, store.handle_id);
}

/// `link_add` rejects link flags holding a bit that is not a link flag, a source node that is not a
/// folder of the pinned revision, and a parent that is not an existing node.
#[tokio::test]
async fn link_add_rejects_bad_flags_a_source_that_is_no_folder_and_an_unknown_parent() {
    let (handle, store, linked) = tree_with_linked("link-add-checks", &[[0x49; 16]]).await;
    let lib = linked[0];

    for (entry_id, parent, (flags, source)) in [
        (1, ROOT_NODE, (0b10, ROOT_NODE)),
        (2, ROOT_NODE, (0, lib.readme)),
        (3, ROOT_NODE, (0, 400)),
        (4, INVALID_NODE, (0, ROOT_NODE)),
    ] {
        let (status, events) = run_link_add(
            handle,
            vec![link_add_entry(
                entry_id,
                parent,
                "lib",
                &lib,
                (BranchId::default(), flags, source),
            )],
        )
        .await;
        assert_rejected(status, &events, entry_id, LoreErrorCode::InvalidArguments);
    }

    assert!(link_rows(handle).await.is_empty());
    assert!(children_of(handle, ROOT_NODE).await.is_empty());
    release(handle, store.handle_id);
}

/// `link_add` rejects a branch or link flags other than those of the tree's mounts of the
/// repository, and entries of one batch giving one repository other branches or flags, and adds a
/// link giving those of the mounts.
#[tokio::test]
async fn link_add_rejects_a_branch_or_flags_other_than_the_repositorys() {
    let (handle, store, linked) = tree_with_linked("link-add-diverge", &[[0x4a; 16]]).await;
    let lib = linked[0];
    let given = (BranchId::from(BRANCH), 0, ROOT_NODE);

    let (status, events) = run_link_add(
        handle,
        vec![
            link_add_entry(1, ROOT_NODE, "a", &lib, given),
            link_add_entry(
                2,
                ROOT_NODE,
                "b",
                &lib,
                (given.0, LinkFlags::DisableAutoFollow.bits(), ROOT_NODE),
            ),
        ],
    )
    .await;
    assert_rejected(status, &events, 2, LoreErrorCode::InvalidArguments);
    assert!(link_rows(handle).await.is_empty());

    let first = link_add_one(handle, link_add_entry(3, ROOT_NODE, "a", &lib, given)).await;
    let (status, events) = run_link_add(
        handle,
        vec![link_add_entry(
            4,
            ROOT_NODE,
            "b",
            &lib,
            (BranchId::default(), 0, ROOT_NODE),
        )],
    )
    .await;
    assert_rejected(status, &events, 4, LoreErrorCode::InvalidArguments);
    assert_eq!(
        link_rows(handle).await,
        vec![(lib.repository, first, lib.revision, given.0, 0)]
    );

    let second = link_add_one(handle, link_add_entry(5, ROOT_NODE, "b", &lib, given)).await;
    assert_eq!(
        link_rows(handle).await,
        vec![
            (lib.repository, first, lib.revision, given.0, 0),
            (lib.repository, second, lib.revision, given.0, 0),
        ]
    );
    release(handle, store.handle_id);
}

/// `link_add` of the name of a link a delete staged for deletion restores that node with the
/// target, the folder and the row its entry gives.
#[tokio::test]
async fn link_add_restores_a_deleted_link_with_the_target_its_entry_gives() {
    let (handle, store, linked) =
        tree_with_linked("link-add-restore", &[[0x4b; 16], [0x4b; 16]]).await;
    let (old, new) = (linked[0], linked[1]);
    let node = link_add_one(
        handle,
        link_add_entry(
            1,
            ROOT_NODE,
            "lib",
            &old,
            (BranchId::default(), 0, ROOT_NODE),
        ),
    )
    .await;
    set_branch(handle, BranchId::from(uuid::Uuid::now_v7())).await;
    let committed = run_commit(handle, 2).await;
    rt_handle::unregister(handle);
    let handle = load_tree_at(store, Partition::from([0x3cu8; 16]), committed).await;
    let (status, events) = run_delete(
        handle,
        vec![LoreRevisionTreeDeleteEntry {
            entry_id: 3,
            node_id: node,
        }],
    )
    .await;
    assert_eq!(status, 0, "deleting the link must succeed, got {events:?}");
    assert!(link_rows(handle).await.is_empty());

    let restored = link_add_one(
        handle,
        link_add_entry(
            4,
            ROOT_NODE,
            "lib",
            &new,
            (
                BranchId::from(BRANCH),
                LinkFlags::DisableAutoFollow.bits(),
                new.src,
            ),
        ),
    )
    .await;

    assert_eq!(restored, node, "the entry restores the staged node");
    let stored = stored_node(handle, node).await;
    assert_eq!((stored.address.hash, stored.child), (new.revision, new.src));
    assert!(!stored.is_staged_delete());
    assert_eq!(
        link_rows(handle).await,
        vec![(
            new.repository,
            node,
            new.revision,
            BranchId::from(BRANCH),
            LinkFlags::DisableAutoFollow.bits()
        )]
    );
    release(handle, store.handle_id);
}

/// `link_add` on an unknown handle completes with `INVALID_ARGUMENTS` on the batch terminal and the
/// call, and reports no entry.
#[tokio::test]
async fn link_add_on_an_unknown_handle_fails_with_invalid_arguments() {
    let (status, events) = run_link_add(
        LoreRevisionTree::INVALID,
        vec![LoreRevisionTreeLinkAddEntry {
            entry_id: 1,
            name: LoreString::from_str("lib"),
            ..Default::default()
        }],
    )
    .await;

    assert_eq!(status, LoreErrorCode::InvalidArguments as i32);
    assert!(add_outcome(&events, 1).is_none(), "got {events:?}");
    assert_eq!(
        batch_outcomes(&events),
        vec![(ADD_BATCH_ID, LoreErrorCode::InvalidArguments)]
    );
}

/// An empty batch of `link_add` succeeds.
#[tokio::test]
async fn an_empty_link_add_succeeds() {
    let (handle, store, _) = tree_with_linked("link-add-empty", &[]).await;

    let (status, events) = run_link_add(handle, Vec::new()).await;

    assert_eq!(status, 0, "got {events:?}");
    assert_eq!(
        batch_outcomes(&events),
        vec![(ADD_BATCH_ID, LoreErrorCode::None)]
    );
    release(handle, store.handle_id);
}

/// Runs `args`, a batch of `add` or `link_add`, on the tree behind `handle`, with `step` run on the
/// tree after the checks and before the apply, and answers the call's status and events.
async fn add_with_step_after_the_checks<A: NodeAdds + std::fmt::Debug>(
    handle: LoreRevisionTree,
    args: A,
    step: impl AsyncFnOnce(Arc<RevisionTreeInternal>) + 'static,
) -> (i32, Recorded) {
    let (sink, callback) = recording_callback();
    let status = revision_tree_call(
        LoreGlobalArgs::default(),
        callback,
        handle,
        ADD_BATCH_ID,
        add,
        |_: &u64| {},
        async move |internal: Arc<RevisionTreeInternal>, batch_id: u64| {
            let args = Arc::new(args);
            let plan = plan_entries(
                &internal.state_for_tests(),
                &internal.repository_context,
                &*args,
                &CancellationCheck::current(),
            )
            .await?;
            step(internal.clone()).await;
            let result = apply_plan(
                args,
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

/// A link entry of `add` whose repository's pin a modify moves after the add's checks fails with
/// `SLOW_DOWN`, on the entry, the batch and the call, and adds no link, so the repository's mounts
/// keep one pin.
#[tokio::test]
async fn a_link_whose_repository_moved_after_the_checks_is_not_added() {
    let (handle, store, linked) =
        tree_with_linked("link-add-moved-after", &[[0x50; 16], [0x50; 16]]).await;
    let (lib, second) = (linked[0], linked[1]);
    let mounted = add_one(
        handle,
        link_entry(1, ROOT_NODE, "a", (lib.repository, lib.revision)),
    )
    .await;
    let args = LoreRevisionTreeAddArgs {
        entries: LoreArray::from_vec(vec![link_entry(
            2,
            ROOT_NODE,
            "b",
            (lib.repository, lib.revision),
        )]),
        ..Default::default()
    };

    let (status, events) = add_with_step_after_the_checks(handle, args, async move |_| {
        let moved = LoreRevisionTreeModifyEntry {
            entry_id: 3,
            node_id: mounted,
            mode: 0,
            size: 0,
            address: Address {
                hash: second.revision,
                context: Context::default(),
            },
        };
        let (status, events) = run_modify(handle, vec![moved]).await;
        assert_eq!(status, 0, "the pin moves, got {events:?}");
    })
    .await;

    assert_eq!(status, LoreErrorCode::SlowDown as i32, "got {events:?}");
    assert_eq!(entry_codes(&events), vec![(2, LoreErrorCode::SlowDown)]);
    assert_eq!(
        batch_outcomes(&events),
        vec![(ADD_BATCH_ID, LoreErrorCode::SlowDown)]
    );
    assert_eq!(
        link_rows(handle).await,
        vec![(
            lib.repository,
            mounted,
            second.revision,
            BranchId::default(),
            0
        )]
    );
    assert_eq!(
        children_of(handle, ROOT_NODE).await.len(),
        1,
        "no link is added"
    );
    release(handle, store.handle_id);
}

/// Of two link adds of one repository, at two revisions or at one, each checked while the tree
/// mounts it nowhere, the one adding its links second fails its entry of that repository with
/// `SLOW_DOWN` and adds no link of it, so the repository's mounts keep one pin; its entry of another
/// repository adds its link.
#[tokio::test]
async fn a_link_whose_repository_another_call_linked_after_the_checks_is_not_added() {
    for (label, at_one_revision) in [
        ("link-add-linked-after", false),
        ("link-add-linked-after-at-one-revision", true),
    ] {
        let (handle, store, linked) =
            tree_with_linked(label, &[[0x51; 16], [0x51; 16], [0x52; 16]]).await;
        let (lib, other) = (linked[0], linked[2]);
        let linked_after = if at_one_revision { lib } else { linked[1] };
        let stored = (BranchId::from(BRANCH), 0, ROOT_NODE);
        let args = LoreRevisionTreeLinkAddArgs {
            entries: LoreArray::from_vec(vec![
                link_add_entry(1, ROOT_NODE, "a", &lib, stored),
                link_add_entry(2, ROOT_NODE, "o", &other, stored),
            ]),
            ..Default::default()
        };

        let (status, events) = add_with_step_after_the_checks(handle, args, async move |_| {
            link_add_one(
                handle,
                link_add_entry(3, ROOT_NODE, "b", &linked_after, stored),
            )
            .await;
        })
        .await;

        assert_eq!(status, LoreErrorCode::SlowDown as i32, "got {events:?}");
        assert_eq!(
            entry_codes(&events),
            vec![(1, LoreErrorCode::SlowDown), (2, LoreErrorCode::None)]
        );
        assert_eq!(
            batch_outcomes(&events),
            vec![(ADD_BATCH_ID, LoreErrorCode::SlowDown)]
        );
        let (o, _) = add_outcome(&events, 2).expect("the other entry reports");
        let rows = link_rows(handle).await;
        assert_eq!(rows.len(), 2, "got {rows:?}");
        assert_eq!(
            (rows[0].0, rows[0].2, rows[0].3),
            (lib.repository, linked_after.revision, stored.0),
            "the link the other call added keeps its pin"
        );
        assert_eq!(rows[1], (other.repository, o, other.revision, stored.0, 0));
        assert_eq!(
            children_of(handle, ROOT_NODE).await.len(),
            2,
            "a is not added"
        );
        release(handle, store.handle_id);
    }
}
