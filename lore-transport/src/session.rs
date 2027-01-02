// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use crossbeam_epoch as epoch;
use crossbeam_epoch::Atomic;
use crossbeam_epoch::Owned;
use crossbeam_epoch::Shared;
use futures::FutureExt;
use futures::future::BoxFuture;
use lore_base::lore_spawn_net;
use lore_base::runtime::DetachingJoinSet;
use lore_base::types::*;
use lore_error_set::prelude::*;
use tokio::sync::Mutex as TokioMutex;

use crate::connection::Connection;
use crate::error::ProtocolError;
use crate::traits::Storage;

/// A live session on a `Storage` connection. Provides all storage operations
/// scoped to a specific partition and correlation ID. Sends `session_stop`
/// to the server when the last reference is dropped.
///
/// A session may be constructed in one of three states:
/// - `Resolved`: the caller has already established the server-side session.
/// - `Pooled`: each operation runs on the next session of a [`SessionPool`].
/// - `Pending`: the caller has everything needed to establish a session but
///   hasn't done so yet. The session is started lazily on the first operation
///   and cached for subsequent ones. This is how local-only command paths avoid
///   forcing the background connect to resolve.
pub struct StorageSession {
    inner: SessionInner,
}

struct ResolvedFields {
    storage: Arc<dyn Storage>,
    /// Keeps the connection alive while this session exists, and is what a source partition is
    /// authorized on — authorization is per connection, not per session.
    connection: Arc<Connection>,
    session_id: u32,
    /// The partition this session was started for, so a copy naming it as its source needs no
    /// authorization beyond the session itself.
    partition: Partition,
    /// The correlation id the session was started under, so authorizing a further partition on this
    /// connection is attributed to the same command.
    correlation_id: Arc<str>,
}

/// Closure signature for a pending session's resolver. Returns an eager or a pooled
/// `Arc<StorageSession>`, typically a pooled one from the caller's connection once it
/// resolves. Runs once per resolution, not once per session: a throttled or invalidated
/// resolution is asked again.
type PendingResolver =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Arc<StorageSession>, ProtocolError>> + Send + Sync>;

enum SessionInner {
    Resolved(ResolvedFields),
    Pooled(Arc<SessionPool>),
    Pending {
        resolver: PendingResolver,
        /// The session the resolver produced, read by every operation without a lock. Null
        /// before the first resolution and after an [`invalidate`](StorageSession::invalidate),
        /// which forces a fresh `session_start` on the next operation, as a read's retry of a
        /// failed session asks for. Written only under `resolution`.
        current: Atomic<Arc<StorageSession>>,
        /// Serialises resolutions and invalidations, and holds a failed resolution's error.
        ///
        /// A throttled `session_start` is not held. `SlowDown` is the one failure the retrying
        /// callers answer with back-off instead of `invalidate`, so a held one would be served
        /// to every later attempt and the retry would spend its whole schedule without ever
        /// reaching the server. Every other failure is held, so the rest of a batch sharing the
        /// session fails without repeating a `session_start` that cannot succeed.
        resolution: TokioMutex<Option<ProtocolError>>,
    },
}

impl StorageSession {
    /// Construct an already-resolved session. Used by the connection internals
    /// after a successful `session_start` RPC.
    #[lore_macro::test_pub]
    pub(crate) fn resolved(
        storage: Arc<dyn Storage>,
        connection: Arc<Connection>,
        session_id: u32,
        partition: Partition,
        correlation_id: Arc<str>,
    ) -> Self {
        Self {
            inner: SessionInner::Resolved(ResolvedFields {
                storage,
                connection,
                session_id,
                partition,
                correlation_id,
            }),
        }
    }

