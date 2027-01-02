// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Writes of one content under several contexts, which share a single upload of its payload per
//! session, store and partition.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use lore_base::error::NotFound;
use lore_storage::MutableStore;
use lore_storage::test_util::CallGate;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::ImmutableCall;
use lore_storage::write_stats::FragmentWriteCounts;
use lore_storage::write_stats::FragmentWriteStats;
use lore_transport::ProtocolError;
use lore_transport::test_util::StubPeer;

use super::*;
use crate::store_fixture::WAIT_FOR_LIMIT;
use crate::store_fixture::wait_for;

/// How many writes of one content each test makes.
const WRITERS: u8 = 6;

/// The context of the `index`th write.
fn context(index: u8) -> Context {
    Context::from([index + 1; 16])
}

/// The content every write stores.
fn content() -> Vec<u8> {
    pseudo_random_content(48 * 1024)
}

/// The address of [`content`] under a context no write uses, for an upload the test holds.
fn held_address() -> Address {
    Address {
        hash: lore_storage::hash::hash_slice(&content()),
        context: Context::from([0xEE; 16]),
    }
}

/// A peer that holds [`held_address`], representing the state after the upload held by the test
/// completes.
fn peer_holding_the_upload() -> StubPeer {
    StubPeer::default().with_held(vec![(
        held_address(),
        Fragment {
            flags: FragmentFlags::PayloadCompressedLZ4.bits(),
            size_payload: 1000,
            size_content: content().len() as u64,
        },
    )])
}

/// Asserts that `peer` holds every write's address of [`content`].
async fn assert_peer_holds_every_write(peer: &StubPeer) {
    let hash = lore_storage::hash::hash_slice(&content());
    for index in 0..WRITERS {
        let address = Address {
            hash,
            context: context(index),
        };
        lore_transport::Storage::get_metadata(peer, 0, &address)
            .await
            .unwrap_or_else(|err| panic!("the peer holds write {index}'s address: {err:?}"));
    }
}

/// The destination and address of a write, which its [`WriteTarget`] borrows.
struct UploadTarget {
    destination: WriteDestination,
    address: Address,
}

impl UploadTarget {
    fn target(&self) -> WriteTarget<'_> {
        WriteTarget::new(&self.destination, &self.address)
    }
}

/// The guard of the upload of `target`'s content.
fn hold_upload(target: &UploadTarget) -> UploadGuard<'_> {
    try_acquire_upload(target.target())
        .unwrap_or_else(|_| panic!("no upload of the content is in flight"))
}

/// The target of a write of `address` in `partition` of `store` through `session`.
fn upload_target(
    session: &Arc<StorageSession>,
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    address: Address,
) -> UploadTarget {
    UploadTarget {
        destination: WriteDestination {
            store: store.clone(),
            partition,
            session: Some(session.clone()),
            writes: WriteContext::none(),
        },
        address,
    }
}

/// Lands the upload `held` stands for, of `address` of [`content`] in `partition` of `store`, as
/// the write uploading it leaves it: the payload in the local store, and the peer holding it
/// durably.
async fn land_upload(
    held: &mut UploadGuard<'_>,
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    address: Address,
) {
    write_content(
        store.clone(),
        partition,
        address.context,
        Bytes::from(content()),
        WriteOptions::default(),
        None,
        WriteContext::none(),
        None,
    )
    .await
    .expect("store the upload's content locally");
    let mut fragment = store
        .clone()
        .get_metadata(partition, address)
        .await
        .expect("read the upload's entry")
        .fragment;
    fragment.flags |= FragmentFlags::PayloadStoredDurable.bits();
    store
        .clone()
        .put(partition, address, fragment, None, false)
        .await
        .expect("mark the upload's entry durable");
    held.mark_landed();
    held.mark_held_local();
}

/// Dispatches the `index`th write of [`content`] into `partition` of `store` through `session`, on
/// `tracker`.
async fn dispatch_write(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    session: &Arc<StorageSession>,
    tracker: &Arc<WriteTracker>,
    index: u8,
) {
    dispatch_write_with(
        store,
        partition,
        session,
        WriteOptions::default().with_remote_write(),
        WriteContext::tracked(Some(tracker.clone()), None),
        index,
    )
    .await;
}

/// Dispatches the `index`th write of [`content`] into `partition` of `store` through `session`,
/// with `options`, on `writes`.
async fn dispatch_write_with(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    session: &Arc<StorageSession>,
    options: WriteOptions,
    writes: WriteContext,
    index: u8,
) {
    write_content(
        store.clone(),
        partition,
        context(index),
        Bytes::from(content()),
        options,
        Some(session.clone()),
        writes,
        None,
    )
    .await
    .expect("dispatch the write");
}

/// Dispatches [`WRITERS`] writes of [`content`], each under a context of its own, into `partition`
/// of `store` through `session`, on `tracker`.
async fn dispatch_writes(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    session: &Arc<StorageSession>,
    tracker: &Arc<WriteTracker>,
) {
    for index in 0..WRITERS {
        dispatch_write(store, partition, session, tracker, index).await;
    }
}

