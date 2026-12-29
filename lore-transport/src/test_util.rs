// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Stub peers for tests that drive a [`StorageSession`] without a server behind it, a stub
//! repository service for tests that send scope requests, a stub auth service in
//! [`auth_stub`], a test protocol that holds a connect until the test releases it in
//! [`held_protocol`], a revision service whose replies the test scripts in
//! [`revision_server`], lock services whose answers the test scripts in [`lock_server`], a QUIC
//! client's UDP socket that holds back the datagrams it sends in [`holding_socket`], and a writer
//! of messages marked as Lore's stream writers mark them in [`marked_messages`].

pub mod auth_stub;
pub mod held_protocol;
pub mod holding_socket;
pub mod lock_server;
pub mod marked_messages;
pub mod revision_server;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::error::Disconnected;
use lore_base::error::NotFound;
use lore_base::error::SlowDown;
use lore_base::types::*;

use crate::connection::Connection;
use crate::error::ProtocolError;
use crate::error::RepositoryRenameError;
use crate::error::ScopeRequestError;
use crate::error::scope_request_error;
use crate::session::StorageSession;
use crate::traits::Repository;
use crate::traits::Storage;
use crate::types::MetadataSetResult;
use crate::types::RepositoryData;
use crate::types::ScopeLookup;
use crate::types::ScopeQuery;

/// A peer that tracks fragments without storing their payloads and uses them to answer metadata
/// requests. Fragments can be supplied initially, uploaded or copied to it. Like a server, it
/// returns `NotFound` when asked to copy an address it doesn't hold. It serves no payloads, queries
/// or verifications. The `with_` builders set its initial fragments and how it answers metadata,
/// upload and copy requests.
#[derive(Default)]
pub struct StubPeer {
    held: Mutex<Vec<(Address, Fragment)>>,
    metadata_failure: Option<ProtocolError>,
    copy_slow_downs: usize,
    copy_refusal: Option<ProtocolError>,
    put_gate: Option<Arc<tokio::sync::Semaphore>>,
    put_slow_downs: usize,
    put_refusal: Option<ProtocolError>,
    metadata_requests: AtomicUsize,
    put_requests: AtomicUsize,
    puts: AtomicUsize,
    mutable_stores: Mutex<Vec<Hash>>,
    copies: AtomicUsize,
}

impl StubPeer {
    /// Holds `held` to begin with.
    pub fn with_held(mut self, held: Vec<(Address, Fragment)>) -> Self {
        self.held = Mutex::new(held);
        self
    }

    /// Answers every metadata request with `failure`.
    pub fn with_metadata_failure(mut self, failure: ProtocolError) -> Self {
        self.metadata_failure = Some(failure);
        self
    }

    /// Answers the first `slow_downs` copy requests with `SlowDown`, and later ones with `refusal`,
    /// or success if no refusal is set.
    pub fn with_copy_answers(mut self, slow_downs: usize, refusal: Option<ProtocolError>) -> Self {
        self.copy_slow_downs = slow_downs;
        self.copy_refusal = refusal;
        self
    }

    /// Holds each upload request until it takes a permit from `gate`, which it keeps.
    pub fn with_put_gate(mut self, gate: Arc<tokio::sync::Semaphore>) -> Self {
        self.put_gate = Some(gate);
        self
    }

    /// Answers the first `slow_downs` upload requests with `SlowDown`.
    pub fn with_put_slow_downs(mut self, slow_downs: usize) -> Self {
        self.put_slow_downs = slow_downs;
        self
    }

    /// Answers every upload request with `refusal`, after any it answers with `SlowDown`.
    pub fn with_put_refusal(mut self, refusal: ProtocolError) -> Self {
        self.put_refusal = Some(refusal);
        self
    }

    /// A session on `partition` whose requests all reach this peer.
    pub fn session(self: &Arc<Self>, partition: Partition) -> StorageSession {
        StorageSession::resolved(
            self.clone(),
            Connection::detached(Vec::new()),
            1,
            partition,
            Arc::from("stub-peer"),
        )
    }

    /// Upload requests received so far, including those still held at the gate and those answered
    /// with `SlowDown`.
    pub fn put_requests(&self) -> usize {
        self.put_requests.load(Ordering::SeqCst)
    }