    /// Construct a session whose server-side session will be started on the
    /// first operation. Subsequent operations use the resolved session; the
    /// resolver runs again only after an [`invalidate`](Self::invalidate) or a
    /// throttled `session_start`. Typical use: defer the underlying remote
    /// connect and session creation until actually needed.
    ///
    /// The resolver returns an eager or a pooled `Arc<StorageSession>`, over a pool the
    /// connection pins ([`Connection::session_pool`]) or one its caller holds
    /// ([`Connection::unpinned_session_pool`]).
    pub fn pending<F, Fut>(resolver: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Arc<StorageSession>, ProtocolError>>
            + Send
            + 'static,
    {
        Self {
            inner: SessionInner::Pending {
                resolver: Arc::new(move || resolver().boxed()),
                current: Atomic::null(),
                resolution: TokioMutex::new(None),
            },
        }
    }

    /// A session over every session in `pool`: each operation runs on the next one in turn, so
    /// the operations of one holder spread over every connection the pool spans.
    pub fn pooled(pool: Arc<SessionPool>) -> Self {
        Self {
            inner: SessionInner::Pooled(pool),
        }
    }

    /// Whether the server-side session is established on first use rather than
    /// held already.
    ///
    /// Only a lazy session survives an [`invalidate`](Self::invalidate): the next
    /// operation on it re-runs the resolver and obtains a `session_id` the server
    /// knows about. An eager one keeps the id it was built with, so a caller that
    /// invalidates and retries the same session has to hold a lazy one.
    pub fn is_lazy(&self) -> bool {
        matches!(self.inner, SessionInner::Pending { .. })
    }

    /// Drop any cached server-side session. The next operation re-runs the
    /// resolver, triggering a fresh `session_start` against the current
    /// connection. Also marks the pool the session runs over stale and clears
    /// the parent `Connection`'s session pool cache, so no resolution hands out
    /// a pool holding session ids the server may not know. Call this after the
    /// transport surfaces a `NotConnected`/`Failed` server response indicating
    /// the session-id is no longer known server-side, or after a refusal, so the
    /// next resolution presents the current token.
    pub async fn invalidate(&self) {
        match &self.inner {
            SessionInner::Pending {
                current,
                resolution,
                ..
            } => {
                let mut failure = resolution.lock().await;
                let guard = epoch::pin();
                let resolved = current.swap(Shared::null(), Ordering::AcqRel, &guard);
                // SAFETY: published by `resolve_pending` and freed only here, deferred past every
                // reader pinned when it was unlinked.
                if let Some(inner) = unsafe { resolved.as_ref() } {
                    inner.invalidate_connection_sessions();
                    unsafe { guard.defer_destroy(resolved) };
                    guard.flush();
                }
                *failure = None;
            }
            _ => self.invalidate_connection_sessions(),
        }
    }

    /// Holds a pending session's resolution lock until the guard drops; `None` for any other.
    #[cfg(feature = "test-util")]
    pub async fn hold_resolution(
        &self,
    ) -> Option<tokio::sync::MutexGuard<'_, Option<ProtocolError>>> {
        match &self.inner {
            SessionInner::Pending { resolution, .. } => Some(resolution.lock().await),
            _ => None,
        }
    }

    /// Clears the session pool cache of the `Connection` each session this one runs on belongs
    /// to, and marks a pool this session runs over stale, so no resolution serves it again.
    fn invalidate_connection_sessions(&self) {
        match &self.inner {
            SessionInner::Resolved(r) => r.connection.invalidate_all_sessions(),
            SessionInner::Pooled(pool) => {
                pool.mark_stale();
                for session in &pool.sessions {
                    session.invalidate_connection_sessions();
                }
            }
            SessionInner::Pending { .. } => {}
        }
    }

    /// Whether this session was started on `connection`, which it then holds.
    fn started_on(&self, connection: &Arc<Connection>) -> bool {
        matches!(
            &self.inner,
            SessionInner::Resolved(resolved) if Arc::ptr_eq(&resolved.connection, connection)
        )
    }

    /// Read from the resolved session, driving the pending resolver on first call. Every method
    /// needing the server-side session goes through here, so one resolution serves whatever is
    /// asked of a pending session. A pooled session reads from the next session of its pool when
    /// `turn`, and from its first otherwise; a query that only reads a session's fields takes no
    /// turn, so it leaves the operations visiting every session in turn.
    ///
    /// A pending session once resolved is read without a lock ([`project_current`]).
    async fn with_resolved<T>(
        &self,
        turn: bool,
        project: impl FnOnce(&ResolvedFields) -> T,
    ) -> Result<T, ProtocolError> {
        let SessionInner::Pending {
            resolver,
            current,
            resolution,
        } = &self.inner
        else {
            return self.project_member(turn, project).await;
        };
        let project = match project_current(current, turn, project) {
            Ok(answer) => return Ok(answer),
            Err(project) => project,
        };
        resolve_pending(resolver, current, resolution)
            .await?
            .project_member(turn, project)
            .await
    }