/// A peer that holds every upload request at a gate, and the gate.
fn gated(peer: StubPeer) -> (Arc<StubPeer>, Arc<tokio::sync::Semaphore>) {
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    (Arc::new(peer.with_put_gate(gate.clone())), gate)
}

/// Dispatches [`WRITERS`] writes of [`content`] into `partition` of `store` through `session` on
/// `peer`, on `tracker`: the first, then the others once its upload reaches `gate`. Opens the gate
/// once every other write waits on that upload.
async fn dispatch_behind_the_first_upload(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    session: &Arc<StorageSession>,
    tracker: &Arc<WriteTracker>,
    peer: &StubPeer,
    gate: &tokio::sync::Semaphore,
) {
    dispatch_write(store, partition, session, tracker, 0).await;
    wait_for(async || peer.put_requests() == 1, "the first write uploads").await;
    for index in 1..WRITERS {
        dispatch_write(store, partition, session, tracker, index).await;
    }
    let first = lore_storage::hash::hash_slice(&content());
    wait_for(
        async || upload_waiters(session, store, partition, first) == usize::from(WRITERS) - 1,
        "every other write waits on the upload",
    )
    .await;
    gate.add_permits(tokio::sync::Semaphore::MAX_PERMITS / 2);
}

/// Waits until `waiters` writes wait on the upload `held` guards.
async fn until_waiting(held: &UploadGuard<'_>, waiters: usize) {
    wait_for(
        async || held.waiters() == waiters,
        "every write waits on the upload in flight",
    )
    .await;
}

/// The resolution of each write's address in `partition` of `store`.
async fn resolved(store: &Arc<dyn ImmutableStore>, partition: Partition) -> Vec<StoreMatchResult> {
    let hash = lore_storage::hash::hash_slice(&content());
    let mut resolved = Vec::new();
    for index in 0..WRITERS {
        let address = Address {
            hash,
            context: context(index),
        };
        resolved.push(
            query_one(store, partition, address)
                .await
                .expect("query the write's address"),
        );
    }
    resolved
}

/// Asserts that every write's address in `partition` of `store` is held durably.
async fn assert_all_durable(store: &Arc<dyn ImmutableStore>, partition: Partition) {
    for resolution in resolved(store, partition).await {
        assert_eq!(resolution.match_made, StoreMatch::MatchFull);
        assert!(resolution.stored_durable);
    }
}

/// Writes of one content under several contexts at once send its payload once between them, and
/// each of the others duplicates the association that upload leaves.
#[tokio::test]
async fn writes_of_one_content_send_its_payload_once() {
    let partition = Partition::from([0x71; 16]);
    let (_dir, store) = make_test_store().await;
    let (peer, gate) = gated(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());

    dispatch_behind_the_first_upload(&store, partition, &session, &tracker, &peer, &gate).await;
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), 1, "one write sends the payload");
    assert_eq!(peer.copies(), usize::from(WRITERS) - 1);
    assert_all_durable(&store, partition).await;
}

/// Writes of one content whose addresses the local store already holds, not durable, send its
/// payload once between them as well.
#[tokio::test]
async fn writes_of_content_held_locally_send_its_payload_once() {
    let partition = Partition::from([0x76; 16]);
    let (_dir, store) = make_test_store().await;
    for index in 0..WRITERS {
        write_content(
            store.clone(),
            partition,
            context(index),
            Bytes::from(content()),
            WriteOptions::default(),
            None,
            WriteContext::none(),
            None,
        )
        .await
        .expect("store the content locally");
    }
    let (peer, gate) = gated(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());

    dispatch_behind_the_first_upload(&store, partition, &session, &tracker, &peer, &gate).await;
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), 1, "one write sends the payload");
    assert_eq!(peer.copies(), usize::from(WRITERS) - 1);
    assert_all_durable(&store, partition).await;
}

/// Writes whose copy from an association the local store knows in another partition the session
/// cannot copy from wait on the upload of the content in flight, and copy what it leaves.
#[tokio::test]
async fn writes_whose_known_copy_is_refused_wait_on_the_upload_in_flight() {
    let partition = Partition::from([0x79; 16]);
    let (_dir, store) = make_test_store().await;
    let elsewhere = Partition::from([0x7A; 16]);
    let uploader = Arc::new(StubPeer::default());
    write_content(
        store.clone(),
        elsewhere,
        context(0),
        Bytes::from(content()),
        WriteOptions::default().with_remote_write(),
        Some(Arc::new(uploader.session(elsewhere))),
        WriteContext::none(),
        None,
    )
    .await
    .expect("store the content durably in another partition");
    let known = query_one(
        &store,
        partition,
        Address {
            hash: lore_storage::hash::hash_slice(&content()),
            context: context(0),
        },
    )
    .await
    .expect("resolve the content in the write's partition");
    assert_eq!(known.match_made, StoreMatch::MatchHash);
    assert_eq!(known.partition, elsewhere);
    let peer = Arc::new(peer_holding_the_upload());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let mut held = hold_upload(&target);

    dispatch_writes(&store, partition, &session, &tracker).await;
    until_waiting(&held, usize::from(WRITERS)).await;
    held.mark_landed();
    drop(held);
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), 0);
    assert_eq!(
        peer.copies(),
        usize::from(WRITERS),
        "each copies what the upload left"
    );
    assert_all_durable(&store, partition).await;
    assert_peer_holds_every_write(&peer).await;
}

