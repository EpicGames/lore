// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use bytes::Bytes;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Hash;
use lore_revision::node::*;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::state::allow_all_repositories;
use lore_revision::state::*;
use lore_storage::FlushOptions;
use lore_storage::hash;

use crate::fs::filesystem_provider::setup_test_execution;

/// A state with no serialized link list, so the registry lives only in the runtime copy and
/// every read has to come from there.
pub(crate) async fn null_repository() -> Arc<RepositoryContext> {
    null_repository_excluding(&[]).await
}

/// [`null_repository`] whose ignore filter excludes `globs`.
pub(crate) async fn null_repository_excluding(globs: &[&str]) -> Arc<RepositoryContext> {
    null_repository_filtering(globs, &[]).await
}

/// [`null_repository`] whose view excludes `globs`, and re-includes those starting with `!`.
pub(crate) async fn null_repository_viewing(globs: &[&str]) -> Arc<RepositoryContext> {
    null_repository_filtering(&[], globs).await
}

/// [`null_repository`] whose ignore filter excludes `ignore` and whose view excludes `view`, each
/// re-including the globs starting with `!`.
pub(crate) async fn null_repository_filtering(
    ignore: &[&str],
    view: &[&str],
) -> Arc<RepositoryContext> {
    let immutable_store = lore_storage::local::immutable_store::create(
        None::<&str>,
        lore_storage::local::immutable_store::ImmutableStoreCreateOptions::none(),
        false,
        lore_storage::ImmutableStoreSettings::default(),
    )
    .await
    .expect("in-memory immutable store");
    let mutable_store = lore_storage::local::mutable_store::create(
        None::<&str>,
        lore_storage::MutableStoreSettings::default(),
        immutable_store.clone(),
    )
    .await
    .expect("in-memory mutable store");

    let mut context = RepositoryContext::new_null_context(
        immutable_store,
        mutable_store,
        allow_all_repositories(),
    );
    context.filter = Arc::new(crate::helper::test_filter(ignore, view));
    Arc::new(context)
}

/// Runs `body` against a [`null_repository`], inside the execution scope the State's edits read
/// their globals from.
pub(crate) async fn with_repository<F, Fut>(body: F)
where
    F: FnOnce(Arc<RepositoryContext>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let repository = null_repository().await;
    LORE_CONTEXT
        .scope(setup_test_execution(), body(repository))
        .await;
}

/// Runs `body` against a fresh State over a [`null_repository`], as [`with_repository`] does.
pub(crate) async fn with_state<F, Fut>(body: F)
where
    F: FnOnce(Arc<RepositoryContext>, Arc<State>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    with_repository(|repository| body(repository, State::new())).await;
}

/// A directory record named `name`.
pub(crate) fn directory(name: &str) -> Node {
    Node {
        name_hash: hash::hash_string(name),
        ..Default::default()
    }
}

/// A file record named `name`.
pub(crate) fn file(name: &str) -> Node {
    Node {
        flags: NodeFlags::File.bits(),
        name_hash: hash::hash_string(name),
        ..Default::default()
    }
}

/// Adds `node` under `parent` as `name`.
pub(crate) async fn add(
    state: &State,
    repository: &Arc<RepositoryContext>,
    parent: NodeID,
    node: Node,
    name: &str,
) -> NodeID {
    state
        .node_add(repository.clone(), parent, node, name)
        .await
        .expect("adding a node succeeds")
}

/// `state` saved to the in-memory store and loaded again: no block is in memory but the ones
/// the load reads, and none is recorded changed.
pub(crate) async fn reload(state: &Arc<State>, repository: &Arc<RepositoryContext>) -> Arc<State> {
    let token = RepositoryWriteToken::in_memory(&InMemoryMarker);
    let signature = state
        .serialize(repository.clone(), &token)
        .await
        .expect("the State serializes");
    State::deserialize(repository.clone(), signature)
        .await
        .expect("the State loads")
}

pub(crate) struct InMemoryMarker;

impl lore_revision::repository::InMemoryContext for InMemoryMarker {}

/// A store that holds every get of the hashes it is told to hold until released, answers every get
/// of the hashes it is told to refuse as missing, and of those it is told to fail with the error it
/// is given, until told to answer them, and counts every get.
pub(crate) struct HoldingStore {
    inner: Arc<dyn lore_storage::ImmutableStore>,
    held: std::sync::Mutex<Vec<Hash>>,
    refused: std::sync::Mutex<Vec<Hash>>,
    /// Each hash whose gets fail, and the error they answer.
    failing: std::sync::Mutex<Vec<(Hash, lore_storage::StoreError)>>,
    released: tokio::sync::Notify,
    /// Whether a get began to wait since the last release.
    waiting: tokio::sync::watch::Sender<bool>,
    gets: std::sync::atomic::AtomicUsize,
}

