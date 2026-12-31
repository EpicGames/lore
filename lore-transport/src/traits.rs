// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Weak;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::types::*;
use lore_proto::lore::lock::v1;

use crate::auth::AuthEndpoint;
use crate::connection::Connection;
use crate::connection::SuppliedCredentials;
use crate::error::BranchCreateError;
use crate::error::BranchPushError;
use crate::error::CausalLockError;
use crate::error::OriginalLockError;
use crate::error::ProtocolError;
use crate::error::RepositoryRenameError;
use crate::error::ScopeRequestError;
use crate::grpc::causal_lock_client::AcquireFailure;
use crate::grpc::causal_lock_client::AcquireStream;
use crate::quic::client::CongestionAlgorithm;
use crate::types::*;

/// Protocol interface
#[async_trait]
pub trait Protocol: Send + Sync {
    /// Connect to remote storage service, pacing what it sends with `congestion_algorithm` where
    /// the transport has a congestion controller.
    #[allow(clippy::too_many_arguments)]
    async fn storage(
        &self,
        connection: Weak<Connection>,
        remote_url: &str,
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        partition: Partition,
        index: usize,
        credentials: &Arc<SuppliedCredentials>,
        congestion_algorithm: CongestionAlgorithm,
    ) -> Result<Arc<dyn Storage>, ProtocolError>;

    /// Connect to remote revision service, over gRPC as every protocol reaches it.
    ///
    /// In the form `#[async_trait]` gives it, returning the box `grpc::revision_boxed` makes, in a
    /// function with no where-clauses, where its future is proved `Send`.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn revision<'life0, 'life1, 'life2, 'life3, 'life4, 'async_trait>(
        &'life0 self,
        connection: Weak<Connection>,
        remote_url: &'life1 str,
        auth_endpoint: &'life2 AuthEndpoint,
        identity: &'life3 str,
        repository: RepositoryId,
        credentials: &'life4 Arc<SuppliedCredentials>,
    ) -> Pin<Box<dyn Future<Output = Result<Arc<dyn Revision>, ProtocolError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        Self: 'async_trait,
    {
        crate::grpc::revision_boxed(
            connection,
            remote_url,
            auth_endpoint,
            identity,
            repository,
            credentials,
        )
    }

    /// Connect to remote repository service, over gRPC as every protocol reaches it.
    async fn repository(
        &self,
        connection: Weak<Connection>,
        remote_url: &str,
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        credentials: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Repository>, ProtocolError> {
        crate::grpc::repository(connection, remote_url, auth_endpoint, identity, credentials).await
    }

    /// Connect to remote admin service, over gRPC as every protocol reaches it.
    #[allow(clippy::too_many_arguments)]
    async fn admin(
        &self,
        connection: Weak<Connection>,
        remote_url: &str,
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        repository: RepositoryId,
        credentials: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Admin>, ProtocolError> {
        crate::grpc::admin(
            connection,
            remote_url,
            auth_endpoint,
            identity,
            repository,
            credentials,
        )
        .await
    }

    /// Connect to remote lock service, over gRPC as every protocol reaches it.
    #[allow(clippy::too_many_arguments)]
    async fn lock(
        &self,
        connection: Weak<Connection>,
        remote_url: &str,
        auth_endpoint: &AuthEndpoint,
        identity: &str,
        repository: RepositoryId,
        credentials: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Lock>, ProtocolError> {
        crate::grpc::lock(
            connection,
            remote_url,
            auth_endpoint,
            identity,
            repository,
            credentials,
        )
        .await
    }

    /// Connect to remote environment service, over gRPC as every protocol reaches it.
    ///
    /// In the form `#[async_trait]` gives it, returning the box `grpc::environment_boxed` makes, in
    /// a function with no where-clauses, where its future is proved `Send`.
    #[allow(clippy::type_complexity)]
    fn environment<'life0, 'life1, 'async_trait>(
        &'life0 self,
        connection: Weak<Connection>,
        remote_url: &'life1 str,
    ) -> Pin<
        Box<dyn Future<Output = Result<Arc<dyn Environment>, ProtocolError>> + Send + 'async_trait>,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        crate::grpc::environment_boxed(connection, remote_url)
    }
}