    /// `project` applied to the fields of this session or of its pool's
    /// [`member`](SessionPool::member) for `turn`. Only a pool built outside the connector holds
    /// pending sessions, so resolving one is boxed and stays out of every operation's future.
    async fn project_member<T>(
        &self,
        turn: bool,
        project: impl FnOnce(&ResolvedFields) -> T,
    ) -> Result<T, ProtocolError> {
        let member = match &self.inner {
            SessionInner::Resolved(r) => return Ok(project(r)),
            SessionInner::Pooled(pool) => pool.member(turn),
            SessionInner::Pending { .. } => {
                return Err(ProtocolError::internal("nested pending session"));
            }
        };
        match &member.inner {
            SessionInner::Resolved(r) => Ok(project(r)),
            SessionInner::Pending {
                resolver,
                current,
                resolution,
            } => {
                let inner = Box::pin(resolve_pending(resolver, current, resolution)).await?;
                match &inner.inner {
                    SessionInner::Resolved(r) => Ok(project(r)),
                    _ => Err(ProtocolError::internal("nested session")),
                }
            }
            SessionInner::Pooled(_) => Err(ProtocolError::internal("nested pooled session")),
        }
    }

    /// Get the resolved `(storage, session_id)` pair, driving the pending
    /// resolver on first call. All operation methods go through here.
    async fn ensure(&self) -> Result<(Arc<dyn Storage>, u32), ProtocolError> {
        self.with_resolved(true, |r| (r.storage.clone(), r.session_id))
            .await
    }

    /// The partition this session is scoped to, driving the pending resolver on first call.
    pub async fn partition(&self) -> Result<Partition, ProtocolError> {
        self.with_resolved(false, |r| r.partition).await
    }

