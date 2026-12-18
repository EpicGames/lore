// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore::revision_tree::delete::LoreRevisionTreeDeleteEntry;
use lore::revision_tree::handle::LoreRevisionTree;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_base::types::RepositoryId;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreNodeType;
use lore_revision::link::LinkFlags;
use lore_revision::node::ROOT_NODE;

use crate::call::test_support::complete_statuses;
use crate::revision_tree::support::add_bare_link_node;
use crate::revision_tree::support::link_events;
use crate::revision_tree::support::linked_revision;
use crate::revision_tree::support::load_handle;
use crate::revision_tree::support::load_tree_at;
use crate::revision_tree::support::obliterate_link_list;
use crate::revision_tree::support::register_link_row;
use crate::revision_tree::support::release;
use crate::revision_tree::support::run_delete;
use crate::revision_tree::support::run_link_list;
use crate::revision_tree::support::seed;
use crate::revision_tree::support::settle;

/// A revision's links are listed one event each, in list order, each carrying the row as the
/// link list holds it and the folder its node exposes, before `Complete`.
#[tokio::test]
async fn link_list_reports_each_link_the_loaded_revision_holds() {
    let (linked, committer) =
        linked_revision("link-list-loaded", Partition::from([0x61u8; 16])).await;
    let handle = load_tree_at(linked.store, linked.partition, linked.revision).await;

    let (status, events) = run_link_list(handle, 31).await;

    assert_eq!(status, 0, "listing the links must succeed, got {events:?}");
    assert_eq!(
        link_events(&events),
        vec![
            (
                31,
                linked.lib,
                linked.lib_row.0,
                linked.lib_row.1,
                linked.lib_row.2,
                LinkFlags::DisableAutoFollow.bits(),
                linked.lib_source,
                LoreErrorCode::None,
            ),
            (
                31,
                linked.tools,
                linked.tools_row.0,
                linked.tools_row.1,
                BranchId::default(),
                0,
                ROOT_NODE,
                LoreErrorCode::None,
            ),
        ],
    );
    let last_link = events
        .iter()
        .rposition(|event| matches!(event, LoreEvent::RevisionTreeLink(_)))
        .expect("the links must be reported");
    let complete = events
        .iter()
        .position(|event| matches!(event, LoreEvent::Complete(_)))
        .expect("Complete must fire");
    assert!(
        last_link < complete,
        "the links come before Complete: {events:?}"
    );
    lore::revision_tree::handle::unregister(handle);
    release(committer, linked.store.handle_id);
}

/// A tree holding no link lists none, and succeeds.
#[tokio::test]
async fn link_list_of_a_tree_without_links_reports_none() {
    let (handle, store_handle_id) =
        load_handle("link-list-empty", Partition::from([0x62u8; 16])).await;
    seed(handle, ROOT_NODE, "a.txt", LoreNodeType::File).await;

    let (status, events) = run_link_list(handle, 32).await;

    assert_eq!(status, 0, "listing no links must succeed, got {events:?}");
    assert!(
        link_events(&events).is_empty(),
        "no link to report: {events:?}"
    );
    assert_eq!(complete_statuses(&events), vec![0]);
    release(handle, store_handle_id);
}

/// A row whose node is not a live link mounting the repository the row names is passed over: one
/// on a file, one on a link mounting another repository, one on a link staged for deletion and
/// one on a link this handle added and then deleted. A link node with no row is not a link of the
/// list. A link this handle added, with its row, is listed.
#[tokio::test]
async fn link_list_passes_over_a_row_whose_node_is_not_a_live_link() {
    let (handle, store_handle_id) =
        load_handle("link-list-stale", Partition::from([0x63u8; 16])).await;
    let mounted = (
        RepositoryId::from([0xc1u8; 16]),
        Hash::from_u64(0xc1),
        BranchId::default(),
    );

    let file = seed(handle, ROOT_NODE, "file.txt", LoreNodeType::File).await;
    register_link_row(handle, file, mounted, LinkFlags::NoFlags).await;

    let other = add_bare_link_node(
        handle,
        ROOT_NODE,
        "other",
        (RepositoryId::from([0xc2u8; 16]), mounted.1, ROOT_NODE),
    )
    .await;
    register_link_row(handle, other, mounted, LinkFlags::NoFlags).await;

    let staged = add_bare_link_node(
        handle,
        ROOT_NODE,
        "staged",
        (mounted.0, mounted.1, ROOT_NODE),
    )
    .await;
    settle(handle, &[staged]).await;
    let (status, events) = run_delete(
        handle,
        vec![LoreRevisionTreeDeleteEntry {
            entry_id: 10,
            node_id: staged,
        }],
    )
    .await;
    assert_eq!(
        status, 0,
        "deleting the settled link must succeed, got {events:?}"
    );
    register_link_row(handle, staged, mounted, LinkFlags::NoFlags).await;

    let discarded = add_bare_link_node(
        handle,
        ROOT_NODE,
        "discarded",
        (mounted.0, mounted.1, ROOT_NODE),
    )
    .await;
    let (status, events) = run_delete(
        handle,
        vec![LoreRevisionTreeDeleteEntry {
            entry_id: 11,
            node_id: discarded,
        }],
    )
    .await;
    assert_eq!(
        status, 0,
        "deleting the added link must succeed, got {events:?}"
    );
    register_link_row(handle, discarded, mounted, LinkFlags::NoFlags).await;

    add_bare_link_node(handle, ROOT_NODE, "bare", (mounted.0, mounted.1, ROOT_NODE)).await;
    let live =
        add_bare_link_node(handle, ROOT_NODE, "live", (mounted.0, mounted.1, ROOT_NODE)).await;
    register_link_row(handle, live, mounted, LinkFlags::NoFlags).await;

    let (status, events) = run_link_list(handle, 33).await;

    assert_eq!(status, 0, "listing the links must succeed, got {events:?}");
    assert_eq!(
        link_events(&events),
        vec![(
            33,
            live,
            mounted.0,
            mounted.1,
            BranchId::default(),
            0,
            ROOT_NODE,
            LoreErrorCode::None,
        )],
    );
    release(handle, store_handle_id);
}

/// An unknown handle completes with `INVALID_ARGUMENTS` and reports no link.
#[tokio::test]
async fn link_list_on_an_unknown_handle_fails_with_invalid_arguments() {
    let (status, events) = run_link_list(LoreRevisionTree::INVALID, 34).await;

    assert_eq!(status, LoreErrorCode::InvalidArguments as i32);
    assert!(
        link_events(&events).is_empty(),
        "no link to report: {events:?}"
    );
    assert_eq!(
        complete_statuses(&events),
        vec![LoreErrorCode::InvalidArguments as i32]
    );
}

/// A link list the call cannot read completes it with `INTERNAL`, reporting no link.
#[tokio::test]
async fn link_list_of_a_link_list_that_cannot_be_read_fails_with_internal() {
    let (linked, committer) =
        linked_revision("link-list-unreadable", Partition::from([0x64u8; 16])).await;
    let handle = load_tree_at(linked.store, linked.partition, linked.revision).await;
    obliterate_link_list(handle, linked.store, linked.partition).await;

    let (status, events) = run_link_list(handle, 35).await;

    assert_eq!(status, LoreErrorCode::Internal as i32, "got {events:?}");
    assert!(
        link_events(&events).is_empty(),
        "no link to report: {events:?}"
    );
    assert_eq!(
        complete_statuses(&events),
        vec![LoreErrorCode::Internal as i32]
    );
    lore::revision_tree::handle::unregister(handle);
    release(committer, linked.store.handle_id);
}