    /// Metadata requests received so far.
    pub fn metadata_requests(&self) -> usize {
        self.metadata_requests.load(Ordering::SeqCst)
    }

    /// Uploads taken so far: past the gate, and neither answered with `SlowDown` nor refused.
    pub fn puts(&self) -> usize {
        self.puts.load(Ordering::SeqCst)
    }

    /// The keys of the mutable store requests received so far, in order.
    pub fn mutable_stores(&self) -> Vec<Hash> {
        self.mutable_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Copy requests received so far, including those answered with `SlowDown`.
    pub fn copies(&self) -> usize {
        self.copies.load(Ordering::SeqCst)
    }

    /// The fragments held, even where a panicking test thread poisoned the lock.
    fn held(&self) -> MutexGuard<'_, Vec<(Address, Fragment)>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes the upload of `fragment` at `address` once the gate lets it through, unless the peer
    /// answers it with `SlowDown` or refuses it, counting the request and an upload taken.
    async fn take(&self, address: Address, fragment: Fragment) -> Result<(), ProtocolError> {
        let request = self.put_requests.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.put_gate {
            gate.acquire()
                .await
                .map_err(|_closed| ProtocolError::internal("the put gate closed"))?
                .forget();
        }
        if request < self.put_slow_downs {
            return Err(ProtocolError::from(SlowDown));
        }
        if let Some(refusal) = &self.put_refusal {
            return Err(refusal.clone());
        }
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.held().push((address, fragment));
        Ok(())
    }
}

#[async_trait]
impl Storage for StubPeer {
    async fn session_start(
        &self,
        _partition: Partition,
        _correlation_id: &str,
    ) -> Result<u32, ProtocolError> {
        Ok(1)
    }

    async fn session_stop(&self, _session_id: u32) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn get(
        &self,
        _session_id: u32,
        _address: &Address,
    ) -> Result<(Fragment, Bytes), ProtocolError> {
        Err(ProtocolError::internal("the stub peer serves no payloads"))
    }

    async fn get_metadata(
        &self,
        _session_id: u32,
        address: &Address,
    ) -> Result<Fragment, ProtocolError> {
        self.metadata_requests.fetch_add(1, Ordering::SeqCst);
        if let Some(failure) = &self.metadata_failure {
            return Err(failure.clone());
        }
        self.held()
            .iter()
            .find(|(held, _)| held == address)
            .map(|(_, fragment)| *fragment)
            .ok_or_else(|| ProtocolError::from(NotFound))
    }

    async fn put(
        &self,
        _session_id: u32,
        address: Address,
        fragment: Fragment,
        _payload: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        self.take(address, fragment).await
    }

    async fn put_resolved(
        &self,
        _session_id: u32,
        _key: &Hash,
        address: Address,
        fragment: Fragment,
        _payload: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        self.take(address, fragment).await
    }

    async fn mutable_store(
        &self,
        _session_id: u32,
        key: Hash,
        _value: Hash,
        _key_type: KeyType,
    ) -> Result<(), ProtocolError> {
        self.mutable_stores
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(key);
        Ok(())
    }

    async fn query(&self, _session_id: u32, _address: &[Address]) -> Result<Bytes, ProtocolError> {
        Err(ProtocolError::internal("the stub peer answers no queries"))
    }

    async fn verify(
        &self,
        _session_id: u32,
        _address: &Address,
        _heal: bool,
    ) -> Result<VerifyResult, ProtocolError> {
        Err(ProtocolError::internal("the stub peer verifies nothing"))
    }