/// Storage protocol
#[async_trait]
pub trait Storage: Send + Sync {
    /// Start a session for the given partition and correlation ID.
    /// Returns a raw session ID. The caller is responsible for calling
    /// `session_stop` when done. Prefer `StorageConnector::session()` for
    /// automatic lifecycle management.
    async fn session_start(
        &self,
        partition: Partition,
        correlation_id: &str,
    ) -> Result<u32, ProtocolError>;

    /// Stop an active session, releasing server-side capacity.
    async fn session_stop(&self, session_id: u32) -> Result<(), ProtocolError>;

    /// The congestion controller the transport connection runs, as the transport reports it, where
    /// it has one.
    #[cfg(feature = "test-util")]
    async fn running_congestion_algorithm(&self) -> Option<CongestionAlgorithm> {
        None
    }

    /// Get the immutable fragment and payload for address
    async fn get(
        &self,
        session_id: u32,
        address: &Address,
    ) -> Result<(Fragment, Bytes), ProtocolError>;

    /// Get with priority scheduling hint for metadata/tree block reads.
    async fn get_priority(
        &self,
        session_id: u32,
        address: &Address,
    ) -> Result<(Fragment, Bytes), ProtocolError> {
        self.get(session_id, address).await
    }

    /// Get only the fragment metadata for an address — no payload bytes.
    ///
    /// Use this when the caller needs `Fragment` (`flags`, `size_payload`, `size_content`) but
    /// not the payload bytes, for example to learn whether an address exists and its size. It
    /// saves one payload transfer per address over `get`. The default implementation falls back
    /// to `get` and discards the payload; the gRPC, QUIC and socket clients override it with a
    /// metadata-only request.
    async fn get_metadata(
        &self,
        session_id: u32,
        address: &Address,
    ) -> Result<Fragment, ProtocolError> {
        let (fragment, _payload) = self.get(session_id, address).await?;
        Ok(fragment)
    }

    /// Put the immutable fragment and optional payload for address
    async fn put(
        &self,
        session_id: u32,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
    ) -> Result<(), ProtocolError>;

    /// Query if the given addresses exist
    async fn query(&self, session_id: u32, address: &[Address]) -> Result<Bytes, ProtocolError>;

    /// Verify the fragment at the given address
    async fn verify(
        &self,
        session_id: u32,
        address: &Address,
        heal: bool,
    ) -> Result<VerifyResult, ProtocolError>;

    /// Copy a fragment from `(source_partition, source_address)` to
    /// `(session.partition, source_address.hash, target_context)`.
    ///
    /// The hash is preserved by the transport (content-addressed); the target context lets the
    /// caller pivot the destination's dedup tag without ever transferring the payload — including
    /// the same-partition different-context case used for in-partition duplication.
    async fn copy(
        &self,
        session_id: u32,
        source_partition: Partition,
        source_address: Address,
        target_context: Context,
    ) -> Result<(), ProtocolError>;

    /// Load a mutable key's value.
    async fn mutable_load(
        &self,
        session_id: u32,
        key: &Hash,
        key_type: KeyType,
    ) -> Result<Hash, ProtocolError> {
        let _ = (session_id, key, key_type);
        Err(ProtocolError::internal("unsupported: mutable_load"))
    }

    /// `mutable_load(key)` followed by `get(Address { hash: resolved, context })`, performed
    /// server-side in one round trip.
    ///
    /// The key is always read as [`KeyType::Resolve`], so no key type is sent. `context` is
    /// required because the mutable store yields only a hash. `flags` is a `get_resolved_flags`
    /// bitmask; 0 for default behaviour.
    ///
    /// Returns `(resolved_hash, fragment, payload)`; the hash permits caching the key->hash
    /// mapping and verifying the payload.
    async fn get_resolved(
        &self,
        session_id: u32,
        key: &Hash,
        context: &Context,
        flags: u32,
    ) -> Result<(Hash, Fragment, Bytes), ProtocolError> {
        let _ = (session_id, key, context, flags);
        Err(ProtocolError::internal("unsupported: get_resolved"))
    }