/// Writes waiting on an upload that ends without the content durable each upload it, and the
/// content ends durable under every context.
#[tokio::test]
async fn writes_waiting_on_a_failed_upload_each_upload_it() {
    let partition = Partition::from([0x7D; 16]);
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let held = hold_upload(&target);

    dispatch_writes(&store, partition, &session, &tracker).await;
    until_waiting(&held, usize::from(WRITERS)).await;
    drop(held);
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), usize::from(WRITERS));
    assert_eq!(peer.copies(), 0);
    assert_all_durable(&store, partition).await;
}

/// Writes waiting on an upload that lands copy the association it leaves, and send no payload,
/// whether or not the local store holds the uploaded address.
#[tokio::test]
async fn writes_waiting_on_a_landed_upload_copy_it() {
    let partition = Partition::from([0x7E; 16]);
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(peer_holding_the_upload());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let mut held = hold_upload(&target);

    dispatch_writes(&store, partition, &session, &tracker).await;
    until_waiting(&held, usize::from(WRITERS)).await;
    held.mark_landed();
    drop(held);
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), usize::from(WRITERS));
    assert_all_durable(&store, partition).await;
    assert_peer_holds_every_write(&peer).await;
}

/// Writes waiting on an upload the peer throttled send nothing, and keep the content locally, not
/// durable, for a later push.
#[tokio::test]
async fn writes_waiting_on_a_throttled_upload_keep_the_content_local() {
    let partition = Partition::from([0x72; 16]);
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let mut held = hold_upload(&target);

    dispatch_writes(&store, partition, &session, &tracker).await;
    until_waiting(&held, usize::from(WRITERS)).await;
    held.mark_throttled();
    drop(held);
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), 0);
    for resolution in resolved(&store, partition).await {
        assert_eq!(resolution.match_made, StoreMatch::MatchFull);
        assert!(resolution.stored_local);
        assert!(!resolution.stored_durable);
    }
}

/// An upload that runs out of retries while the peer answers `SlowDown` is the only one sent: the
/// writes of the same content waiting on it send nothing.
#[tokio::test(start_paused = true)]
async fn a_throttled_upload_is_not_sent_again_by_the_writes_waiting_on_it() {
    let partition = Partition::from([0x73; 16]);
    let (_dir, store) = make_test_store().await;
    let (peer, gate) = gated(StubPeer::default().with_put_slow_downs(usize::MAX));
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());

    dispatch_behind_the_first_upload(&store, partition, &session, &tracker, &peer, &gate).await;
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(
        peer.put_requests(),
        lore_storage::store_retry().limit() + 1,
        "one write's attempts reach the peer"
    );
    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), 0, "no waiting write asks for a copy");
    for resolution in resolved(&store, partition).await {
        assert!(resolution.stored_local);
        assert!(!resolution.stored_durable);
    }
}

/// Writes waiting on an upload the peer refused, which leaves its address held locally and not
/// durable, copy nothing from it and each upload the content.
#[tokio::test]
async fn writes_waiting_on_a_refused_upload_each_upload_it() {
    let partition = Partition::from([0x80; 16]);
    let (_dir, store) = make_test_store().await;
    let (peer, gate) =
        gated(StubPeer::default().with_put_refusal(ProtocolError::internal("refused")));
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());

    dispatch_behind_the_first_upload(&store, partition, &session, &tracker, &peer, &gate).await;
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(
        peer.put_requests(),
        usize::from(WRITERS),
        "each write uploads"
    );
    assert_eq!(
        peer.copies(),
        0,
        "no write copies an association the peer lacks"
    );
    for resolution in resolved(&store, partition).await {
        assert_eq!(resolution.match_made, StoreMatch::MatchFull);
        assert!(resolution.stored_local);
        assert!(!resolution.stored_durable);
    }
}

/// Writes whose copy from the association a shared upload left is refused each upload the payload
/// themselves, and the content ends durable.
#[tokio::test]
async fn writes_whose_copy_after_the_upload_is_refused_upload_it() {
    let partition = Partition::from([0x7B; 16]);
    let (_dir, store) = make_test_store().await;
    let (peer, gate) =
        gated(StubPeer::default().with_copy_answers(0, Some(ProtocolError::from(NotFound))));
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());

    dispatch_behind_the_first_upload(&store, partition, &session, &tracker, &peer, &gate).await;
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), usize::from(WRITERS));
    assert_eq!(peer.copies(), usize::from(WRITERS) - 1);
    assert_all_durable(&store, partition).await;
}