    /// Whether a [`StorageSession::copy`] on this session may name `partition` as its source.
    ///
    /// The session's own partition always may. Any other has to be authorized on the connection,
    /// which is the scope the server checks a copy's source against; that costs one `session_start`
    /// the first time and nothing afterwards. Answers `false` rather than erroring because a caller
    /// asking this is choosing whether to name a source at all, and trades a copy the server would
    /// refuse for a cached lookup.
    pub fn can_copy_from(&self, partition: Partition) -> impl Future<Output = bool> {
        /// The body of [`StorageSession::can_copy_from`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn can_copy_from(this: &StorageSession, partition: Partition) -> bool {
            let Ok((connection, own, correlation_id)) = this
                .with_resolved(false, |r| {
                    (r.connection.clone(), r.partition, r.correlation_id.clone())
                })
                .await
            else {
                return false;
            };
            if own == partition {
                return true;
            }
            connection
                .ensure_partition_authorized(partition, &correlation_id)
                .await
                .is_ok()
        }
        can_copy_from(self, partition)
    }

    pub fn get(
        &self,
        address: &Address,
    ) -> impl Future<Output = Result<(Fragment, Bytes), ProtocolError>> {
        /// The body of [`StorageSession::get`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn get(
            this: &StorageSession,
            address: &Address,
        ) -> Result<(Fragment, Bytes), ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage.get(session_id, address).await
        }
        get(self, address)
    }

    pub fn get_priority(
        &self,
        address: &Address,
    ) -> impl Future<Output = Result<(Fragment, Bytes), ProtocolError>> {
        /// The body of [`StorageSession::get_priority`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn get_priority(
            this: &StorageSession,
            address: &Address,
        ) -> Result<(Fragment, Bytes), ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage.get_priority(session_id, address).await
        }
        get_priority(self, address)
    }

    pub fn put(
        &self,
        address: Address,
        fragment: Fragment,
        mut payload: Option<Bytes>,
    ) -> impl Future<Output = Result<(), ProtocolError>> {
        /// The body of [`StorageSession::put`], which takes `payload` out where it sends it.
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn put(
            this: &StorageSession,
            address: &Address,
            fragment: &Fragment,
            payload: &mut Option<Bytes>,
        ) -> Result<(), ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage
                .put(session_id, *address, *fragment, payload.take())
                .await
        }
        async move { put(self, &address, &fragment, &mut payload).await }
    }

    pub fn query(&self, address: &[Address]) -> impl Future<Output = Result<Bytes, ProtocolError>> {
        /// The body of [`StorageSession::query`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn query(
            this: &StorageSession,
            address: &[Address],
        ) -> Result<Bytes, ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage.query(session_id, address).await
        }
        query(self, address)
    }

    pub fn verify(
        &self,
        address: &Address,
        heal: bool,
    ) -> impl Future<Output = Result<VerifyResult, ProtocolError>> {
        /// The body of [`StorageSession::verify`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn verify(
            this: &StorageSession,
            address: &Address,
            heal: bool,
        ) -> Result<VerifyResult, ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage.verify(session_id, address, heal).await
        }
        verify(self, address, heal)
    }

    pub fn copy(
        &self,
        source_partition: Partition,
        source_address: Address,
        target_context: Context,
    ) -> impl Future<Output = Result<(), ProtocolError>> {
        /// The body of [`StorageSession::copy`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn copy(
            this: &StorageSession,
            source_partition: &Partition,
            source_address: &Address,
            target_context: &Context,
        ) -> Result<(), ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage
                .copy(
                    session_id,
                    *source_partition,
                    *source_address,
                    *target_context,
                )
                .await
        }
        async move { copy(self, &source_partition, &source_address, &target_context).await }
    }

    /// Fetch only fragment metadata (`flags`, `size_payload`, `size_content`) for `address`.
    /// The wire request is identical to `get`; the server's response carries no payload bytes.
    /// Use this when the caller needs metadata without paying the payload transfer cost — e.g.
    /// the storage API's `query` op for remote-hit metadata lookups.
    pub fn get_metadata(
        &self,
        address: &Address,
    ) -> impl Future<Output = Result<Fragment, ProtocolError>> {
        /// The body of [`StorageSession::get_metadata`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn get_metadata(
            this: &StorageSession,
            address: &Address,
        ) -> Result<Fragment, ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage.get_metadata(session_id, address).await
        }
        get_metadata(self, address)
    }

    pub fn mutable_load(
        &self,
        key: &Hash,
        key_type: KeyType,
    ) -> impl Future<Output = Result<Hash, ProtocolError>> {
        /// The body of [`StorageSession::mutable_load`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn mutable_load(
            this: &StorageSession,
            key: &Hash,
            key_type: KeyType,
        ) -> Result<Hash, ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage.mutable_load(session_id, key, key_type).await
        }
        mutable_load(self, key, key_type)
    }

    /// `mutable_load` + `get` in one round trip, always reading the key as
    /// [`KeyType::Resolve`]. Returns `(resolved_hash, fragment, payload)`.
    /// `flags` is a `get_resolved_flags` bitmask; 0 for default behaviour.
    pub fn get_resolved(
        &self,
        key: &Hash,
        context: &Context,
        flags: u32,
    ) -> impl Future<Output = Result<(Hash, Fragment, Bytes), ProtocolError>> {
        /// The body of [`StorageSession::get_resolved`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn get_resolved(
            this: &StorageSession,
            key: &Hash,
            context: &Context,
            flags: u32,
        ) -> Result<(Hash, Fragment, Bytes), ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage.get_resolved(session_id, key, context, flags).await
        }
        get_resolved(self, key, context, flags)
    }

    /// `put` + `mutable_store` in one round trip: store the fragment, then map `key` to
    /// `address.hash` under [`KeyType::Resolve`]. The write side of [`Self::get_resolved`].
    pub fn put_resolved(
        &self,
        key: &Hash,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
    ) -> impl Future<Output = Result<(), ProtocolError>> {
        /// The body of [`StorageSession::put_resolved`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn put_resolved(
            this: &StorageSession,
            key: &Hash,
            address: Address,
            fragment: Fragment,
            payload: Option<Bytes>,
        ) -> Result<(), ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage
                .put_resolved(session_id, key, address, fragment, payload)
                .await
        }
        put_resolved(self, key, address, fragment, payload)
    }

    pub fn mutable_store(
        &self,
        key: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> impl Future<Output = Result<(), ProtocolError>> {
        /// The body of [`StorageSession::mutable_store`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn mutable_store(
            this: &StorageSession,
            key: Hash,
            value: Hash,
            key_type: KeyType,
        ) -> Result<(), ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage
                .mutable_store(session_id, key, value, key_type)
                .await
        }
        mutable_store(self, key, value, key_type)
    }

    pub fn mutable_compare_and_swap(
        &self,
        key: Hash,
        expected: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> impl Future<Output = Result<Hash, ProtocolError>> {
        /// The body of [`StorageSession::mutable_compare_and_swap`].
        #[cfg_attr(debug_assertions, inline(never))]
        pub async fn mutable_compare_and_swap(
            this: &StorageSession,
            key: Hash,
            expected: Hash,
            value: Hash,
            key_type: KeyType,
        ) -> Result<Hash, ProtocolError> {
            let (storage, session_id) = this.ensure().await?;
            storage
                .mutable_compare_and_swap(session_id, key, expected, value, key_type)
                .await
        }
        mutable_compare_and_swap(self, key, expected, value, key_type)
    }
}