    /// `put(address, fragment, payload)` followed by a `KeyType::Resolve` mapping of `key` to
    /// `address.hash`, performed server-side in one round trip. The write side of
    /// [`Storage::get_resolved`].
    ///
    /// The mapping lands only once the fragment is durably stored, so a key never resolves to
    /// content the server does not hold. Only a root fragment is published this way; a fragment
    /// list's leaves are written with ordinary [`Storage::put`] calls beforehand.
    ///
    /// A zero `address.hash` removes the mapping instead; `fragment` and `payload` are ignored.
    async fn put_resolved(
        &self,
        session_id: u32,
        key: &Hash,
        address: Address,
        fragment: Fragment,
        payload: Option<Bytes>,
    ) -> Result<(), ProtocolError> {
        let _ = (session_id, key, address, fragment, payload);
        Err(ProtocolError::internal("unsupported: put_resolved"))
    }

    /// Store a mutable key-value pair.
    async fn mutable_store(
        &self,
        session_id: u32,
        key: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<(), ProtocolError> {
        let _ = (session_id, key, value, key_type);
        Err(ProtocolError::internal("unsupported: mutable_store"))
    }

    /// Compare-and-swap a mutable key. Returns the current value of the key.
    async fn mutable_compare_and_swap(
        &self,
        session_id: u32,
        key: Hash,
        expected: Hash,
        value: Hash,
        key_type: KeyType,
    ) -> Result<Hash, ProtocolError> {
        let _ = (session_id, key, expected, value, key_type);
        Err(ProtocolError::internal("unsupported: mutable_cas"))
    }

    /// Gracefully close the underlying transport, draining any in-flight streams
    /// before sending the connection close frame. Default implementation is a no-op.
    async fn close(&self) {}
}

/// Revision protocol
#[async_trait]
pub trait Revision: Send + Sync {
    /// Create a branch with the given identifier and name and parent branch stack, in `scope`
    /// where it names one and otherwise in the scope the remote has it inherit.
    /// Returns the branch's record, whose latest revision tells a created branch from one that
    /// already existed. A create the remote refuses with `FAILED_PRECONDITION`, such as for the
    /// scope the branch would be in, is `InvalidArguments` with the remote's reason, except a
    /// refusal carrying the details of an address the remote doesn't hold, which is
    /// `AddressNotFound`.
    async fn branch_create(
        &self,
        branch: BranchId,
        name: &str,
        category: &str,
        creator: &str,
        stack: &[BranchPoint],
        scope: Option<ScopeId>,
    ) -> Result<BranchRecord, BranchCreateError>;

    /// Destroy the given branch
    async fn branch_delete(&self, branch: BranchId) -> Result<(), ProtocolError>;

    /// Query the branch information
    async fn branch_query(
        &self,
        id: Option<BranchId>,
        name: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError>;

    /// Offer `latest` as the latest revision of `branch`, and return the latest the remote holds
    /// after it. A remote that refuses the offer because its latest has moved on, or because a
    /// fast-forward merge onto it conflicts, and marks that refusal, fails it with
    /// `BranchAdvanced`, and one that lacks a fragment the revision names with `AddressNotFound`.
    async fn branch_push(
        &self,
        branch: BranchId,
        latest: Hash,
        force: bool,
        fast_forward_merge: bool,
    ) -> Result<BranchPushResponse, BranchPushError>;

    /// List the live branches, and the archived ones too with `include_deleted`; with `creator`,
    /// only those it created.
    async fn branch_list(
        &self,
        creator: Option<&str>,
        include_deleted: bool,
    ) -> Result<BranchListResponse, ProtocolError>;

    /// List at most `limit` branches. `None` means enumeration exceeded the limit.
    /// Implementations must stop consuming the stream when the limit is exceeded.
    async fn branch_list_bounded(
        &self,
        _limit: usize,
    ) -> Result<Option<BranchListResponse>, ProtocolError> {
        Err(ProtocolError::from(lore_base::error::NotSupported {
            operation: "bounded branch listing".to_string(),
        }))
    }

    async fn revision_list(
        &self,
        signature: RevisionListStart,
    ) -> Result<RevisionListResponse, ProtocolError>;

    /// Get the current branch metadata hash pointer
    async fn branch_metadata_get(&self, branch: BranchId) -> Result<Hash, ProtocolError>;

    /// Compare-and-swap the branch metadata hash pointer
    async fn branch_metadata_set(
        &self,
        branch: BranchId,
        expected: Hash,
        new: Hash,
    ) -> Result<MetadataSetResult, ProtocolError>;
}

/// Repository protocol
#[async_trait]
pub trait Repository: Send + Sync {
    /// Create a new repository
    #[allow(clippy::too_many_arguments)]
    async fn create(
        &self,
        id: RepositoryId,
        name: &str,
        description: &str,
        default_branch_id: Context,
        default_branch_name: &str,
        creator: &str,
        created: u64,
    ) -> Result<RepositoryData, ProtocolError>;