/// Writes whose copy from the association a shared upload left the peer throttles through every
/// retry send no payload, and keep the content locally, not durable.
#[tokio::test(start_paused = true)]
async fn writes_whose_copy_after_the_upload_is_throttled_keep_the_content_local() {
    let partition = Partition::from([0x7C; 16]);
    let (_dir, store) = make_test_store().await;
    let (peer, gate) = gated(StubPeer::default().with_copy_answers(usize::MAX, None));
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());

    dispatch_behind_the_first_upload(&store, partition, &session, &tracker, &peer, &gate).await;
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(peer.puts(), 1, "only the shared upload sends the payload");
    assert_eq!(
        peer.copies(),
        (usize::from(WRITERS) - 1) * (lore_storage::store_retry().limit() + 1),
        "each other write asks for a copy through every retry"
    );
    let resolutions = resolved(&store, partition).await;
    assert!(
        resolutions[0].stored_durable,
        "the uploaded address is durable"
    );
    for resolution in &resolutions[1..] {
        assert_eq!(resolution.match_made, StoreMatch::MatchFull);
        assert!(resolution.stored_local);
        assert!(!resolution.stored_durable);
    }
}

/// A resolved write that copies the association a shared upload left, rather than uploading,
/// publishes its key on its own: the copy carries none.
#[tokio::test]
async fn a_resolved_write_that_copies_publishes_its_key_on_its_own() {
    let partition = Partition::from([0x7F; 16]);
    let (_dir, store) = make_test_store().await;
    let mutable = lore_storage::local::mutable_store::create(
        None::<&str>,
        lore_storage::MutableStoreSettings::default(),
        store.clone(),
    )
    .await
    .expect("create the mutable store");
    let peer = Arc::new(peer_holding_the_upload());
    let session = Arc::new(peer.session(partition));
    let key = lore_storage::hash::hash_slice(b"a key published beside a copy");
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let mut held = hold_upload(&target);

    let write = lore_base::lore_spawn!(write_resolved(
        store.clone(),
        mutable.clone(),
        partition,
        key,
        context(0),
        Bytes::from(content()),
        WriteOptions::default().with_remote_write(),
        Some(session.clone()),
        WriteContext::none(),
    ));
    until_waiting(&held, 1).await;
    held.mark_landed();
    drop(held);
    let result = tokio::time::timeout(Duration::from_secs(10), write)
        .await
        .expect("the write completes")
        .expect("the write task completes")
        .expect("the resolved write succeeds");

    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), 1);
    assert!(result.stored_durable);
    assert!(!result.published, "no upload carried the key");
    assert_eq!(
        peer.mutable_stores(),
        vec![key],
        "the key is published on its own"
    );
    assert_eq!(
        mutable
            .load(partition, key, lore_base::types::KeyType::Resolve)
            .await
            .expect("load the local mapping"),
        result.address.hash
    );
}

/// A write that asks the remote first, beside an upload of its content in flight, is recorded
/// durable where the peer holds its own address, without waiting on that upload.
#[tokio::test]
async fn a_write_asking_the_remote_first_does_not_wait_on_the_upload() {
    let partition = Partition::from([0x81; 16]);
    let (_dir, store) = make_test_store().await;
    let content = content();
    let held = Address {
        hash: lore_storage::hash::hash_slice(&content),
        context: context(1),
    };
    let fragment = Fragment {
        flags: FragmentFlags::PayloadCompressedLZ4.bits(),
        size_payload: 1000,
        size_content: content.len() as u64,
    };
    let (peer, gate) = gated(StubPeer::default().with_held(vec![(held, fragment)]));
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let querying = WriteOptions::default()
        .with_remote_write()
        .with_remote_query();
    write_content(
        store.clone(),
        partition,
        context(0),
        Bytes::from(content.clone()),
        querying,
        Some(session.clone()),
        WriteContext::tracked(Some(tracker.clone()), None),
        None,
    )
    .await
    .expect("dispatch the first write");
    wait_for(async || peer.put_requests() == 1, "the first write uploads").await;

    let written = tokio::time::timeout(
        Duration::from_secs(10),
        write_content(
            store.clone(),
            partition,
            context(1),
            Bytes::from(content),
            querying,
            Some(session.clone()),
            WriteContext::none(),
            None,
        ),
    )
    .await
    .expect("the write does not wait on the upload in flight")
    .expect("the write succeeds");
    gate.add_permits(tokio::sync::Semaphore::MAX_PERMITS / 2);
    tracker
        .await_all()
        .await
        .expect("the first write completes");

    assert!(written.stored_durable, "the peer holds the write's address");
    assert_eq!(peer.put_requests(), 1, "only the first write uploads");
}

/// Writes the content to `partition` of `store` through `session`, inline, failing the test if it
/// waits on an upload in flight.
async fn write_without_waiting(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    session: Arc<StorageSession>,
) -> StoreResult {
    tokio::time::timeout(
        Duration::from_secs(10),
        write_content(
            store.clone(),
            partition,
            context(0),
            Bytes::from(content()),
            WriteOptions::default().with_remote_write(),
            Some(session),
            WriteContext::none(),
            None,
        ),
    )
    .await
    .expect("the write does not wait on the upload in flight")
    .expect("the write succeeds")
}

