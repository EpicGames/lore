// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use bytes::Bytes;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Partition;
use lore_storage::Fragment;
use lore_storage::ImmutableStore;
use lore_storage::StorageError;

mod call;
mod close;
mod get;
pub(crate) mod get_file;
mod get_resolved;
mod handle;
mod held;
mod lent;
mod lock_interleave;
mod mutable_list;
mod open;
mod put;
mod put_stats;
mod store;
mod upload;

use std::sync::Arc;

use lore::call::setup_execution_with;
use lore::interface::LoreGlobalArgs;
use lore::storage::store::BoundFlags;
use lore::storage::store::StoreInternal;
use lore::storage::store::in_memory_for_tests;
use lore::storage::*;
use lore_base::runtime::LORE_CONTEXT;
use lore_error_set::FfiError;
use lore_revision::protocol::RemoteEndpoint;
use lore_revision::relay::EventDispatcher;
use lore_storage::local::store_lock::StoreHold;

use crate::revision_tree::support::load_tree;

/// Store `payload` whole in `immutable` with the fragment `flags`, returning its address.
async fn put_payload(
    immutable: &Arc<dyn ImmutableStore>,
    partition: Partition,
    payload: &[u8],
    flags: u32,
) -> Address {
    let address = Address {
        hash: lore_storage::hash_slice(payload),
        context: Context::default(),
    };
    let fragment = Fragment {
        flags,
        size_payload: payload.len() as u32,
        size_content: payload.len() as u64,
    };
    immutable
        .clone()
        .put(
            partition,
            address,
            fragment,
            Some(Bytes::copy_from_slice(payload)),
            false,
        )
        .await
        .expect("the payload is stored");
    address
}

fn address_not_found() -> StorageError {
    StorageError::from(lore_base::error::AddressNotFound::from(Address::default()))
}

/// Reduce a whole batch, as the fan-out does one item at a time.
fn reduce(
    results: impl IntoIterator<Item = Result<(), StorageError>>,
    total: usize,
) -> Result<(), StorageError> {
    let mut outcomes = ItemOutcomes::default();
    for result in results {
        outcomes.push(result);
    }
    outcomes.into_call_result(total, "get")
}

#[test]
fn no_failures_reduce_to_success() {
    assert!(reduce([Ok(()), Ok(())], 2).is_ok());
    assert!(reduce([], 0).is_ok());
}

/// The call reports the failing item's own error, not a summary code.
#[test]
fn a_lone_failure_reaches_the_call_unchanged() {
    let err =
        reduce([Err(address_not_found())], 1).expect_err("one failed item must fail the call");

    assert_eq!(
        err.ffi_code(),
        lore_base::error::AddressNotFound::FFI_CODE,
        "the call must carry the item's own code"
    );
    assert!(err.is_address_not_found());
}

/// Severity order, not arrival order, decides which failure stands for the call.
#[test]
fn the_most_actionable_failure_stands_for_the_call() {
    for results in [
        vec![Err(invalid_item("bad item")), Err(address_not_found())],
        vec![Err(address_not_found()), Err(invalid_item("bad item"))],
    ] {
        let err = reduce(results, 2).expect_err("failures must fail the call");
        assert!(
            err.is_invalid_arguments(),
            "InvalidArguments must outrank AddressNotFound, got {err}"
        );
    }
}

/// A miss must never outrank a retry hint, whichever variant it arrived as. A remote lookup
/// reports `NotFound` or `NoRemote` where a local one reports `AddressNotFound`, so all four
/// have to rank as misses, or one absent key hides a `SlowDown` raised by another item.
#[test]
fn a_miss_never_outranks_a_retry_hint() {
    let misses = [
        address_not_found(),
        StorageError::from(lore_base::error::PayloadNotFound { hash: [0u8; 32] }),
        StorageError::from(lore_base::error::NotFound),
        StorageError::from(lore_base::error::NoRemote),
    ];

    for miss in misses {
        let reported = format!("{miss}");
        let err = reduce(
            [
                Err(miss),
                Err(StorageError::from(lore_base::error::SlowDown)),
            ],
            2,
        )
        .expect_err("failures must fail the call");

        assert!(
            err.is_slow_down(),
            "SlowDown must outrank the miss '{reported}', got {err}"
        );
    }
}

/// A batch a cancel left part unstarted fails with `Cancelled`, whatever the items it started
/// reported.
#[test]
fn an_unstarted_item_makes_the_call_cancelled() {
    let mut outcomes = ItemOutcomes::default();
    outcomes.push(Err(invalid_item("bad item")));
    outcomes.push(Ok(()));
    outcomes.push_unstarted(Err(StorageError::from(lore_base::error::Cancelled)));

    let err = outcomes
        .into_call_result(3, "put")
        .expect_err("a batch stopped early fails");

    assert!(err.is_cancelled(), "the call is cancelled, got {err}");
}

/// An item that failed with `Cancelled`, having stopped at a wait of its own, makes the call
/// cancelled whatever the others reported.
#[test]
fn an_item_stopped_at_a_cancel_makes_the_call_cancelled() {
    let err = reduce(
        [
            Err(invalid_item("bad item")),
            Err(StorageError::from(lore_base::error::Cancelled)),
            Ok(()),
        ],
        3,
    )
    .expect_err("a batch with a stopped item fails");

    assert!(err.is_cancelled(), "the call is cancelled, got {err}");
}