impl HoldingStore {
    /// A store over `inner`, holding and refusing nothing yet.
    pub(crate) fn over(inner: Arc<dyn lore_storage::ImmutableStore>) -> Arc<Self> {
        Arc::new(HoldingStore {
            inner,
            held: std::sync::Mutex::new(Vec::new()),
            refused: std::sync::Mutex::new(Vec::new()),
            failing: std::sync::Mutex::new(Vec::new()),
            released: tokio::sync::Notify::new(),
            waiting: tokio::sync::watch::Sender::new(false),
            gets: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Answers every later get of `hash` as missing, until told to [`answer`](Self::answer) it.
    pub(crate) fn refuse(&self, hash: Hash) {
        self.refused.lock().expect("refused hashes").push(hash);
    }

    /// Answers every later get of `hash` with `error`, until told to [`answer`](Self::answer) it.
    pub(crate) fn fail(&self, hash: Hash, error: lore_storage::StoreError) {
        (self.failing.lock().expect("failing hashes")).push((hash, error));
    }

    /// Ends the refusal and the failure of `hash`, so later gets of it pass to the store it wraps,
    /// still waiting while it is held.
    pub(crate) fn answer(&self, hash: Hash) {
        self.refused
            .lock()
            .expect("refused hashes")
            .retain(|refused| *refused != hash);
        (self.failing.lock().expect("failing hashes")).retain(|(failing, _)| *failing != hash);
    }

    /// The error a get of `hash` answers in place of the store it wraps: missing where it is
    /// refused.
    fn failure(&self, hash: &Hash) -> Option<lore_storage::StoreError> {
        if self.refused.lock().expect("refused hashes").contains(hash) {
            return Some(lore_storage::StoreError::from(lore_base::error::NotFound));
        }
        let failing = self.failing.lock().expect("failing hashes");
        failing
            .iter()
            .find(|(failing, _)| failing == hash)
            .map(|(_, error)| error.clone())
    }

    pub(crate) fn gets(&self) -> usize {
        self.gets.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn hold(&self, hash: Hash) {
        self.held.lock().expect("held hashes").push(hash);
    }

    pub(crate) fn release(&self) {
        {
            let mut held = self.held.lock().expect("held hashes");
            held.clear();
            self.waiting.send_replace(false);
        }
        self.released.notify_waiters();
    }

    /// Waits until a get waits to be released.
    pub(crate) async fn get_held(&self) {
        self.waiting
            .subscribe()
            .wait_for(|waiting| *waiting)
            .await
            .expect("the store keeps the sender");
    }

    async fn wait_while_held(&self, hash: &Hash) {
        loop {
            let released = self.released.notified();
            {
                let held = self.held.lock().expect("held hashes");
                if !held.contains(hash) {
                    return;
                }
                self.waiting.send_replace(true);
            }
            released.await;
        }
    }
}

#[async_trait::async_trait]
impl lore_storage::ImmutableStore for HoldingStore {
    /// Joins the claim of the store this one wraps.
    async fn hold_for_command(
        self: Arc<Self>,
    ) -> Result<Option<lore_storage::local::store_lock::StoreGuard>, lore_storage::StoreError> {
        self.inner.clone().hold_for_command().await
    }

    async fn get(
        self: Arc<Self>,
        partition: lore_base::types::Partition,
        address: Address,
    ) -> Result<lore_storage::StoreGetData, lore_storage::StoreError> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(error) = self.failure(&address.hash) {
            return Err(error);
        }
        self.wait_while_held(&address.hash).await;
        self.inner.clone().get(partition, address).await
    }

    async fn query(
        self: Arc<Self>,
        partition: lore_base::types::Partition,
        addresses: &[Address],
        results: &mut [lore_storage::StoreMatchResult],
    ) -> Result<(), lore_storage::StoreError> {
        self.inner
            .clone()
            .query(partition, addresses, results)
            .await
    }

    async fn get_metadata(
        self: Arc<Self>,
        partition: lore_base::types::Partition,
        address: Address,
    ) -> Result<lore_storage::StoreGetData, lore_storage::StoreError> {
        self.inner.clone().get_metadata(partition, address).await
    }

    async fn put(
        self: Arc<Self>,
        partition: lore_base::types::Partition,
        address: Address,
        fragment: lore_base::types::Fragment,
        payload: Option<Bytes>,
        force: bool,
    ) -> Result<(), lore_storage::StoreError> {
        self.inner
            .clone()
            .put(partition, address, fragment, payload, force)
            .await
    }

    async fn obliterate(
        self: Arc<Self>,
        partition: lore_base::types::Partition,
        address: Address,
        stats: Arc<lore_storage::StoreObliterateStats>,
    ) -> Result<(), lore_storage::StoreError> {
        self.inner
            .clone()
            .obliterate(partition, address, stats)
            .await
    }

    async fn evict(
        self: Arc<Self>,
        max_capacity: usize,
        sync_data: bool,
        sink: Option<lore_storage::gc_event::GcEventSinkRef>,
    ) -> Result<usize, lore_storage::StoreError> {
        self.inner
            .clone()
            .evict(max_capacity, sync_data, sink)
            .await
    }

    async fn compact(
        self: Arc<Self>,
        max_size: usize,
        at: Option<usize>,
        sync_data: bool,
        sink: Option<lore_storage::gc_event::GcEventSinkRef>,
    ) -> Result<Option<usize>, lore_storage::StoreError> {
        self.inner
            .clone()
            .compact(max_size, at, sync_data, sink)
            .await
    }

    async fn compact_resume_at(self: Arc<Self>) -> Option<usize> {
        self.inner.clone().compact_resume_at().await
    }

    fn max_query_batch(&self) -> Option<usize> {
        self.inner.max_query_batch()
    }

    async fn flush(self: Arc<Self>, options: FlushOptions) -> Result<(), lore_storage::StoreError> {
        self.inner.clone().flush(options).await
    }

    async fn verify(self: Arc<Self>, heal: bool) -> Result<(), lore_storage::StoreError> {
        self.inner.clone().verify(heal).await
    }

    async fn copy(
        self: Arc<Self>,
        source_partition: lore_base::types::Partition,
        source_address: Address,
        destination_partition: lore_base::types::Partition,
        destination_context: lore_base::types::Context,
        behavior: lore_storage::immutable_store::CopyBehavior,
    ) -> Result<(), lore_storage::StoreError> {
        self.inner
            .clone()
            .copy(
                source_partition,
                source_address,
                destination_partition,
                destination_context,
                behavior,
            )
            .await
    }
}