/// A write of content uploading in flight in another partition of the store uploads it without
/// waiting.
#[tokio::test]
async fn a_write_in_another_partition_does_not_wait() {
    let partition = Partition::from([0x74; 16]);
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let elsewhere = Partition::from([0x75; 16]);
    let address = held_address();
    let target = upload_target(&session, &store, elsewhere, address);
    let _held = hold_upload(&target);

    let written = write_without_waiting(&store, partition, session.clone()).await;

    assert!(written.stored_durable);
    assert_eq!(peer.puts(), 1);
}

/// A write of content uploading in flight into another store object, through the same session and
/// partition, uploads it without waiting.
#[tokio::test]
async fn a_write_into_another_store_does_not_wait() {
    let partition = Partition::from([0x82; 16]);
    let (_dir, store) = make_test_store().await;
    let (_other_dir, other) = make_test_store().await;
    let peer = Arc::new(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let address = held_address();
    let target = upload_target(&session, &other, partition, address);
    let _held = hold_upload(&target);

    let written = write_without_waiting(&store, partition, session.clone()).await;

    assert!(written.stored_durable);
    assert_eq!(peer.puts(), 1);
}

/// A write waiting on an upload of its own address, which lands, is recorded durable and held
/// locally, as the upload left it, without a copy.
#[tokio::test]
async fn a_write_waiting_on_an_upload_of_its_own_address_copies_nothing() {
    let partition = Partition::from([0x83; 16]);
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let own = Address {
        hash: lore_storage::hash::hash_slice(&content()),
        context: context(0),
    };
    let target = upload_target(&session, &store, partition, own);
    let mut held = hold_upload(&target);

    let write = lore_base::lore_spawn!(write_content(
        store.clone(),
        partition,
        context(0),
        Bytes::from(content()),
        WriteOptions::default().with_remote_write(),
        Some(session.clone()),
        WriteContext::none(),
        None,
    ));
    until_waiting(&held, 1).await;
    land_upload(&mut held, &store, partition, own).await;
    drop(held);
    let written = tokio::time::timeout(Duration::from_secs(10), write)
        .await
        .expect("the write completes")
        .expect("the write task completes")
        .expect("the write succeeds");

    assert!(written.stored_durable);
    assert!(written.stored_local, "the upload left the payload local");
    assert_eq!(peer.puts(), 0);
    assert_eq!(
        peer.copies(),
        0,
        "nothing is copied onto the write's own address"
    );
}

/// A resolved write waiting on an upload of its own address, which lands, copies nothing and
/// publishes its key on its own.
#[tokio::test]
async fn a_resolved_write_waiting_on_an_upload_of_its_own_address_publishes_its_key() {
    let partition = Partition::from([0x84; 16]);
    let (_dir, store) = make_test_store().await;
    let mutable = lore_storage::local::mutable_store::create(
        None::<&str>,
        lore_storage::MutableStoreSettings::default(),
        store.clone(),
    )
    .await
    .expect("create the mutable store");
    let peer = Arc::new(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let key = lore_storage::hash::hash_slice(b"a key published beside its own address");
    let own = Address {
        hash: lore_storage::hash::hash_slice(&content()),
        context: context(0),
    };
    let target = upload_target(&session, &store, partition, own);
    let mut held = hold_upload(&target);

    let write = lore_base::lore_spawn!(write_resolved(
        store.clone(),
        mutable.clone(),
        partition,
        key,
        context(0),
        Bytes::from(content()),
        WriteOptions::default().with_remote_write(),
        Some(session.clone()),
        WriteContext::none(),
    ));
    until_waiting(&held, 1).await;
    land_upload(&mut held, &store, partition, own).await;
    drop(held);
    let result = tokio::time::timeout(Duration::from_secs(10), write)
        .await
        .expect("the write completes")
        .expect("the write task completes")
        .expect("the resolved write succeeds");

    assert_eq!(result.address, own);
    assert!(result.stored_durable);
    assert!(!result.published, "no upload carried the key");
    assert_eq!(peer.puts(), 0);
    assert_eq!(
        peer.copies(),
        0,
        "nothing is copied onto the write's own address"
    );
    assert_eq!(
        peer.mutable_stores(),
        vec![key],
        "the key is published on its own"
    );
    let resolution = query_one(&store, partition, own)
        .await
        .expect("query the write's address");
    assert_eq!(resolution.match_made, StoreMatch::MatchFull);
    assert!(resolution.stored_durable);
}

/// A write of content uploading in flight through another session uploads it without waiting.
#[tokio::test]
async fn a_write_through_another_session_does_not_wait() {
    let partition = Partition::from([0x77; 16]);
    let (_dir, store) = make_test_store().await;
    let other = Arc::new(StubPeer::default());
    let target = upload_target(
        &Arc::new(other.session(partition)),
        &store,
        partition,
        held_address(),
    );
    let _held = hold_upload(&target);
    let peer = Arc::new(StubPeer::default());

    let written = write_without_waiting(&store, partition, Arc::new(peer.session(partition))).await;

    assert!(written.stored_durable);
    assert_eq!(peer.puts(), 1);
}

/// An upload's entry is gone by the time its outcome goes out, so every write that found the
/// upload in flight receives that outcome and no write joins an upload that has ended.
#[tokio::test]
async fn an_upload_takes_no_more_writes_once_its_outcome_goes_out() {
    let partition = Partition::from([0x85; 16]);
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(peer_holding_the_upload());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let mut held = hold_upload(&target);
    dispatch_writes(&store, partition, &session, &tracker).await;
    until_waiting(&held, usize::from(WRITERS)).await;

    let in_flight_as_it_ends = Rc::new(Cell::new(None));
    let seen = in_flight_as_it_ends.clone();
    lore_storage::test_util::set_upload_midpoint(move |in_flight| seen.set(Some(in_flight)));
    held.mark_landed();
    drop(held);
    lore_storage::test_util::clear_upload_midpoint();
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(
        in_flight_as_it_ends.get(),
        Some(false),
        "the entry is gone before the outcome goes out"
    );
    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), usize::from(WRITERS));
}