    /// Delete a repository
    async fn delete(&self, id: RepositoryId) -> Result<(), ProtocolError>;

    /// Rename the repository `id` to `name`. Its ID does not change.
    async fn rename(&self, id: RepositoryId, name: &str) -> Result<(), RepositoryRenameError>;

    /// Get repository metadata from id or name
    async fn query(
        &self,
        id: Option<RepositoryId>,
        name: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError>;

    /// List all repositories
    async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError>;

    /// Get the current repository metadata hash pointer
    async fn metadata_get(&self, id: RepositoryId) -> Result<Hash, ProtocolError>;

    /// Compare-and-swap the repository metadata hash pointer
    async fn metadata_set(
        &self,
        id: RepositoryId,
        expected: Hash,
        new: Hash,
    ) -> Result<MetadataSetResult, ProtocolError>;

    /// Create scope `id` named `name` in `repository`, or restore the archived scope `id` under
    /// `name`, and return it. A server that predates scopes fails every scope request with
    /// `NotSupported`.
    async fn scope_create(
        &self,
        repository: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError>;

    /// The scope of `repository` that `query` names.
    async fn scope_get(
        &self,
        repository: RepositoryId,
        query: ScopeQuery<'_>,
    ) -> Result<Scope, ScopeRequestError>;

    /// The scope of `repository` that `query` names, with its live latest count where the remote
    /// has a causal lock store.
    async fn scope_get_counted(
        &self,
        repository: RepositoryId,
        query: ScopeQuery<'_>,
    ) -> Result<ScopeLookup, ScopeRequestError>;

    /// Rename the live scope `id` of `repository` to `name`, and return it.
    async fn scope_rename(
        &self,
        repository: RepositoryId,
        id: ScopeId,
        name: &str,
    ) -> Result<Scope, ScopeRequestError>;

    /// Archive scope `id` of `repository`, and return it archived.
    async fn scope_archive(
        &self,
        repository: RepositoryId,
        id: ScopeId,
    ) -> Result<Scope, ScopeRequestError>;

    /// Purge scope `id` of `repository`: remove its record, its name and every entry the
    /// remote's lock store holds in its scope index for it.
    async fn scope_purge(
        &self,
        repository: RepositoryId,
        id: ScopeId,
    ) -> Result<(), ScopeRequestError>;
}

/// Admin protocol
#[async_trait]
pub trait Admin: Send + Sync {
    /// Obliterate the payloads and fragments for an address
    async fn obliterate(&self, address: Address) -> Result<(), ProtocolError>;
}

/// Lock protocol
#[async_trait]
pub trait Lock: Send + Sync {
    /// Acquire the lock over the resource(s)
    async fn lock(
        &self,
        resources: &[LockResource],
        owner: Option<&str>,
    ) -> Result<Vec<LockData>, OriginalLockError>;

    /// Query the lock(s) on a branch, by an owner or by a description
    async fn query(
        &self,
        branch: Option<Context>,
        owner: Option<&str>,
        description: Option<&str>,
    ) -> Result<Vec<LockData>, OriginalLockError>;

    /// Get the locking status of the resource(s)
    async fn status(&self, resources: &[LockResource]) -> Result<Vec<LockData>, OriginalLockError>;

    /// Release the locks held on the resource(s), and answer the resources whose lock was released:
    /// none where none of them has a lock. Unless the caller is a repository `Owner` or `Admin`, a
    /// lock another user holds when the server checks the resource fails the call, and no lock is
    /// released, and a lock another user takes on a resource the server found without one is left
    /// alone and left out of the answer. Where an attempt that may have released the locks failed
    /// and a later one finds no lock, the call fails as that attempt did.
    async fn unlock(
        &self,
        resources: &[LockResource],
    ) -> Result<Vec<LockResource>, OriginalLockError>;

    /// Open an acquisition of the causal lock service with `open`, on the repository this client
    /// serves.
    async fn acquire(&self, open: v1::Open) -> Result<AcquireStream, AcquireFailure>;

    /// Renew the leases of the causal locks `branch` holds on `file_ids` for the caller.
    async fn renew(
        &self,
        branch: BranchId,
        file_ids: &[Context],
    ) -> Result<Vec<v1::RenewResponse>, CausalLockError>;

    /// Release the causal locks `branch` holds on the files of `entries`, adding the answer for
    /// each entry to `answered` as it arrives, so `answered` holds every answer that arrived
    /// whether the call fails or is dropped. After a dropped connection or an unavailable lock
    /// store, only the entries the call's own answers in `answered` don't answer are sent again;
    /// answers `answered` held before the call, or that another call in flight adds to it, count
    /// for none. Each file is sent once, with its first entry, whatever `entries` repeats, as
    /// [`Self::force_release`] sends each id: entries in strictly ascending order of file id are
    /// sent as they are, and any others are sorted into a copy without repeats, one allocation and
    /// a sort per call.
    async fn release(
        &self,
        branch: BranchId,
        entries: &[v1::Entry],
        answered: &std::sync::Mutex<Vec<v1::ReleaseResponse>>,
    ) -> Result<(), CausalLockError>;

    /// The causal lock on each file `files` names, one answer for each.
    async fn causal_status(
        &self,
        files: &[v1::StatusRequest],
    ) -> Result<Vec<v1::StatusResponse>, CausalLockError>;

    /// The causal locks `request` selects.
    async fn causal_query(
        &self,
        request: &v1::QueryRequest,
    ) -> Result<Vec<v1::QueryResponse>, CausalLockError>;

    /// Release the causal locks `request` names, those on its file ids held on its branch and for
    /// its owner where it names them, adding to `released` the file ids of each answer as it
    /// arrives, also for an attempt that fails, is dropped or is made again after a reconnect. The
    /// server removes a lock before it answers, so a file whose answer didn't arrive isn't in
    /// `released`. An attempt made again sends only the file ids its own call has no answer for,
    /// whatever another call adds to `released`: a lock taken on a file after its answer arrived
    /// stays held, and one taken on a file whose answer didn't arrive is released and answered.
    /// Many file ids are sent in several requests of a bounded size, one after another, each with
    /// the request's branch and owner, so that one server stream is open at a time and each retry
    /// checks only its own part's answers, and a request naming an owner and no file ids in one.
    /// Each file id is sent once, whatever `request` repeats, since the server releases each id it
    /// is sent with a write of its own and would remove a lock taken on the file in between: ids in
    /// strictly ascending byte order are sent as they are, at one comparison per id; any others are
    /// sorted into a copy without repeats, one allocation and a sort per call.
    async fn force_release(
        &self,
        request: &v1::ForceReleaseRequest,
        released: &std::sync::Mutex<Vec<Bytes>>,
    ) -> Result<(), CausalLockError>;
}

/// Environment protocol
#[async_trait]
pub trait Environment: Send + Sync {
    /// Get server environment config
    async fn get(&self) -> Result<EnvironmentConfig, ProtocolError>;
}

/// Client-side authentication and authorization protocol trait.
///
/// Covers the full auth lifecycle: obtaining authentication tokens (via
/// interactive browser login, external token exchange, or refresh), exchanging
/// authentication tokens for repository-scoped authorization tokens, and
/// resolving user identities.
#[async_trait]
pub trait Authentication: Send + Sync {
    /// Starts an interactive authentication session.
    async fn start_auth_session(
        &self,
        auth_url: &str,
        client_state: &str,
        correlation_id: &str,
    ) -> Result<AuthSession, ProtocolError>;

    /// Polls an interactive auth session once.
    ///
    /// Answers [`AuthSessionPoll::Pending`] while the user has yet to
    /// approve, [`AuthSessionPoll::SlowDown`] when the backend wants the
    /// caller to poll less often, and [`AuthSessionPoll::Complete`] with the
    /// token once approved.
    ///
    /// The caller takes care of the cadence: it waits the session's `interval`
    /// between polls, widens it on `SlowDown`, and gives up at `expires_in`.
    async fn poll_auth_session(
        &self,
        auth_url: &str,
        client_state: &str,
        session_code: &str,
        correlation_id: &str,
    ) -> Result<AuthSessionPoll, ProtocolError>;

    /// Exchanges an external token for a URC authentication token.
    async fn exchange_external_token(
        &self,
        auth_url: &str,
        token: &str,
        token_type: &str,
        correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError>;

    /// Obtains an authentication token for a confidential client registered with
    /// the auth backend, which authenticates with its own ID and secret.
    async fn authenticate_client(
        &self,
        auth_url: &str,
        client_id: &str,
        client_secret: &str,
        correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError>;

    /// Refreshes the authentication token using a one-time-use refresh token.
    ///
    /// Fails with [`Disconnected`](lore_base::error::Disconnected) only when the refresh token
    /// cannot have reached the backend, so the caller may present it again. After any other
    /// failure the backend may have consumed it.
    async fn refresh_authentication(
        &self,
        auth_url: &str,
        refresh_token: &str,
        correlation_id: &str,
    ) -> Result<AuthenticationToken, ProtocolError>;

    /// Revokes the refresh token of a login at the auth backend.
    ///
    /// Fails with [`NotSupported`](lore_base::error::NotSupported) when the backend offers no
    /// revocation.
    async fn revoke_refresh_token(
        &self,
        auth_url: &str,
        refresh_token: &str,
        correlation_id: &str,
    ) -> Result<(), ProtocolError>;

    /// Exchanges an authentication token for an authorization token scoped
    /// to the given repository.
    async fn exchange_for_repository(
        &self,
        auth_url: &str,
        authn_token: &str,
        repository: RepositoryId,
        correlation_id: &str,
    ) -> Result<AuthorizationToken, ProtocolError>;

    /// Exchanges an authentication token for one authorization token scoped
    /// to the authorized subset of `resource_ids`, arbitrary non-repository
    /// resource identifiers, failing only if none are permitted. Each is passed
    /// through verbatim to the auth backend; the caller is responsible for any
    /// prefix convention.
    async fn exchange_for_custom_resources(
        &self,
        auth_url: &str,
        authn_token: &str,
        resource_ids: &[&str],
        correlation_id: &str,
    ) -> Result<AuthorizationToken, ProtocolError>;
}

/// Client-side directory lookup between user IDs and display names.
#[async_trait]
pub trait UserService: Send + Sync {
    /// Resolves user IDs to display names.
    async fn get_user_info(
        &self,
        user_url: &str,
        authz_token: &str,
        repository: RepositoryId,
        user_ids: &[String],
        correlation_id: &str,
    ) -> Result<Vec<ResolvedUser>, ProtocolError>;

    /// Resolves a display name back to a user ID. `None` when the service
    /// does not recognize the user.
    async fn get_user_id(
        &self,
        user_url: &str,
        authz_token: &str,
        repository: RepositoryId,
        display_name: &str,
        correlation_id: &str,
    ) -> Result<Option<ResolvedUser>, ProtocolError>;
}