/// `project` applied without a lock to the fields of the session `current` holds resolved, or of
/// its pool's [`member`](SessionPool::member) for `turn` where every session of the pool is
/// resolved. Hands `project` back otherwise.
fn project_current<T, F: FnOnce(&ResolvedFields) -> T>(
    current: &Atomic<Arc<StorageSession>>,
    turn: bool,
    project: F,
) -> Result<T, F> {
    let guard = epoch::pin();
    // SAFETY: published by `resolve_pending` and freed only by `invalidate`, deferred past every
    // reader pinned when it was unlinked.
    let Some(session) = (unsafe { current.load(Ordering::Acquire, &guard).as_ref() }) else {
        return Err(project);
    };
    let member = match &session.inner {
        SessionInner::Pooled(pool) if pool.resolved => pool.member(turn),
        _ => session,
    };
    match &member.inner {
        SessionInner::Resolved(r) => Ok(project(r)),
        _ => Err(project),
    }
}

/// The session a pending session resolves to: the one another call published while this one
/// waited for `resolution`, the failure it holds, or what the resolver answers now, published to
/// `current` on success.
async fn resolve_pending(
    resolver: &PendingResolver,
    current: &Atomic<Arc<StorageSession>>,
    resolution: &TokioMutex<Option<ProtocolError>>,
) -> Result<Arc<StorageSession>, ProtocolError> {
    let mut failure = resolution.lock().await;
    {
        let guard = epoch::pin();
        // SAFETY: as in `project_current`.
        if let Some(session) = unsafe { current.load(Ordering::Acquire, &guard).as_ref() } {
            return Ok(session.clone());
        }
    }
    if let Some(err) = failure.as_ref() {
        return Err(err.clone());
    }
    match resolver().await {
        Ok(session) => {
            current.store(Owned::new(session.clone()), Ordering::Release);
            Ok(session)
        }
        Err(err) => {
            if !err.is_slow_down() {
                *failure = Some(err.clone());
            }
            Err(err)
        }
    }
}

impl Drop for StorageSession {
    fn drop(&mut self) {
        // Only the Resolved variant owns a server-side session directly. A
        // Pooled variant's sessions and a resolved Pending variant's session
        // each stop their own when their last reference drops.
        match &mut self.inner {
            SessionInner::Resolved(r) => {
                let storage = r.storage.clone();
                let session_id = r.session_id;
                lore_base::runtime::outside_call(|| {
                    lore_base::lore_spawn_net!(async move {
                        let _ = storage.session_stop(session_id).await;
                    })
                });
            }
            SessionInner::Pending { current, .. } => {
                // SAFETY: `drop` holds the only reference, so no reader is pinned on it.
                drop(unsafe { std::mem::take(current).try_into_owned() });
            }
            SessionInner::Pooled(_) => {}
        }
    }
}

/// A pool of `StorageSession`s for a single `(partition, correlation_id)`
/// tuple. Holds one session per underlying `Storage` connection, plus a
/// round-robin counter: a [`StorageSession::pooled`] session runs each operation
/// on the next session, and [`pick`](Self::pick) hands out the next one for a
/// single unit of work.
pub struct SessionPool {
    correlation_id: Arc<str>,
    sessions: Vec<Arc<StorageSession>>,
    /// Whether every session is resolved, so an operation reads its turn's fields without
    /// awaiting a resolution.
    resolved: bool,
    next: AtomicUsize,
    /// Set when a session over this pool is invalidated: its session ids may be unknown to the
    /// server, so no resolution hands the pool out again, though its holders keep it.
    stale: AtomicBool,
}