    async fn copy(
        &self,
        _session_id: u32,
        _source_partition: Partition,
        source_address: Address,
        target_context: Context,
    ) -> Result<(), ProtocolError> {
        if self.copies.fetch_add(1, Ordering::SeqCst) < self.copy_slow_downs {
            return Err(ProtocolError::from(SlowDown));
        }
        if let Some(refusal) = &self.copy_refusal {
            return Err(refusal.clone());
        }
        let mut held = self.held();
        let fragment = held
            .iter()
            .find(|(address, _)| *address == source_address)
            .map(|(_, fragment)| *fragment)
            .ok_or_else(|| ProtocolError::from(NotFound))?;
        held.push((
            Address {
                hash: source_address.hash,
                context: target_context,
            },
            fragment,
        ));
        Ok(())
    }
}

/// A peer that holds what it is sent: it keeps each put's fragment and payload by address, serves
/// gets of them, and answers a get of anything else `NotFound`, as a server does, which a read
/// reports as the address not found. It answers a query with one byte per address, zero where it
/// holds the address, and refuses copies and verifications. A peer built with
/// [`refusing_puts`](Self::refusing_puts), or told to with [`refuse_puts`](Self::refuse_puts),
/// answers every put with its refusal and keeps nothing, and one built with
/// [`answering_queries_short`](Self::answering_queries_short) leaves the last address of each query
/// unanswered.
pub struct MemoryPeer {
    held: Mutex<BTreeMap<Address, (Fragment, Option<Bytes>)>>,
    put_refusal: Mutex<Option<ProtocolError>>,
    short_queries: bool,
    puts: AtomicUsize,
    gets: AtomicUsize,
    queries: AtomicUsize,
}

impl MemoryPeer {
    /// A peer that holds nothing yet and keeps every put.
    pub fn new() -> Arc<Self> {
        Self::built(None, false)
    }

    /// A peer that answers every put with `refusal`.
    pub fn refusing_puts(refusal: ProtocolError) -> Arc<Self> {
        Self::built(Some(refusal), false)
    }

    /// A peer that answers each query with one status fewer than the addresses it names.
    pub fn answering_queries_short() -> Arc<Self> {
        Self::built(None, true)
    }

    fn built(put_refusal: Option<ProtocolError>, short_queries: bool) -> Arc<Self> {
        Arc::new(Self {
            held: Mutex::default(),
            put_refusal: Mutex::new(put_refusal),
            short_queries,
            puts: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
            queries: AtomicUsize::new(0),
        })
    }

    /// A session on `partition` whose requests all reach this peer.
    pub fn session(self: &Arc<Self>, partition: Partition) -> StorageSession {
        StorageSession::resolved(
            self.clone(),
            Connection::detached(Vec::new()),
            1,
            partition,
            Arc::from("memory-peer"),
        )
    }

    /// The fragment and payload the peer holds at `address`.
    pub fn held(&self, address: &Address) -> Option<(Fragment, Option<Bytes>)> {
        self.stored().get(address).cloned()
    }

    /// Every address the peer holds, in address order.
    pub fn addresses(&self) -> Vec<Address> {
        self.stored().keys().copied().collect()
    }

    /// What the peer holds, even where a panicking test thread poisoned the lock.
    fn stored(&self) -> MutexGuard<'_, BTreeMap<Address, (Fragment, Option<Bytes>)>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Answers every later put with `refusal`, so that a test can set the peer up with puts first.
    pub fn refuse_puts(&self, refusal: ProtocolError) {
        *self
            .put_refusal
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(refusal);
    }

    /// Puts received so far, refused ones included.
    pub fn puts(&self) -> usize {
        self.puts.load(Ordering::SeqCst)
    }

    /// Gets received so far, of payloads and of fragments alone.
    pub fn gets(&self) -> usize {
        self.gets.load(Ordering::SeqCst)
    }

    /// Queries received so far.
    pub fn queries(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }

    fn fragment_at(&self, address: &Address) -> Result<(Fragment, Option<Bytes>), ProtocolError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.held(address)
            .ok_or_else(|| ProtocolError::from(NotFound))
    }
}

#[async_trait]
impl Storage for MemoryPeer {
    async fn session_start(
        &self,
        _partition: Partition,
        _correlation_id: &str,
    ) -> Result<u32, ProtocolError> {
        Ok(1)
    }

    async fn session_stop(&self, _session_id: u32) -> Result<(), ProtocolError> {
        Ok(())
    }

    async fn get(
        &self,
        _session_id: u32,
        address: &Address,
    ) -> Result<(Fragment, Bytes), ProtocolError> {
        match self.fragment_at(address)? {
            (fragment, Some(payload)) => Ok((fragment, payload)),
            (_, None) => Err(ProtocolError::internal(
                "the memory peer holds no payload at the address",
            )),
        }
    }

