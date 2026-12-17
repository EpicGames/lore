// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_storage_upload` of content held locally that the remote does not take.

use std::sync::Arc;

use lore::interface::LoreGlobalArgs;
use lore::storage::handle;
use lore::storage::upload::LoreStorageUploadArgs;
use lore::storage::upload::LoreStorageUploadItem;
use lore::storage::upload::upload;
use lore_base::error::NotAuthorized;
use lore_base::types::Address;
use lore_base::types::Partition;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_storage::immutable_store::query_one;
use lore_storage::store_types::StoreMatch;
use lore_storage::store_types::StoreMatchResult;
use lore_transport::ProtocolError;
use lore_transport::test_util::StubPeer;

use super::put_payload;
use crate::call::test_support::recording_callback;
use crate::call::test_support::take_recorded;
use crate::revision_graph::support::NamingRevision;
use crate::revision_graph::support::QueryAnswer;
use crate::revision_graph::support::close_handle;
use crate::revision_graph::support::store_with_remote_storage;

/// The id, address, `already_durable` and error code of an upload item's terminal event.
type ItemOutcome = (u64, Address, u8, i32);

/// What an upload call to a remote that refuses every upload reported.
struct Refused {
    status: i32,
    outcomes: Vec<ItemOutcome>,
    peer: Arc<StubPeer>,
    stored: StoreMatchResult,
}

/// Uploads one item for each of `ids`, all naming the same content held locally, to a remote that
/// refuses every upload as not authorized. The outcomes are in id order.
async fn upload_to_a_refusing_remote(ids: &[u64]) -> Refused {
    let partition = Partition::from([0x7A; 16]);
    let peer = Arc::new(StubPeer::default().with_put_refusal(ProtocolError::from(NotAuthorized)));
    let store = Arc::new(
        store_with_remote_storage(
            partition,
            NamingRevision::new(QueryAnswer::NotFound),
            vec![peer.clone()],
        )
        .await,
    );
    let address = put_payload(
        &store.immutable,
        partition,
        b"content the remote refuses",
        0,
    )
    .await;
    let handle = handle::register(store.clone());
    let (sink, callback) = recording_callback();
    let items = ids
        .iter()
        .map(|&id| LoreStorageUploadItem {
            id,
            partition,
            address,
        })
        .collect();

    let status = upload(
        LoreGlobalArgs::default(),
        LoreStorageUploadArgs {
            handle,
            items: LoreArray::from_vec(items),
        },
        callback,
    )
    .await;
    close_handle(handle).await;

    let mut outcomes: Vec<ItemOutcome> = take_recorded(&sink)
        .iter()
        .filter_map(|event| match event {
            LoreEvent::StorageUploadItemComplete(data) => Some((
                data.id,
                data.address,
                data.already_durable,
                data.error.error_code,
            )),
            _ => None,
        })
        .collect();
    outcomes.sort_by_key(|outcome| outcome.0);
    let stored = query_one(&store.immutable, partition, address)
        .await
        .expect("query the uploaded address");
    Refused {
        status,
        outcomes,
        peer,
        stored,
    }
}

/// The outcome of item `id` whose upload the remote did not take.
fn not_taken(id: u64) -> ItemOutcome {
    (id, Address::default(), 0, LoreErrorCode::Internal as i32)
}

/// Asserts that the local entry is held whole and not durable.
fn assert_held_not_durable(stored: &StoreMatchResult) {
    assert_eq!(stored.match_made, StoreMatch::MatchFull);
    assert!(stored.stored_local);
    assert!(!stored.stored_durable);
}

/// An item whose upload the remote refuses reports `Internal` with the zero address and
/// `already_durable = 0`, fails the call, and leaves its local entry held and not durable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_the_remote_refuses_fails_the_item_internal() {
    let refused = upload_to_a_refusing_remote(&[1]).await;

    assert_eq!(
        refused.peer.put_requests(),
        1,
        "the upload reached the remote"
    );
    assert_eq!(refused.peer.puts(), 0);
    assert_eq!(refused.outcomes, [not_taken(1)]);
    assert_eq!(refused.status, LoreErrorCode::Internal as i32);
    assert_held_not_durable(&refused.stored);
}

/// Two items of one call naming the same content each report `Internal` when the remote refuses
/// it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn items_naming_content_the_remote_refuses_each_fail_internal() {
    let refused = upload_to_a_refusing_remote(&[1, 2]).await;

    assert!(
        refused.peer.put_requests() >= 1,
        "the upload reached the remote"
    );
    assert_eq!(refused.peer.puts(), 0);
    assert_eq!(refused.outcomes, [not_taken(1), not_taken(2)]);
    assert_eq!(refused.status, LoreErrorCode::Internal as i32);
    assert_held_not_durable(&refused.stored);
}