/// Whether the upload a write sends with `options` tells the writes waiting on it that the local
/// store holds its payload, having checked that it landed and names the write's address.
async fn outcome_of_an_upload(partition: Partition, options: WriteOptions) -> bool {
    let (_dir, store) = make_test_store().await;
    let (peer, gate) = gated(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    dispatch_write_with(
        &store,
        partition,
        &session,
        options,
        WriteContext::tracked(Some(tracker.clone()), None),
        0,
    )
    .await;
    wait_for(async || peer.put_requests() == 1, "the write uploads").await;
    let address = Address {
        hash: lore_storage::hash::hash_slice(&content()),
        context: context(0),
    };
    let target = upload_target(&session, &store, partition, address);
    let Err(receiver) = try_acquire_upload(target.target()) else {
        panic!("the write holds the upload of the content");
    };

    gate.add_permits(1);
    let outcome = upload_outcome(receiver).await;
    tracker.await_all().await.expect("the write completes");

    let Some(UploadOutcome::Landed {
        address: uploaded,
        held_local,
    }) = outcome
    else {
        panic!("the upload lands");
    };
    assert_eq!(uploaded, address, "the outcome names the uploaded address");
    held_local
}

/// A write that keeps its payload locally tells the writes waiting on its upload that the local
/// store holds it.
#[tokio::test]
async fn an_upload_kept_locally_says_so_to_the_writes_waiting_on_it() {
    let held_local = outcome_of_an_upload(
        Partition::from([0x86; 16]),
        WriteOptions::default()
            .with_remote_write()
            .with_keep_local(),
    )
    .await;

    assert!(held_local, "the write kept the payload locally");
}

/// A write that keeps no payload locally once it is durable tells the writes waiting on its upload
/// that the local store does not hold it.
#[tokio::test]
async fn an_upload_not_kept_locally_says_so_to_the_writes_waiting_on_it() {
    let held_local = outcome_of_an_upload(
        Partition::from([0x87; 16]),
        WriteOptions::default().with_remote_write(),
    )
    .await;

    assert!(!held_local, "the write kept no payload locally");
}

/// A write waiting on an upload of its own address, which lands with no payload in the local
/// store, `with` these options: what the write answers, and its counts.
async fn wait_on_an_upload_of_its_own_address_not_held_locally(
    partition: Partition,
    options: WriteOptions,
) -> (StoreResult, FragmentWriteCounts, Arc<StubPeer>) {
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(StubPeer::default());
    let session = Arc::new(peer.session(partition));
    let stats = Arc::new(FragmentWriteStats::default());
    let own = Address {
        hash: lore_storage::hash::hash_slice(&content()),
        context: context(0),
    };
    let target = upload_target(&session, &store, partition, own);
    let mut held = hold_upload(&target);

    let write = lore_base::lore_spawn!(write_content(
        store.clone(),
        partition,
        context(0),
        Bytes::from(content()),
        options,
        Some(session.clone()),
        WriteContext::counted(Some(stats.clone())),
        None,
    ));
    until_waiting(&held, 1).await;
    held.mark_landed();
    drop(held);
    let written = tokio::time::timeout(Duration::from_secs(10), write)
        .await
        .expect("the write completes")
        .expect("the write task completes")
        .expect("the write succeeds");
    (written, stats.snapshot(), peer)
}

/// A write waiting on an upload of its own address that left no payload locally is recorded
/// durable, holds no payload itself, and sends nothing.
#[tokio::test]
async fn a_write_waiting_on_an_upload_of_its_own_address_not_held_locally_holds_none() {
    let (written, counts, peer) = wait_on_an_upload_of_its_own_address_not_held_locally(
        Partition::from([0x88; 16]),
        WriteOptions::default().with_remote_write(),
    )
    .await;

    assert!(written.stored_durable);
    assert!(!written.stored_local);
    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), 0);
    assert_eq!(counts.remote_already_durable, 1);
    assert_eq!(counts.remote_writes, 0);
}