impl SessionPool {
    /// A pool over `sessions`, started for `correlation_id` and taken in turn.
    ///
    /// The connector builds one session per underlying `Storage` connection, so taking them in
    /// turn spreads a command's operations over every connection the connect phase established.
    pub fn new(correlation_id: Arc<str>, sessions: Vec<Arc<StorageSession>>) -> Self {
        Self {
            correlation_id,
            resolved: sessions
                .iter()
                .all(|session| matches!(session.inner, SessionInner::Resolved(_))),
            sessions,
            next: AtomicUsize::new(0),
            stale: AtomicBool::new(false),
        }
    }

    /// Whether a session over this pool was invalidated since it was built.
    pub fn is_stale(&self) -> bool {
        self.stale.load(Ordering::Relaxed)
    }

    pub(crate) fn mark_stale(&self) {
        self.stale.store(true, Ordering::Relaxed);
    }

    /// Whether a call under `correlation_id` may take sessions from this pool: it was started
    /// for that correlation id and is not stale.
    pub fn serves(&self, correlation_id: &str) -> bool {
        *self.correlation_id == *correlation_id && !self.is_stale()
    }

    /// Whether the connection this pool's first session runs on is marked stale, as the transport
    /// marks one it has given up on. A connector starts every session of a pool on one connection.
    pub fn connection_is_stale(&self) -> bool {
        matches!(
            self.sessions.first().map(|session| &session.inner),
            Some(SessionInner::Resolved(resolved))
                if resolved.connection.stale.load(Ordering::Relaxed)
        )
    }

    /// Returns the next session in the pool via round-robin.
    ///
    /// Every call advances the cursor, so only a caller that is going to use the
    /// session picks. One that discards what it picked makes every other caller
    /// stride over the connections rather than visit each in turn.
    pub fn pick(&self) -> Arc<StorageSession> {
        self.sessions[self.next_index()].clone()
    }

    /// The session an operation runs on: the next via round-robin when `turn`, and the first
    /// otherwise.
    fn member(&self, turn: bool) -> &StorageSession {
        if turn {
            &self.sessions[self.next_index()]
        } else {
            &self.sessions[0]
        }
    }

    fn next_index(&self) -> usize {
        self.next.fetch_add(1, Ordering::Relaxed) % self.sessions.len()
    }

    /// How many of this pool's sessions were started on `connection` and are held by this pool
    /// alone: the references to `connection` the pool keeps that nothing else reaches. A session
    /// started on another connection holds no reference to this one and is left out, so a pool
    /// whose sessions are on other connections makes `connection` look held rather than unused.
    fn sessions_on_held_only_here(&self, connection: &Arc<Connection>) -> usize {
        self.sessions
            .iter()
            .filter(|session| Arc::strong_count(session) == 1 && session.started_on(connection))
            .count()
    }
}

/// The session pool an owner holds for each partition it uses: the one started for the latest
/// correlation id to reach that partition. A pool replaced or dropped here stops its sessions once
/// no call still holds it.
#[derive(Default)]
pub struct PartitionSessions {
    pools: dashmap::DashMap<Partition, Arc<SessionPool>>,
}

impl PartitionSessions {
    /// The pool held for `partition`, if it [`serves`](SessionPool::serves) `correlation_id`.
    pub fn get(&self, partition: Partition, correlation_id: &str) -> Option<Arc<SessionPool>> {
        self.pools
            .get(&partition)
            .filter(|pool| pool.serves(correlation_id))
            .map(|pool| pool.clone())
    }

    /// Holds `pool` for `partition` in place of the one held before.
    pub fn hold(&self, partition: Partition, pool: Arc<SessionPool>) {
        self.pools.insert(partition, pool);
    }

    /// The pool held for `partition`, if it [`serves`](SessionPool::serves) `correlation_id` over a
    /// connection that is not stale. An owner that finds none holds the unpinned pool it starts in
    /// its place, which serves it whether or not the connection pins pools.
    pub fn get_live(&self, partition: Partition, correlation_id: &str) -> Option<Arc<SessionPool>> {
        self.get(partition, correlation_id)
            .filter(|pool| !pool.connection_is_stale())
    }