    async fn get_metadata(
        &self,
        _session_id: u32,
        address: &Address,
    ) -> Result<Fragment, ProtocolError> {
        Ok(self.fragment_at(address)?.0)
    }

    async fn put(
        &self,
        _session_id: u32,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        if let Some(refusal) = &*self
            .put_refusal
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(refusal.clone());
        }
        self.stored().insert(address, (fragment, payload));
        Ok(())
    }

    async fn query(&self, _session_id: u32, addresses: &[Address]) -> Result<Bytes, ProtocolError> {
        self.queries.fetch_add(1, Ordering::SeqCst);
        let answered = addresses
            .len()
            .saturating_sub(usize::from(self.short_queries));
        let held = self.stored();
        Ok(addresses[..answered]
            .iter()
            .map(|address| u8::from(!held.contains_key(address)))
            .collect())
    }

    async fn verify(
        &self,
        _session_id: u32,
        _address: &Address,
        _heal: bool,
    ) -> Result<VerifyResult, ProtocolError> {
        Err(ProtocolError::internal("the memory peer verifies nothing"))
    }

    async fn copy(
        &self,
        _session_id: u32,
        _source_partition: Partition,
        _source_address: Address,
        _target_context: Context,
    ) -> Result<(), ProtocolError> {
        Err(ProtocolError::internal("the memory peer takes no copies"))
    }
}

/// What a [`ScopeService`] answers its scope requests with.
pub enum ScopeAnswer {
    /// The scopes a lookup answers, by ID or by name, and `NotFound` for any other. Each write
    /// succeeds.
    Scopes(Vec<Scope>),
    /// Every scope request is unimplemented, as on a server that predates scopes.
    Unimplemented,
    /// Every scope request loses its connection.
    Disconnected,
}

/// A repository service that answers the scope requests as its [`ScopeAnswer`] says, and counts
/// the lookups and the writes it answers, a purge included. A repository query fails with its
/// query failure, `NotFound` unless [`Self::querying`] names another, and every other request
/// fails.
pub struct ScopeService {
    answer: ScopeAnswer,
    live_latest_count: Option<u64>,
    query_failure: ProtocolError,
    lookups: AtomicUsize,
    counted_lookups: AtomicUsize,
    writes: AtomicUsize,
}

impl ScopeService {
    /// A service that answers as `answer` says, with no live latest count.
    pub fn new(answer: ScopeAnswer) -> Arc<Self> {
        Self::querying(answer, ProtocolError::from(NotFound))
    }

    /// A service that answers as `answer` says, with no live latest count, and fails every
    /// repository query with `failure`.
    pub fn querying(answer: ScopeAnswer, failure: ProtocolError) -> Arc<Self> {
        Self::answering(answer, None, failure)
    }

    /// A service that answers as `answer` says, and gives each scope a lookup that asks for the
    /// count answers the live latest count `live_latest_count`.
    pub fn with_live_latest_count(
        answer: ScopeAnswer,
        live_latest_count: Option<u64>,
    ) -> Arc<Self> {
        Self::answering(answer, live_latest_count, ProtocolError::from(NotFound))
    }

    /// A service that answers as `answer` says, with the live latest count `live_latest_count`,
    /// and fails every repository query with `query_failure`.
    fn answering(
        answer: ScopeAnswer,
        live_latest_count: Option<u64>,
        query_failure: ProtocolError,
    ) -> Arc<Self> {
        Arc::new(Self {
            answer,
            live_latest_count,
            query_failure,
            lookups: AtomicUsize::new(0),
            counted_lookups: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        })
    }