/// A write that keeps its payload locally, waiting on an upload of its own address that left none
/// there, stores the payload itself and sends nothing.
#[tokio::test]
async fn a_write_keeping_its_payload_waiting_on_an_upload_of_its_own_address_stores_it() {
    let (written, counts, peer) = wait_on_an_upload_of_its_own_address_not_held_locally(
        Partition::from([0x89; 16]),
        WriteOptions::default()
            .with_remote_write()
            .with_keep_local(),
    )
    .await;

    assert!(written.stored_durable);
    assert!(written.stored_local, "the write stored the payload itself");
    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), 0);
    assert_eq!(counts.remote_already_durable, 1);
    assert_eq!(counts.local_payload_writes, 1);
}

/// Dispatches a resolved write of [`content`] into `store` under the first context, publishing
/// `key`, then the other writes once its upload reaches `gate`, and opens the gate once they all
/// wait on that upload. Answers the resolved write's result.
async fn publish_ahead_of_the_writes(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    peer: &Arc<StubPeer>,
    gate: &tokio::sync::Semaphore,
    key: Hash,
) -> StoreResult {
    let mutable = lore_storage::local::mutable_store::create(
        None::<&str>,
        lore_storage::MutableStoreSettings::default(),
        store.clone(),
    )
    .await
    .expect("create the mutable store");
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());

    let publishing = lore_base::lore_spawn!(write_resolved(
        store.clone(),
        mutable,
        partition,
        key,
        context(0),
        Bytes::from(content()),
        WriteOptions::default().with_remote_write(),
        Some(session.clone()),
        WriteContext::none(),
    ));
    wait_for(
        async || peer.put_requests() == 1,
        "the resolved write uploads",
    )
    .await;
    for index in 1..WRITERS {
        dispatch_write(store, partition, &session, &tracker, index).await;
    }
    let hash = lore_storage::hash::hash_slice(&content());
    wait_for(
        async || upload_waiters(&session, store, partition, hash) == usize::from(WRITERS) - 1,
        "every other write waits on the upload",
    )
    .await;
    gate.add_permits(tokio::sync::Semaphore::MAX_PERMITS / 2);

    let published = publishing
        .await
        .expect("the resolved write task completes")
        .expect("the resolved write succeeds");
    tracker.await_all().await.expect("the writes complete");
    published
}

/// Writes waiting on the upload of a resolved write, which carries its key, copy the association
/// it leaves.
#[tokio::test]
async fn writes_waiting_on_a_publishing_upload_copy_it() {
    let partition = Partition::from([0x8A; 16]);
    let (peer, gate) = gated(StubPeer::default());
    let key = lore_storage::hash::hash_slice(b"a key published by the shared upload");
    let (_dir, store) = make_test_store().await;

    let published = publish_ahead_of_the_writes(&store, partition, &peer, &gate, key).await;

    assert!(published.published, "the upload carried the key");
    assert_eq!(peer.puts(), 1, "one write sends the payload");
    assert_eq!(peer.copies(), usize::from(WRITERS) - 1);
    assert!(
        peer.mutable_stores().is_empty(),
        "no key is published apart"
    );
    assert_all_durable(&store, partition).await;
}

/// Writes waiting on the upload of a resolved write the peer throttled send nothing, and keep the
/// content locally, not durable.
#[tokio::test(start_paused = true)]
async fn writes_waiting_on_a_throttled_publishing_upload_keep_the_content_local() {
    let partition = Partition::from([0x8B; 16]);
    let (peer, gate) = gated(StubPeer::default().with_put_slow_downs(usize::MAX));
    let key = lore_storage::hash::hash_slice(b"a key the throttled upload carried");
    let (_dir, store) = make_test_store().await;

    let published = publish_ahead_of_the_writes(&store, partition, &peer, &gate, key).await;

    assert_kept_local_after_a_throttled_publishing_upload(&store, partition, &peer, published)
        .await;
}

/// Writes waiting on the upload of a resolved write the peer throttled keep the content local
/// where the resolved write's query of the local store holds it up while the paused clock advances
/// past [`WAIT_FOR_LIMIT`].
#[tokio::test(start_paused = true)]
async fn writes_waiting_on_a_throttled_publishing_upload_slow_to_start_keep_the_content_local() {
    let partition = Partition::from([0x90; 16]);
    let (peer, gate) = gated(StubPeer::default().with_put_slow_downs(usize::MAX));
    let key = lore_storage::hash::hash_slice(b"a key the throttled upload carried");
    let (_dir, inner) = make_test_store().await;
    let query = CallGate::new(|call, address| {
        call == ImmutableCall::Query && address.context == context(0)
    });
    let store: Arc<dyn ImmutableStore> =
        HookedImmutableStore::wrap_gated(inner, None, Some(query.clone()), |_, _, _| Ok(()));
    let slow_query = async {
        wait_for(async || query.held() == 1, "the resolved write queries").await;
        tokio::time::sleep(WAIT_FOR_LIMIT + Duration::from_secs(1)).await;
        query.open();
    };

    let (published, ()) = tokio::join!(
        publish_ahead_of_the_writes(&store, partition, &peer, &gate, key),
        slow_query
    );

    assert_kept_local_after_a_throttled_publishing_upload(&store, partition, &peer, published)
        .await;
}