    /// Drops every pool held.
    pub fn clear(&self) {
        self.pools.clear();
    }

    /// Marks every pool held stale, so no resolution hands it out again while another holder
    /// keeps it, and drops it.
    pub(crate) fn invalidate(&self) {
        for pool in self.pools.iter() {
            pool.mark_stale();
        }
        self.pools.clear();
    }

    /// How many references to `connection` the pools held here keep that nothing else reaches:
    /// one for each session started on it that its pool alone holds, in a pool held here alone.
    pub(crate) fn references_held_only_here(&self, connection: &Arc<Connection>) -> usize {
        self.pools
            .iter()
            .filter(|pool| Arc::strong_count(pool.value()) == 1)
            .map(|pool| pool.sessions_on_held_only_here(connection))
            .sum()
    }
}

/// Owns a pool of Storage connections and manages session lifecycle with
/// deduplication, round-robin connection assignment, and automatic cleanup.
///
/// Each partition maps to the latest `SessionPool` started for it, containing one
/// `StorageSession` per underlying `Storage` connection. Operations on a
/// returned session round-robin across the pool so a single command spreads
/// load over every connection set up in the connect phase.
pub struct StorageConnector {
    connections: Vec<Arc<dyn Storage>>,
    counter: AtomicUsize,
    pools: dashmap::DashMap<Partition, Weak<SessionPool>>,
    /// Partitions for which `session_start` has already succeeded on every underlying
    /// `Storage`. Tracks the server-side `authorized_repos` state — once a partition is
    /// registered here, the server keeps it in `authorized_repos` for the connection's
    /// lifetime regardless of `session_stop`, so subsequent ops for the same partition can
    /// skip the `session_start` round-trip purely for authorization.
    ///
    /// The set is per-`StorageConnector`, which matches the server scoping: one
    /// `StorageServiceV4` instance (and its `SessionMap`) per accepted connection. When the
    /// owning `Connection` drops, the connector goes with it and the set resets.
    authorized_partitions: dashmap::DashSet<Partition>,
    /// Partitions this connector's identity has been refused. Only a refusal is recorded — a
    /// transport failure says nothing about the claim and stays retryable — so the entry means the
    /// answer will not change until the identity does, and asking again is a round trip that can
    /// only fail. Cleared by a `session_start` that later succeeds, which is proof it has.
    refused_partitions: dashmap::DashSet<Partition>,
    /// The `session_start` fan-outs begun: one per miss of [`session_pool`](Self::session_pool).
    session_starts: AtomicUsize,
}

impl StorageConnector {
    pub fn new(connections: Vec<Arc<dyn Storage>>) -> Self {
        Self {
            connections,
            counter: AtomicUsize::new(0),
            pools: dashmap::DashMap::new(),
            authorized_partitions: dashmap::DashSet::new(),
            refused_partitions: dashmap::DashSet::new(),
            session_starts: AtomicUsize::new(0),
        }
    }

    /// The `session_start` fan-outs this connector has begun, whether or not the starts succeed.
    #[cfg(feature = "test-util")]
    pub fn session_starts(&self) -> usize {
        self.session_starts.load(Ordering::Relaxed)
    }

    /// Whether the given partition has previously had `session_start` succeed on every
    /// underlying `Storage` for this connector. A `true` answer means the server's
    /// `authorized_repos` set already contains the partition and a fresh `session_start`
    /// purely for authorization is unnecessary.
    pub fn is_partition_authorized(&self, partition: Partition) -> bool {
        self.authorized_partitions.contains(&partition)
    }

    /// Whether `session_start` for this partition has already been refused on this connector.
    pub fn is_partition_refused(&self, partition: Partition) -> bool {
        self.refused_partitions.contains(&partition)
    }

    /// Record that this connector's identity holds no claim to `partition`.
    pub fn mark_partition_refused(&self, partition: Partition) {
        self.refused_partitions.insert(partition);
    }

    /// Record that `session_start` has succeeded, which retires any earlier refusal: the claim was
    /// just exercised, so whatever the refusal was about no longer holds.
    #[lore_macro::test_pub]
    pub(crate) fn mark_partition_authorized(&self, partition: Partition) {
        self.authorized_partitions.insert(partition);
        self.refused_partitions.remove(&partition);
    }