/// The failure count reaches the caller on the trace, not in the message.
#[test]
fn the_failure_count_lands_on_the_trace() {
    let err = reduce(
        [Ok(()), Err(address_not_found()), Err(address_not_found())],
        3,
    )
    .expect_err("failures must fail the call");

    assert!(
        err.trace()
            .locations()
            .iter()
            .any(|location| location.context() == Some("2/3 get items failed")),
        "the count must reach the caller as trace context, got {:?}",
        err.trace().locations()
    );
}

/// `drain_in_parallel` is the worker `close_all_handles` and `close_for_connection`
/// invoke after they collect entries. Driving it directly with a hand-built entry list
/// avoids racing against other tests through the process-global registry. Each entry's
/// store gets marked invalid and a flush task spawns.
#[tokio::test]
async fn drain_in_parallel_marks_each_store_invalid() {
    let s1 = in_memory_for_tests("drain-1").await;
    let s2 = in_memory_for_tests("drain-2").await;
    let w1 = Arc::downgrade(&s1);
    let w2 = Arc::downgrade(&s2);

    drain_in_parallel(vec![(1, s1), (2, s2)]).await;

    // The flush task holds an Arc clone, so the strong count may still be > 0 after the
    // drain returns — assert against the invalid flag instead.
    for w in [w1, w2] {
        let invalid = w
            .upgrade()
            .is_none_or(|s| s.invalid.load(std::sync::atomic::Ordering::Acquire));
        assert!(invalid, "store should be marked invalid after drain");
    }
}

/// `handle::drain_for_connection` returns only the entries whose `connection_id` matches.
/// The full `close_for_connection` flow then funnels them through `drain_in_parallel`;
/// this test verifies the registry-side filter without sweeping the live registry's
/// other entries.
#[tokio::test]
async fn drain_for_connection_filter_only_returns_matching_entries() {
    let conn_7_a = build_connection_store(7).await;
    let conn_7_b = build_connection_store(7).await;
    let conn_8 = build_connection_store(8).await;
    let client = in_memory_for_tests("client").await;

    let h_a = lore::storage::handle::register(conn_7_a);
    let h_b = lore::storage::handle::register(conn_7_b);
    let h_8 = lore::storage::handle::register(conn_8);
    let h_client = lore::storage::handle::register(client);

    let drained = lore::storage::handle::drain_for_connection(7);
    let drained_ids: std::collections::HashSet<u64> = drained.iter().map(|(id, _)| *id).collect();
    assert!(drained_ids.contains(&h_a.handle_id));
    assert!(drained_ids.contains(&h_b.handle_id));
    assert!(!drained_ids.contains(&h_8.handle_id));
    assert!(!drained_ids.contains(&h_client.handle_id));
    assert!(lore::storage::handle::immutable_for_test(h_8).is_some());
    assert!(lore::storage::handle::immutable_for_test(h_client).is_some());

    for h in [h_8, h_client] {
        lore::storage::handle::unregister(h);
    }
}

/// Teardown closes the revision tree handles on the connection's storage handles.
/// Handles on another connection, or on none, are left registered.
#[tokio::test]
async fn close_for_connection_closes_the_revision_handles_loaded_on_it() {
    use lore::revision_tree::handle as tree_handle;

    const CONNECTION: u64 = 0x18A;

    let dropped = lore::storage::handle::register(build_connection_store(CONNECTION).await);
    let client = lore::storage::handle::register(in_memory_for_tests("teardown-client").await);
    let on_dropped = load_tree(dropped, Partition::from([0x1Au8; 16])).await;
    let on_client = load_tree(client, Partition::from([0x1Bu8; 16])).await;

    close_for_connection(CONNECTION).await;

    assert!(
        lore::storage::handle::lookup(dropped).is_none(),
        "the connection's storage handle must be closed",
    );
    assert!(
        tree_handle::lookup(on_dropped).is_none(),
        "the revision tree loaded on it must be closed with it",
    );
    assert!(
        tree_handle::lookup(on_client).is_some(),
        "a revision tree on a handle the connection did not own must survive",
    );

    tree_handle::unregister(on_client);
    lore::storage::handle::unregister(client);
}

async fn build_connection_store(connection_id: u64) -> Arc<StoreInternal> {
    Arc::new(
        in_memory_store(None, BoundFlags::default())
            .await
            .with_connection_id(connection_id),
    )
}

/// A storage handle's state over new in-memory stores, reaching `remote` and opened with `bound`.
pub(crate) async fn in_memory_store(
    remote: Option<Arc<RemoteEndpoint>>,
    bound: BoundFlags,
) -> StoreInternal {
    let bare = in_memory_for_tests("in-memory").await;
    StoreInternal::new(
        bare.identity.clone(),
        bare.immutable.clone(),
        bare.mutable.clone(),
        remote,
        bound,
        false,
        StoreHold::default(),
    )
}

/// Runs `body` under an execution context of its own with `globals`, which sends no events.
pub(crate) async fn under_globals<T>(globals: LoreGlobalArgs, body: impl Future<Output = T>) -> T {
    let execution = setup_execution_with(globals, EventDispatcher::no_dispatch());
    LORE_CONTEXT.scope(execution, body).await
}