/// Asserts that the resolved write `published`, whose upload the peer throttled through every
/// retry, and the writes that waited on it, sent nothing more and keep the content local, not
/// durable.
async fn assert_kept_local_after_a_throttled_publishing_upload(
    store: &Arc<dyn ImmutableStore>,
    partition: Partition,
    peer: &StubPeer,
    published: StoreResult,
) {
    assert!(!published.stored_durable);
    assert!(!published.published);
    assert_eq!(
        peer.put_requests(),
        lore_storage::store_retry().limit() + 1,
        "only the resolved write's attempts reach the peer"
    );
    assert_eq!(peer.copies(), 0);
    for resolution in resolved(store, partition).await {
        assert_eq!(resolution.match_made, StoreMatch::MatchFull);
        assert!(resolution.stored_local);
        assert!(!resolution.stored_durable);
    }
}

/// Writes that ask the remote first, and find it lacks their addresses, wait on the upload of the
/// content in flight and copy what it leaves.
#[tokio::test]
async fn writes_asking_the_remote_first_that_miss_wait_on_the_upload() {
    let partition = Partition::from([0x8C; 16]);
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(peer_holding_the_upload());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let mut held = hold_upload(&target);

    for index in 0..WRITERS {
        dispatch_write_with(
            &store,
            partition,
            &session,
            WriteOptions::default()
                .with_remote_write()
                .with_remote_query(),
            WriteContext::tracked(Some(tracker.clone()), None),
            index,
        )
        .await;
    }
    until_waiting(&held, usize::from(WRITERS)).await;
    held.mark_landed();
    drop(held);
    tracker.await_all().await.expect("the writes complete");

    assert_eq!(
        peer.metadata_requests(),
        usize::from(WRITERS),
        "each write asks the remote first"
    );
    assert_eq!(peer.puts(), 0);
    assert_eq!(peer.copies(), usize::from(WRITERS));
    assert_all_durable(&store, partition).await;
    assert_peer_holds_every_write(&peer).await;
}

/// Counts for [`WRITERS`] writes waiting on an upload held by the test, after `end` has marked its
/// outcome and the upload has finished.
async fn counts_of_writes_waiting_on(
    partition: Partition,
    end: impl FnOnce(&mut UploadGuard<'_>),
) -> FragmentWriteCounts {
    let (_dir, store) = make_test_store().await;
    let peer = Arc::new(peer_holding_the_upload());
    let session = Arc::new(peer.session(partition));
    let tracker = Arc::new(WriteTracker::new());
    let stats = Arc::new(FragmentWriteStats::default());
    let address = held_address();
    let target = upload_target(&session, &store, partition, address);
    let mut held = hold_upload(&target);

    for index in 0..WRITERS {
        dispatch_write_with(
            &store,
            partition,
            &session,
            WriteOptions::default().with_remote_write(),
            WriteContext::tracked(Some(tracker.clone()), Some(stats.clone())),
            index,
        )
        .await;
    }
    until_waiting(&held, usize::from(WRITERS)).await;
    end(&mut held);
    drop(held);
    tracker.await_all().await.expect("the writes complete");
    stats.snapshot()
}

/// Writes that copy a landed upload count a copy each, and no upload.
#[tokio::test]
async fn writes_copying_a_landed_upload_count_copies() {
    let counts =
        counts_of_writes_waiting_on(Partition::from([0x8D; 16]), |held| held.mark_landed()).await;

    assert_eq!(counts.remote_copy_writes, u64::from(WRITERS));
    assert_eq!(counts.remote_put_writes, 0);
    assert_eq!(counts.remote_writes, u64::from(WRITERS));
}

/// Writes that keep the content local after a throttled upload count an upload that failed each.
#[tokio::test]
async fn writes_after_a_throttled_upload_count_failed_uploads() {
    let counts = counts_of_writes_waiting_on(Partition::from([0x8E; 16]), |held| {
        held.mark_throttled();
    })
    .await;

    assert_eq!(counts.remote_upload_failed, u64::from(WRITERS));
    assert_eq!(counts.remote_writes, 0);
}

/// Writes that upload after a failed upload count an upload each.
#[tokio::test]
async fn writes_after_a_failed_upload_count_their_uploads() {
    let counts = counts_of_writes_waiting_on(Partition::from([0x8F; 16]), |_| {}).await;

    assert_eq!(counts.remote_put_writes, u64::from(WRITERS));
    assert_eq!(counts.remote_copy_writes, 0);
}