    /// Get or create the `SessionPool` for the given partition and correlation ID. The
    /// connector holds each pool weakly, the latest per partition, so the pool lives as long as
    /// a caller holds it. A stale pool is not handed out again.
    ///
    /// Nothing is taken from the pool here. Taking a session advances the pool's
    /// round-robin cursor, so a caller that only wanted the pool would leave every
    /// other caller striding over the connections instead of visiting each in turn.
    ///
    /// On a miss, one server-side session is started per underlying connection, in
    /// parallel. The first writer wins the partition's entry, vacant, expired, stale or for
    /// another correlation id alike. Each started session is held as a [`StorageSession`], which
    /// stops it when its last reference drops: a losing racer's as its pool drops, and a failed
    /// or dropped start's as each start task ends, which it runs to even when this future is
    /// dropped.
    pub fn session_pool(
        &self,
        partition: Partition,
        correlation_id: &str,
        connection: Arc<Connection>,
    ) -> impl Future<Output = Result<Arc<SessionPool>, ProtocolError>> {
        bodies::session_pool(self, partition, correlation_id, connection)
    }

    /// Direct access to the underlying connections.
    pub fn connections(&self) -> &[Arc<dyn Storage>] {
        &self.connections
    }

    /// Returns the next connection index via round-robin.
    pub fn next_connection_index(&self) -> usize {
        self.counter.fetch_add(1, Ordering::Relaxed) % self.connections.len()
    }

    /// Gracefully close every underlying storage connection, draining in-flight
    /// streams before sending the transport close frame.
    pub async fn close_all(&self) {
        for storage in &self.connections {
            storage.close().await;
        }
    }
}

mod bodies {
    use super::*;

    /// The body of [`StorageConnector::session_pool`].
    #[cfg_attr(debug_assertions, inline(never))]
    pub async fn session_pool(
        this: &StorageConnector,
        partition: Partition,
        correlation_id: &str,
        connection: Arc<Connection>,
    ) -> Result<Arc<SessionPool>, ProtocolError> {
        // Fast path: live pool exists.
        if let Some(pool) = this
            .pools
            .get(&partition)
            .and_then(|entry| entry.upgrade())
            .filter(|pool| pool.serves(correlation_id))
        {
            return Ok(pool);
        }

        // Slow path: start one session per connection in parallel. No lock held.
        this.session_starts.fetch_add(1, Ordering::Relaxed);
        let correlation: Arc<str> = Arc::from(correlation_id);
        let mut tasks = DetachingJoinSet::default();
        for storage in this.connections.iter().cloned() {
            let correlation = correlation.clone();
            let connection = connection.clone();
            lore_spawn_net!(tasks, async move {
                let session_id = storage.session_start(partition, &correlation).await?;
                Ok::<_, ProtocolError>(StorageSession::resolved(
                    storage,
                    connection,
                    session_id,
                    partition,
                    correlation,
                ))
            });
        }
        let mut sessions = Vec::with_capacity(tasks.len());
        while let Some(started) = tasks.join_next().await {
            sessions.push(Arc::new(started.internal("session_start task join")??));
        }

        // session_start succeeded on every connection in parallel above; the partition is now
        // in `authorized_repos` of every server-side `SessionMap` for the pool. Even on the
        // race-loser path below (which stops these sessions to defer to the winner), the
        // server keeps the partition in `authorized_repos` permanently — `session_stop` only
        // touches the per-session map, not the authorization set. So this is the right point
        // to mark the partition as authorized for any future fast-path query.
        this.mark_partition_authorized(partition);

        let pool = Arc::new(SessionPool::new(correlation, sessions));

        #[allow(clippy::disallowed_methods)]
        // Synchronous entry check; no await while lock is held.
        let winner = match this.pools.entry(partition) {
            dashmap::mapref::entry::Entry::Occupied(mut entry) => {
                if let Some(alive) = entry
                    .get()
                    .upgrade()
                    .filter(|alive| alive.serves(correlation_id))
                {
                    alive
                } else {
                    entry.insert(Arc::downgrade(&pool));
                    pool
                }
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(Arc::downgrade(&pool));
                pool
            }
        };
        Ok(winner)
    }
}