    /// The number of scope lookups the service answered.
    pub fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }

    /// The number of scope lookups that asked for the live latest count.
    pub fn counted_lookups(&self) -> usize {
        self.counted_lookups.load(Ordering::SeqCst)
    }

    /// The scope `query` names, as the service's answer holds it, counted as a lookup.
    fn lookup(&self, query: ScopeQuery<'_>) -> Result<&Scope, ScopeRequestError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        if let Some(refusal) = self.refusal("scope lookup") {
            return Err(refusal);
        }
        let ScopeAnswer::Scopes(scopes) = &self.answer else {
            return Err(ScopeRequestError::internal(
                "the scope service holds no scopes",
            ));
        };
        scopes
            .iter()
            .find(|scope| match query {
                ScopeQuery::Id(id) => scope.id == id,
                ScopeQuery::Name(name) => scope.name == name,
            })
            .ok_or_else(|| ScopeRequestError::from(NotFound))
    }

    /// The number of scope writes the service answered with success.
    pub fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// The failure every scope request `verb` answers, where the service answers no scopes.
    fn refusal(&self, verb: &str) -> Option<ScopeRequestError> {
        match self.answer {
            ScopeAnswer::Scopes(_) => None,
            ScopeAnswer::Unimplemented => {
                Some(scope_request_error(tonic::Status::unimplemented(""), verb))
            }
            ScopeAnswer::Disconnected => Some(ScopeRequestError::from(Disconnected)),
        }
    }

    /// The answer to the scope write `verb` that leaves `scope`.
    fn write(&self, verb: &str, scope: Scope) -> Result<Scope, ScopeRequestError> {
        if let Some(refusal) = self.refusal(verb) {
            return Err(refusal);
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(scope)
    }
}

/// The scope `id` named `name`, archived where `archived`.
fn written_scope(id: ScopeId, name: &str, archived: bool) -> Scope {
    Scope {
        id,
        name: name.to_string(),
        creator: String::new(),
        created: 0,
        archived,
    }
}

#[async_trait]
impl Repository for ScopeService {
    async fn create(
        &self,
        _: RepositoryId,
        _: &str,
        _: &str,
        _: Context,
        _: &str,
        _: &str,
        _: u64,
    ) -> Result<RepositoryData, ProtocolError> {
        Err(ProtocolError::internal(
            "the scope service creates no repository",
        ))
    }

    async fn delete(&self, _: RepositoryId) -> Result<(), ProtocolError> {
        Err(ProtocolError::internal(
            "the scope service deletes no repository",
        ))
    }

    async fn rename(&self, _: RepositoryId, _: &str) -> Result<(), RepositoryRenameError> {
        Err(RepositoryRenameError::internal(
            "the scope service renames no repository",
        ))
    }

    async fn query(
        &self,
        _: Option<RepositoryId>,
        _: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError> {
        Err(self.query_failure.clone())
    }

    async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError> {
        Err(ProtocolError::internal(
            "the scope service lists no repository",
        ))
    }

    async fn metadata_get(&self, _: RepositoryId) -> Result<Hash, ProtocolError> {
        Err(ProtocolError::internal(
            "the scope service reads no repository metadata",
        ))
    }

    async fn metadata_set(
        &self,
        _: RepositoryId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(ProtocolError::internal(
            "the scope service writes no repository metadata",
        ))
    }

    async fn scope_create(
        &self,
        _: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError> {
        self.write("scope create", written_scope(id, name, false))
    }

    async fn scope_get(
        &self,
        _: RepositoryId,
        query: ScopeQuery<'_>,
    ) -> Result<Scope, ScopeRequestError> {
        self.lookup(query).cloned()
    }

    async fn scope_get_counted(
        &self,
        _: RepositoryId,
        query: ScopeQuery<'_>,
    ) -> Result<ScopeLookup, ScopeRequestError> {
        self.counted_lookups.fetch_add(1, Ordering::SeqCst);
        Ok(ScopeLookup {
            scope: self.lookup(query)?.clone(),
            live_latest_count: self.live_latest_count,
        })
    }

    async fn scope_rename(
        &self,
        _: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError> {
        self.write("scope rename", written_scope(id, name, false))
    }

    async fn scope_archive(
        &self,
        _: RepositoryId,
        id: ScopeId,
    ) -> Result<Scope, ScopeRequestError> {
        self.write("scope archive", written_scope(id, "", true))
    }

    async fn scope_purge(&self, _: RepositoryId, id: ScopeId) -> Result<(), ScopeRequestError> {
        self.write("scope purge", written_scope(id, "", true))
            .map(drop)
    }
}
