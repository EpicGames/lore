// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Lookups and commands whose remote refuses the caller fail with the refusal.

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthenticated;
use lore_base::error::NotAuthorized;
use lore_base::error::NotFound;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Fragment;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_base::types::TypedBytes;
use lore_error_set::prelude::*;
use lore_revision::branch;
use lore_revision::branch::BranchLatestStatus;
use lore_revision::branch::RemoteLatest;
use lore_revision::branch::merge::MergeIntoOptions;
use lore_revision::branch::push::MountPolicy;
use lore_revision::branch::push::PushRun;
use lore_revision::branch::push::collect_targets;
use lore_revision::branch::resolve_remote_latest;
use lore_revision::commit;
use lore_revision::commit::CommitOptions;
use lore_revision::commit::LinkCommits;
use lore_revision::file::audit::AuditError;
use lore_revision::file::audit::LoreFileAuditOutcome;
use lore_revision::file::audit::Reachability;
use lore_revision::file::audit::gap;
use lore_revision::file::diff;
use lore_revision::file::diff::DiffOptions;
use lore_revision::file::history;
use lore_revision::file::history::HistoryOptions;
use lore_revision::file::info;
use lore_revision::file::info::InfoOptions;
use lore_revision::file::obliterate;
use lore_revision::file::reset;
use lore_revision::file::reset::ResetMergeSide;
use lore_revision::file::reset::ResetOptions;
use lore_revision::file::stage;
use lore_revision::file::write;
use lore_revision::file::write::WriteFileOptions;
use lore_revision::instance::InstanceId;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::layer;
use lore_revision::layer::Layer;
use lore_revision::link::LinkFlags;
use lore_revision::link::refuse_link_cycle;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::MetadataInherit;
use lore_revision::node::BLOCK_NODE_COUNT;
use lore_revision::repository::MountKind;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::revision::ResolveSearchLocation;
use lore_revision::revision::history::require_remote_latest;
use lore_revision::revision::restore::RestoreOptions;
use lore_revision::stage::StageOptions;
use lore_revision::state::State;
use lore_storage::StoreError;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use lore_transport::BranchListResponse;
use lore_transport::BranchPushError;
use lore_transport::BranchPushResponse;
use lore_transport::BranchQueryResponse;
use lore_transport::BranchRecord;
use lore_transport::Connection;
use lore_transport::MetadataSetResult;
use lore_transport::ProtocolError;
use lore_transport::Revision;
use lore_transport::RevisionListResponse;
use lore_transport::RevisionListStart;
use lore_transport::SuppliedCredentials;
use lore_transport::auth::AuthEndpoint;
use lore_transport::auth::AuthMode;
use lore_transport::quic::client::CongestionAlgorithm;
use lore_transport::test_util::held_protocol::Unauthenticated;
use lore_transport::test_util::held_protocol::register_scheme;
use lore_transport::traits::Admin;
use lore_transport::traits::Environment;
use lore_transport::traits::Lock;
use lore_transport::traits::Protocol;
use lore_transport::traits::Repository;
use lore_transport::traits::Storage;
use serde::Serialize;
use zerocopy::IntoBytes;

use crate::branch::store_unreadable_metadata;
use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::TempDir;
use crate::helper::TestRepository;
use crate::helper::committed_repository;
use crate::helper::create_branch_on_instance;
use crate::helper::default_repository_creation_args;
use crate::helper::drop_fragment;
use crate::helper::in_memory;
use crate::helper::listed_paths;
use crate::helper::path_arguments;
use crate::helper::recorded;
use crate::helper::relative_path;
use crate::helper::setup_test_execution;
use crate::helper::stage_mounts;
use crate::helper::stage_paths;
use crate::helper::test_execution_with;
use crate::helper::test_file_write;
use crate::helper::test_repository_create_with_remote;
use crate::helper::test_store_create;

fn refusal() -> ProtocolError {
    ProtocolError::from(NotAuthorized)
}

/// What a [`RefusingRevision`] answers a branch query with.
#[derive(Default, Clone, Copy)]
pub(crate) enum BranchQueryAnswer {
    /// The refusal.
    #[default]
    Refusal,
    /// The branch, at this latest revision.
    Latest(Hash),
    /// No such branch.
    NotFound,
    /// A refusal of the caller's login.
    Unauthenticated,
    /// A lost connection.
    Disconnected,
    /// A cancel of the call.
    Cancelled,
    /// The branch with this metadata and no latest at the first query, and a cancel of the call
    /// at every later one.
    KnownThenCancelled(Hash),
    /// A cancel of the call at the first query, and the branch at this latest revision at every
    /// later one.
    CancelledThenLatest(Hash),
}

/// What a [`RefusingRevision`] answers a revision listing with.
#[derive(Default, Clone)]
pub(crate) enum ListingAnswer {
    /// The refusal.
    #[default]
    Refusal,
    /// A cancelled status, the call itself not cancelled.
    Cancelled,
    /// A cancel of the call, which cancels `call` and answers a cancelled status.
    CancellingTheCall(lore_revision::runtime::Cancellation),
    /// A cancel of the call for a listing from `cancelled`, and for any other, the refusal once
    /// `release` has a permit.
    CancelledFromElseHeld {
        cancelled: Hash,
        release: Arc<tokio::sync::Semaphore>,
    },
}

/// A remote revision service that refuses the caller on every request but a branch query, which it
/// answers with `answer`, and a revision listing, which it answers with `listing`. It counts its
/// branch queries, the listings it received and the held listings it answered.
#[derive(Default)]
pub(crate) struct RefusingRevision {
    queries: AtomicUsize,
    answer: BranchQueryAnswer,
    listing: ListingAnswer,
    listings: AtomicUsize,
    held_answered: AtomicUsize,
}

impl RefusingRevision {
    /// A service that holds no branch: every branch query answers `NotFound`.
    pub(crate) fn holding_none() -> Self {
        Self {
            answer: BranchQueryAnswer::NotFound,
            ..Self::default()
        }
    }

    /// A service that answers every branch query with `answer`.
    pub(crate) fn answering(answer: BranchQueryAnswer) -> Self {
        Self {
            answer,
            ..Self::default()
        }
    }

    /// A service that answers every revision listing with `listing`.
    pub(crate) fn listing(listing: ListingAnswer) -> Self {
        Self {
            listing,
            ..Self::default()
        }
    }

    /// The revision listings received.
    pub(crate) fn listings(&self) -> usize {
        self.listings.load(Ordering::SeqCst)
    }

    /// The listings held by [`ListingAnswer::CancelledFromElseHeld`] that were answered.
    pub(crate) fn held_answered(&self) -> usize {
        self.held_answered.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Revision for RefusingRevision {
    async fn branch_create(
        &self,
        _: BranchId,
        _: &str,
        _: &str,
        _: &str,
        _: &[BranchPoint],
        _: Option<lore_revision::scope::ScopeId>,
    ) -> Result<BranchRecord, ProtocolError> {
        Err(refusal())
    }

    async fn branch_delete(&self, _: BranchId) -> Result<(), ProtocolError> {
        Err(refusal())
    }

    async fn branch_query(
        &self,
        branch: Option<BranchId>,
        _: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError> {
        let asked = self.queries.fetch_add(1, Ordering::SeqCst);
        let latest = match self.answer {
            BranchQueryAnswer::Refusal => return Err(refusal()),
            BranchQueryAnswer::CancelledThenLatest(_) if asked == 0 => {
                return Err(ProtocolError::from(Cancelled));
            }
            BranchQueryAnswer::Latest(latest) | BranchQueryAnswer::CancelledThenLatest(latest) => {
                latest
            }
            BranchQueryAnswer::NotFound => return Err(ProtocolError::from(NotFound)),
            BranchQueryAnswer::Unauthenticated => {
                return Err(ProtocolError::from(NotAuthenticated));
            }
            BranchQueryAnswer::Disconnected => return Err(ProtocolError::from(Disconnected)),
            BranchQueryAnswer::Cancelled => return Err(ProtocolError::from(Cancelled)),
            BranchQueryAnswer::KnownThenCancelled(metadata) if asked == 0 => {
                return Ok(BranchQueryResponse {
                    id: branch.unwrap_or_default(),
                    metadata,
                    ..Default::default()
                });
            }
            BranchQueryAnswer::KnownThenCancelled(_) => {
                return Err(ProtocolError::from(Cancelled));
            }
        };
        Ok(BranchQueryResponse {
            id: branch.unwrap_or_default(),
            latest,
            ..Default::default()
        })
    }

    async fn branch_push(
        &self,
        _: BranchId,
        _: Hash,
        _: bool,
        _: bool,
    ) -> Result<BranchPushResponse, BranchPushError> {
        Err(refusal().into())
    }

    async fn branch_list(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> Result<BranchListResponse, ProtocolError> {
        Err(refusal())
    }

    async fn revision_list(
        &self,
        start: RevisionListStart,
    ) -> Result<RevisionListResponse, ProtocolError> {
        self.listings.fetch_add(1, Ordering::SeqCst);
        match &self.listing {
            ListingAnswer::Refusal => Err(refusal()),
            ListingAnswer::Cancelled => Err(ProtocolError::from(Cancelled)),
            ListingAnswer::CancellingTheCall(call) => {
                call.cancel();
                Err(ProtocolError::from(Cancelled))
            }
            ListingAnswer::CancelledFromElseHeld { cancelled, .. } if matches!(start, RevisionListStart::Signature(from) if from == *cancelled) => {
                Err(ProtocolError::from(Cancelled))
            }
            ListingAnswer::CancelledFromElseHeld { release, .. } => {
                let _released = release.acquire().await.expect("the release stays open");
                self.held_answered.fetch_add(1, Ordering::SeqCst);
                Err(refusal())
            }
        }
    }

    async fn branch_metadata_get(&self, _: BranchId) -> Result<Hash, ProtocolError> {
        Err(refusal())
    }

    async fn branch_metadata_set(
        &self,
        _: BranchId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(refusal())
    }
}

/// A connection whose revision service for `repository` refuses every request.
fn refusing_connection(repository: RepositoryId) -> Arc<Connection> {
    Connection::detached_revision(
        Vec::new(),
        Ok(()),
        repository,
        Arc::new(RefusingRevision::default()),
    )
}

/// A protocol whose server advertises no authentication, and which refuses the caller the connect
/// of every service but these, where set: the admin service, which it answers with `admin`, the
/// repository service, which it answers with `repository`, and the revision service of the
/// repository `served` names, which it answers with the service beside it. It records the
/// repository of each revision service connect.
#[derive(Default)]
pub(crate) struct RefusingProtocol {
    admin: Option<Arc<dyn Admin>>,
    repository: Option<Arc<dyn Repository>>,
    served: Option<(RepositoryId, Arc<dyn Revision>)>,
    revision_connects: parking_lot::Mutex<Vec<RepositoryId>>,
}

impl RefusingProtocol {
    /// A protocol that answers the repository service with `repository`, and refuses the caller
    /// the connect of every other service.
    pub(crate) fn serving_repository(repository: Arc<dyn Repository>) -> Self {
        Self {
            repository: Some(repository),
            ..Self::default()
        }
    }

    /// The protocol, answering the revision service of `repository` with `revision` too.
    pub(crate) fn with_revision(
        self,
        repository: RepositoryId,
        revision: Arc<dyn Revision>,
    ) -> Self {
        Self {
            served: Some((repository, revision)),
            ..self
        }
    }
}

#[async_trait]
impl Protocol for RefusingProtocol {
    async fn storage(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: Partition,
        _: usize,
        _: &Arc<SuppliedCredentials>,
        _: CongestionAlgorithm,
    ) -> Result<Arc<dyn Storage>, ProtocolError> {
        Err(refusal())
    }

    async fn revision(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        repository: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Revision>, ProtocolError> {
        self.revision_connects.lock().push(repository);
        match &self.served {
            Some((served, revision)) if *served == repository => Ok(revision.clone()),
            _ => Err(refusal()),
        }
    }

    async fn repository(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Repository>, ProtocolError> {
        self.repository.clone().ok_or_else(refusal)
    }

    async fn admin(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Admin>, ProtocolError> {
        self.admin.clone().ok_or_else(refusal)
    }

    async fn lock(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Lock>, ProtocolError> {
        Err(refusal())
    }

    async fn environment(
        &self,
        _: Weak<Connection>,
        _: &str,
    ) -> Result<Arc<dyn Environment>, ProtocolError> {
        Ok(Arc::new(Unauthenticated))
    }
}

/// A connection whose services all refuse the caller's connect.
fn refusing_services() -> Arc<Connection> {
    Connection::detached_protocol(Arc::new(RefusingProtocol::default()))
}

/// A connection the connection cache holds, which is taken out of the cache when this is dropped.
pub(crate) struct CachedConnection(pub(crate) Arc<Connection>);

impl Drop for CachedConnection {
    fn drop(&mut self) {
        lore_transport::connection::remove_connection(self.0.clone());
    }
}

/// A connection over `protocol` to a remote of its own, opened for `repository` as a command opens
/// one. The connection cache holds it as it holds a command's, so a link or a layer context
/// connecting from it is handed it, until the [`CachedConnection`] is dropped. It registers
/// `protocol` with [`register_scheme`].
pub(crate) async fn connected(
    protocol: Arc<dyn Protocol>,
    repository: RepositoryId,
) -> CachedConnection {
    let scheme = register_scheme(protocol);
    CachedConnection(
        lore_transport::connection::connect(
            &format!("{scheme}://remote.invalid"),
            "",
            repository,
            1,
            "",
            "",
            AuthMode::Auto,
            None,
        )
        .await
        .expect("the remote advertises no authentication"),
    )
}

/// An admin service that answers every obliterate with its error.
struct FailingAdmin(ProtocolError);

#[async_trait]
impl Admin for FailingAdmin {
    async fn obliterate(&self, _: Address) -> Result<(), ProtocolError> {
        Err(self.0.clone())
    }
}

/// A connection whose admin service answers every obliterate with `error`, and whose other services
/// refuse the caller's connect.
fn failing_admin(error: ProtocolError) -> Arc<Connection> {
    Connection::detached_protocol(Arc::new(RefusingProtocol {
        admin: Some(Arc::new(FailingAdmin(error))),
        ..RefusingProtocol::default()
    }))
}

/// A writable context for `repository` on in-memory stores, holding nothing, whose remote is
/// `remote`.
///
/// Each test gives its contexts a repository of their own: a read joins a read of the same address
/// in the same repository already in flight, in any test, and takes its failure.
pub(crate) async fn context_with_remote(
    repository: RepositoryId,
    remote: RemoteState,
) -> Arc<RepositoryContext> {
    context_with_remote_over(repository, remote, |mutable| mutable).await
}

/// [`context_with_remote`] whose mutable store is the one `mutable` makes of its in-memory mutable
/// store, such as a [`HookedStore`] over it.
pub(crate) async fn context_with_remote_over(
    repository: RepositoryId,
    remote: RemoteState,
    mutable: impl FnOnce(Arc<dyn lore_storage::MutableStore>) -> Arc<dyn lore_storage::MutableStore>,
) -> Arc<RepositoryContext> {
    let (immutable, in_memory) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    Arc::new(
        RepositoryContext::new_with_state(
            None,
            immutable,
            mutable(in_memory),
            repository,
            InstanceId::default(),
            remote,
            Arc::default(),
            None,
        )
        .with_write_token(in_memory::token()),
    )
}

/// Each way the remote of `repository` refuses the caller: the connect, the connect of a service,
/// and every request to a service it connected.
fn refusing_remotes(
    repository: RepositoryId,
) -> [(&'static str, Result<Arc<Connection>, ProtocolError>); 3] {
    [
        ("refused connect", Err(refusal())),
        ("refused service", Ok(refusing_services())),
        ("refused request", Ok(refusing_connection(repository))),
    ]
}

/// A context holding nothing over each of the [`refusing_remotes`], all for one repository of their
/// own, which a test reads through one context at a time.
async fn refusing_contexts() -> Vec<(&'static str, Arc<RepositoryContext>)> {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let mut contexts = Vec::new();
    for (name, remote) in refusing_remotes(repository) {
        let remote = match remote {
            Ok(connection) => RemoteState::Connected(connection),
            Err(refusal) => RemoteState::Failed(refusal),
        };
        contexts.push((name, context_with_remote(repository, remote).await));
    }
    contexts
}

/// An instance on its default branch at no revision, whose remote refused the connect.
async fn refused_instance() -> TestRepository {
    let (immutable, mutable, _execution) = test_store_create()
        .await
        .expect("in-memory stores should be creatable");
    test_repository_create_with_remote(
        immutable,
        mutable,
        Context::from(uuid::Uuid::now_v7()).into(),
        Err(refusal()),
    )
    .await
}

/// The repository the linked state of [`linked_committed_instance`] links.
fn linked_repository() -> RepositoryId {
    RepositoryId::from([9; 16])
}

/// [`linked_committed_instance`] opened again over a remote that refuses the connect.
async fn refused_committed_instance() -> (Arc<RepositoryContext>, Hash, TempDir) {
    let (repository, linked, tempdir) = linked_committed_instance().await;
    (
        reopened(&repository, &tempdir, Err(refusal())),
        linked,
        tempdir,
    )
}

/// [`linked_committed_instance`] opened again over a remote that serves the instance's repository,
/// holding no branch of it, and refuses the caller every other repository, beside the protocol that
/// remote runs and the cached connection to it.
async fn served_committed_instance() -> (
    Arc<RepositoryContext>,
    Hash,
    TempDir,
    Arc<RefusingProtocol>,
    CachedConnection,
) {
    let (repository, linked, tempdir) = linked_committed_instance().await;
    let (served, protocol, remote) = served_instance(&repository, &tempdir).await;
    (served, linked, tempdir, protocol, remote)
}

/// `repository` opened again over a remote that serves its repository, holding no branch of it,
/// and refuses the caller every other repository, beside the protocol that remote runs and the
/// cached connection to it.
async fn served_instance(
    repository: &RepositoryContext,
    tempdir: &TempDir,
) -> (
    Arc<RepositoryContext>,
    Arc<RefusingProtocol>,
    CachedConnection,
) {
    let served: Arc<dyn Revision> = Arc::new(RefusingRevision {
        answer: BranchQueryAnswer::NotFound,
        ..RefusingRevision::default()
    });
    let protocol = Arc::new(RefusingProtocol {
        served: Some((repository.id, served)),
        ..RefusingProtocol::default()
    });
    let remote = connected(protocol.clone(), repository.id).await;
    (
        reopened(repository, tempdir, Ok(remote.0.clone())),
        protocol,
        remote,
    )
}

/// A committed instance, and the state of its revision with a link to [`linked_repository`] added,
/// stored and anchored nowhere. The instance's directory is removed with the [`TempDir`].
async fn linked_committed_instance() -> (Arc<RepositoryContext>, Hash, TempDir) {
    let (repository, tempdir) = committed_repository("", &[]).await;
    let linked = state_linking(&repository, Hash::from([9; 32])).await;
    (repository, linked, tempdir)
}

/// The state of `repository`'s current revision with a link to [`linked_repository`] at `pin`
/// added, stored and anchored nowhere.
async fn state_linking(repository: &Arc<RepositoryContext>, pin: Hash) -> Hash {
    let token = repository
        .try_write_token()
        .expect("The repository was opened for writing");
    let (revision, _branch) = lore_revision::instance::load_current_anchor_boxed(repository)
        .await
        .expect("loading the current anchor");
    let state = State::deserialize(repository.clone(), revision)
        .await
        .expect("reading the committed state");
    state
        .link_add(
            repository.clone(),
            linked_repository(),
            BranchId::default(),
            pin,
            1,
            LinkFlags::NoFlags,
        )
        .await
        .expect("adding a link");
    state.mark_dirty();
    state
        .serialize(repository.clone(), token)
        .await
        .expect("storing the linked state")
}

/// `repository`, rooted at `tempdir`, opened again over `remote`.
pub(crate) fn reopened(
    repository: &RepositoryContext,
    tempdir: &TempDir,
    remote: Result<Arc<Connection>, ProtocolError>,
) -> Arc<RepositoryContext> {
    reopened_over(repository, tempdir, RemoteState::from_result(remote))
}

/// `repository`, rooted at `tempdir`, opened again over a remote in the state `remote`.
pub(crate) fn reopened_over(
    repository: &RepositoryContext,
    tempdir: &TempDir,
    remote: RemoteState,
) -> Arc<RepositoryContext> {
    let args = default_repository_creation_args(
        repository.immutable_store(),
        repository.mutable_store.clone(),
    )
    .with_path(tempdir.path())
    .with_id(repository.id)
    .with_instance_id(repository.instance_id);
    Arc::new(
        RepositoryContext::new_with_state(
            args.paths,
            args.immutable_store,
            args.mutable_store,
            args.id,
            args.instance_id,
            remote,
            args.filter,
            args.filesystem_provider,
        )
        .with_write_token(token_of(repository)),
    )
}

/// Creates the branch `feature` through `repository`.
async fn create_feature_branch(
    repository: Arc<RepositoryContext>,
) -> Result<(), branch::create::CreateError> {
    create_branch_on_instance(&repository, "feature", None, "", false).await
}

async fn with_execution<F: Future>(body: F) -> F::Output {
    LORE_CONTEXT.scope(setup_test_execution(), body).await
}

/// A remote latest query that may find no branch reads only the remote's not-found as a missing
/// branch, and returns a failed query, which a lookup that creates a missing branch must not take
/// for one.
#[tokio::test]
async fn a_remote_latest_query_tells_a_missing_branch_from_a_failed_query() {
    Box::pin(with_execution(async {
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let latest = Hash::from([7; 32]);
        let query = async |answer| {
            let remote = Connection::detached_revision(
                Vec::new(),
                Ok(()),
                repository,
                Arc::new(RefusingRevision {
                    answer,
                    ..RefusingRevision::default()
                }),
            );
            branch::remote_latest_if_present(remote, repository, BranchId::default()).await
        };

        assert_eq!(
            query(BranchQueryAnswer::Latest(latest)).await.unwrap(),
            Some(latest)
        );
        assert_eq!(query(BranchQueryAnswer::NotFound).await.unwrap(), None);
        let failed = query(BranchQueryAnswer::Disconnected)
            .await
            .expect_err("a failed query is no missing branch");
        assert!(failed.is_disconnected(), "{failed}");
    }))
    .await;
}

/// The remote latest a history of remote data starts from reads only the remote's not-found as no
/// history, and fails where the remote can't be reached or queried.
#[tokio::test]
async fn a_remote_history_start_fails_where_the_remote_fails() {
    Box::pin(with_execution(async {
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let latest = Hash::from([7; 32]);
        let start = async |remote| {
            let context = context_with_remote(repository, remote).await;
            require_remote_latest(context, BranchId::default()).await
        };
        let answering = |answer| {
            RemoteState::Connected(Connection::detached_revision(
                Vec::new(),
                Ok(()),
                repository,
                Arc::new(RefusingRevision {
                    answer,
                    ..RefusingRevision::default()
                }),
            ))
        };

        assert_eq!(
            start(answering(BranchQueryAnswer::Latest(latest)))
                .await
                .unwrap(),
            latest
        );
        assert!(
            start(answering(BranchQueryAnswer::NotFound))
                .await
                .unwrap()
                .is_zero()
        );
        let lost = start(answering(BranchQueryAnswer::Disconnected))
            .await
            .expect_err("a lost connection is no missing branch");
        assert!(lost.is_disconnected(), "{lost}");
        let refused = start(answering(BranchQueryAnswer::Refusal))
            .await
            .expect_err("a refusal is no missing branch");
        assert!(lore_base::error::is_refusal(&refused), "{refused}");
        let unreachable = start(RemoteState::Failed(ProtocolError::from(Disconnected)))
            .await
            .expect_err("an unreachable remote is no missing branch");
        assert!(unreachable.is_disconnected(), "{unreachable}");
        let unconfigured = start(RemoteState::Offline)
            .await
            .expect_err("a repository with no remote has no remote history");
        assert!(unconfigured.is_no_remote(), "{unconfigured}");
    }))
    .await;
}

/// Whether a repository holds a branch it holds no copy of is the remote's answer: its not-found
/// reads as absent, and a lost connection or a refusal fails. A repository with no remote to ask
/// holds what it holds locally.
#[tokio::test]
async fn holding_a_branch_reads_only_the_remotes_not_found_as_absent() {
    Box::pin(with_execution(async {
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let branch = BranchId::from([1; 16]);
        let holds = async |answer| {
            let remote = Connection::detached_revision(
                Vec::new(),
                Ok(()),
                repository,
                Arc::new(RefusingRevision {
                    answer,
                    ..RefusingRevision::default()
                }),
            );
            let context = context_with_remote(repository, RemoteState::Connected(remote)).await;
            branch::holds(&context, branch).await
        };

        assert!(!holds(BranchQueryAnswer::NotFound).await.unwrap());
        let lost = holds(BranchQueryAnswer::Disconnected)
            .await
            .expect_err("a lost connection is no missing branch");
        assert!(lost.is_disconnected(), "{lost}");
        let refused = holds(BranchQueryAnswer::Refusal)
            .await
            .expect_err("a refusal is no missing branch");
        assert!(lore_base::error::is_refusal(&refused), "{refused}");
        let unconnected = context_with_remote(repository, RemoteState::Offline).await;
        assert!(!branch::holds(&unconnected, branch).await.unwrap());
    }))
    .await;
}

/// A commit through a link makes the branch the link follows in a linked repository that lacks it,
/// under the name the repository holding the link gives it, and a failed commit takes it back unless
/// another commit moved it since. Nothing is made in a dry run, nor where the repository holding the
/// link lacks the branch too.
#[tokio::test]
async fn a_commit_through_a_link_makes_the_followed_branch_and_a_failed_one_takes_it_back() {
    Box::pin(with_execution(async {
        let (holder, _tempdir) = committed_repository("", &[]).await;
        let (pin, branch) = lore_revision::instance::load_current_anchor_boxed(&holder)
            .await
            .expect("loading the current anchor");
        let linked = context_with_remote(
            RepositoryId::from(uuid::Uuid::now_v7()),
            RemoteState::Offline,
        )
        .await;

        let dry_run = LORE_CONTEXT
            .scope(
                test_execution_with(LoreGlobalArgs {
                    dry_run: 1,
                    ..LoreGlobalArgs::default()
                }),
                branch::make_followed_branch(&holder, &linked, branch, pin),
            )
            .await
            .expect("a dry run makes nothing");
        assert!(!dry_run);
        assert!(
            !branch::make_followed_branch(&holder, &linked, BranchId::from([2; 16]), pin)
                .await
                .expect("a branch the holder lacks is made nowhere")
        );

        assert!(
            branch::make_followed_branch(&holder, &linked, branch, pin)
                .await
                .expect("the branch is made where the linked repository lacks it")
        );
        let made = branch::metadata_local(linked.clone(), branch)
            .await
            .expect("the branch was made in the linked repository");
        let held = branch::metadata_local(holder.clone(), branch)
            .await
            .expect("the holder holds the branch");
        assert_eq!(branch::name(&made).unwrap(), branch::name(&held).unwrap());
        assert_eq!(
            branch::load_latest(linked.clone(), branch).await.unwrap(),
            pin
        );

        let other = Hash::from([7; 32]);
        let move_latest = async |from, to| {
            branch::store_latest(
                linked.clone(),
                branch,
                from,
                to,
                BranchLatestStatus::Divergent,
            )
            .await
            .expect("moving the made branch");
        };
        let roll_back = async || {
            let link_commits = LinkCommits::default();
            link_commits.record_made(linked.clone(), branch, pin);
            link_commits.roll_back().await;
        };

        move_latest(pin, other).await;
        roll_back().await;
        assert_eq!(
            branch::load_latest(linked.clone(), branch).await.unwrap(),
            other
        );
        branch::metadata_local(linked.clone(), branch)
            .await
            .expect("a branch another commit moved is left");

        move_latest(other, pin).await;
        roll_back().await;
        let taken_back = branch::metadata_local(linked.clone(), branch)
            .await
            .expect_err("the branch was taken back");
        assert!(taken_back.is_branch_not_found(), "{taken_back}");
    }))
    .await;
}

/// A read of the followed branch's metadata in the linked repository holding the link that a
/// cancel of the call stops fails the making of the branch, and makes no branch from the instance
/// root's metadata.
#[tokio::test]
async fn a_cancelled_read_of_the_holders_branch_makes_no_followed_branch() {
    Box::pin(with_execution(async {
        let (root, tempdir) = committed_repository("", &[]).await;
        let (pin, branch) = lore_revision::instance::load_current_anchor_boxed(&root)
            .await
            .expect("loading the current anchor");
        let holder_id = RepositoryId::from(uuid::Uuid::now_v7());
        let (holder_metadata, _) =
            branch::mutable_key(root.salt(), branch::METADATA, holder_id, branch);
        let cancelling = HookedStore::wrap(
            root.try_mutable_store_arc().expect("a writable repository"),
            move |call, key, _| match call {
                StoreCall::Load if key == holder_metadata => Err(StoreError::from(Cancelled)),
                _ => Ok(()),
            },
            None,
        );
        let over = Arc::new(RepositoryContext::new(
            default_repository_creation_args(root.immutable_store(), cancelling)
                .with_path(tempdir.path())
                .with_id(root.id)
                .with_instance_id(root.instance_id),
        ));
        let holder = over.to_link_context(holder_id).await;
        let linked = context_with_remote(
            RepositoryId::from(uuid::Uuid::now_v7()),
            RemoteState::Offline,
        )
        .await;

        let made = branch::make_followed_branch(&holder, &linked, branch, pin).await;

        assert!(
            made.as_ref().is_err_and(|err| err.is_cancelled()),
            "{made:?}"
        );
        let absent = branch::metadata_local(linked.clone(), branch)
            .await
            .expect_err("no branch was made in the linked repository");
        assert!(absent.is_branch_not_found(), "{absent}");
    }))
    .await;
}

/// The remote latest query reports a refusal of the caller's login, at the connect or at the query,
/// as one, and a refusal of access to the repository as unauthorized only.
#[tokio::test]
async fn a_remote_latest_query_reports_a_refused_login() {
    Box::pin(with_execution(async {
        let repository = RepositoryId::from(uuid::Uuid::now_v7());
        let unauthenticated_query = Connection::detached_revision(
            Vec::new(),
            Ok(()),
            repository,
            Arc::new(RefusingRevision {
                answer: BranchQueryAnswer::Unauthenticated,
                ..RefusingRevision::default()
            }),
        );
        let configured = RemoteLatest {
            configured: true,
            ..RemoteLatest::default()
        };
        let connected = RemoteLatest {
            connected: true,
            ..configured
        };
        let cases = [
            (
                "login refused at the connect",
                RemoteState::Failed(ProtocolError::from(NotAuthenticated)),
                RemoteLatest {
                    unauthenticated: true,
                    ..configured
                },
            ),
            (
                "login refused at the query",
                RemoteState::Connected(unauthenticated_query),
                RemoteLatest {
                    unauthenticated: true,
                    ..connected
                },
            ),
            (
                "access refused at the connect",
                RemoteState::Failed(refusal()),
                configured,
            ),
            (
                "access refused at the query",
                RemoteState::Connected(refusing_connection(repository)),
                connected,
            ),
        ];
        for (name, remote, expected) in cases {
            let context = context_with_remote(repository, remote).await;
            let remote = resolve_remote_latest(&context, BranchId::from([1; 16]))
                .await
                .expect(name);
            assert_eq!(remote, expected, "{name}");
        }
    }))
    .await;
}

/// A revision's state the instance does not hold is read from the remote, whose refusal is the
/// read's failure.
#[tokio::test]
async fn a_state_read_the_remote_refuses_reports_the_refusal() {
    Box::pin(with_execution(async {
        for refusal in [
            ProtocolError::from(NotAuthenticated),
            ProtocolError::from(NotAuthorized),
        ] {
            let code = refusal.ffi_code();
            let repository = context_with_remote(
                RepositoryId::from(uuid::Uuid::now_v7()),
                RemoteState::Failed(refusal),
            )
            .await;
            let Err(error) = State::deserialize(repository, Hash::from([6; 32])).await else {
                panic!("the remote refuses the read");
            };
            assert_eq!(error.ffi_code(), code, "{error:?}");
        }
    }))
    .await;
}

/// A find by metadata whose walk reads a state the instance does not hold from the remote, which
/// refuses the caller, fails with the refusal.
#[tokio::test]
async fn a_find_by_metadata_the_remote_refuses_a_state_reports_the_refusal() {
    Box::pin(with_execution(async {
        for refusal in [
            ProtocolError::from(NotAuthenticated),
            ProtocolError::from(NotAuthorized),
        ] {
            let code = refusal.ffi_code();
            let repository = context_with_remote(
                RepositoryId::from(uuid::Uuid::now_v7()),
                RemoteState::Failed(refusal),
            )
            .await;
            let found = lore_revision::find::revision_by_metadata(
                repository,
                BranchId::from(uuid::Uuid::now_v7()),
                Hash::from([6; 32]),
                "key",
                None,
            )
            .await;
            let Err(error) = found else {
                panic!("the remote refuses the find, found {found:?}");
            };
            assert_eq!(error.ffi_code(), code, "{error:?}");
        }
    }))
    .await;
}

/// A find by number from the branch latest, whose local latest names a state the instance does not
/// hold, fails with the refusal of the remote's connect.
#[tokio::test]
async fn a_find_by_number_the_remote_refuses_to_connect_reports_the_refusal() {
    Box::pin(with_execution(async {
        for refusal in [
            ProtocolError::from(NotAuthenticated),
            ProtocolError::from(NotAuthorized),
        ] {
            let code = refusal.ffi_code();
            let repository = context_with_remote(
                RepositoryId::from(uuid::Uuid::now_v7()),
                RemoteState::Failed(refusal),
            )
            .await;
            let branch = BranchId::from(uuid::Uuid::now_v7());
            branch::store_latest(
                repository.clone(),
                branch,
                Hash::default(),
                Hash::from([6; 32]),
                BranchLatestStatus::Divergent,
            )
            .await
            .expect("the local latest is stored");
            let found =
                lore_revision::find::revision_by_number(repository, branch, Hash::default(), 5)
                    .await;
            let Err(error) = found else {
                panic!("the remote refuses the find, found {found:?}");
            };
            assert_eq!(error.ffi_code(), code, "{error:?}");
        }
    }))
    .await;
}

/// An audit whose chain crosses into a linked repository reports that repository's state, refused
/// by the remote, as an unavailable link.
#[tokio::test]
async fn a_refused_linked_state_is_an_unavailable_link_to_an_audit() {
    with_execution(async {
        let linked = context_with_remote(
            RepositoryId::from(uuid::Uuid::now_v7()),
            RemoteState::Failed(refusal()),
        )
        .await;
        let read = State::deserialize(linked, Hash::from([5; 32]))
            .await
            .map(|_state| ())
            .forward::<AuditError>("reading the linked state");
        let outcome = gap(
            read,
            Reachability {
                linked: true,
                offline: false,
            },
        );
        assert!(
            matches!(outcome, Ok(Err(LoreFileAuditOutcome::LinkUnavailable))),
            "{outcome:?}"
        );
    })
    .await;
}

/// The remote's answer for a branch's latest revision is the refusal, not a branch the remote
/// does not hold.
#[tokio::test]
async fn a_remote_latest_lookup_reports_the_refusal() {
    with_execution(async {
        let error = branch::load_remote_latest(
            refusing_connection(RepositoryId::default()),
            RepositoryId::default(),
            BranchId::from([1; 16]),
        )
        .await
        .expect_err("the remote refuses the query");
        assert!(error.is_not_authorized(), "{error:?}");
    })
    .await;
}

/// A branch the instance holds nothing for is looked up on the remote: its id by name, the branch
/// by name and by id, its metadata, whether it exists without a latest revision, and the stacks a
/// diff base is resolved from.
#[tokio::test]
async fn a_branch_lookup_on_the_remote_reports_the_refusal() {
    Box::pin(with_execution(async {
        let (source, target) = (BranchId::from([1; 16]), BranchId::from([2; 16]));
        for (name, repository) in refusing_contexts().await {
            let error = branch::load_name_to_id(repository.clone(), "feature")
                .await
                .expect_err(name);
            assert!(error.is_not_authorized(), "{name}, by name: {error:?}");

            for specifier in ["feature".to_string(), source.to_string()] {
                let error = branch::resolve(repository.clone(), &specifier)
                    .await
                    .expect_err(name);
                assert!(error.is_not_authorized(), "{name}, {specifier}: {error:?}");
            }

            let error = branch::metadata_hash(repository.clone(), source)
                .await
                .expect_err(name);
            assert!(
                error.is_not_authorized(),
                "{name}, metadata hash: {error:?}"
            );

            let error = branch::metadata(repository.clone(), source)
                .await
                .expect_err(name);
            assert!(error.is_not_authorized(), "{name}, metadata: {error:?}");

            let error = branch::load_latest(repository.clone(), source)
                .await
                .expect_err(name);
            assert!(error.is_not_authorized(), "{name}, latest: {error:?}");

            let error = branch::resolve_diff3_base(
                repository,
                source,
                Hash::from([1; 32]),
                target,
                Hash::from([2; 32]),
            )
            .await
            .expect_err(name);
            assert!(error.is_not_authorized(), "{name}, diff base: {error:?}");
        }
    }))
    .await;
}

/// A context holding nothing whose remote's revision service is the [`RefusingRevision`] returned
/// beside it.
async fn counting_refusal_context() -> (Arc<RepositoryContext>, Arc<RefusingRevision>) {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let revision = Arc::new(RefusingRevision::default());
    let connection =
        Connection::detached_revision(Vec::new(), Ok(()), repository, revision.clone());
    (
        context_with_remote(repository, RemoteState::Connected(connection)).await,
        revision,
    )
}

/// A branch resolution the remote refuses asks the remote once, by name and by id.
#[tokio::test]
async fn a_refused_branch_resolution_asks_the_remote_once() {
    with_execution(async {
        for specifier in ["feature".to_string(), BranchId::from([1; 16]).to_string()] {
            let (repository, revision) = counting_refusal_context().await;
            let error = branch::resolve(repository, &specifier)
                .await
                .expect_err(&specifier);
            assert!(error.is_not_authorized(), "{specifier}: {error:?}");
            assert_eq!(revision.queries.load(Ordering::SeqCst), 1, "{specifier}");
        }
    })
    .await;
}

/// A branch metadata lookup the remote refuses asks the remote once.
#[tokio::test]
async fn a_refused_branch_metadata_lookup_asks_the_remote_once() {
    with_execution(async {
        let (repository, revision) = counting_refusal_context().await;
        let error = branch::metadata(repository, BranchId::from([1; 16]))
            .await
            .expect_err("the remote refuses the query");
        assert!(error.is_not_authorized(), "{error:?}");
        assert_eq!(revision.queries.load(Ordering::SeqCst), 1);
    })
    .await;
}

/// A branch whose metadata hash the instance holds, over local bytes that are not metadata, has
/// its metadata looked up on the remote.
#[tokio::test]
async fn a_branch_metadata_lookup_past_an_unreadable_local_copy_reports_the_refusal() {
    Box::pin(with_execution(async {
        let branch = BranchId::from([1; 16]);
        for (name, repository) in refusing_contexts().await {
            store_unreadable_metadata(&repository, branch).await;
            let error = branch::metadata(repository, branch).await.expect_err(name);
            assert!(error.is_not_authorized(), "{name}: {error:?}");
        }
    }))
    .await;
}

/// A batch of a line that leaves the local store, over each refusing remote, holds the revisions
/// the walk of the local store read: the refusal ends the line there.
#[tokio::test]
async fn a_batch_over_a_refusing_remote_holds_the_local_revisions() {
    Box::pin(with_execution(async {
        for (name, repository) in refusing_contexts().await {
            let line = crate::branch::write_line(&repository, Hash::from([9; 32]), 2, 2).await;

            let history = lore_revision::find::batch_load_history(repository, line[1])
                .await
                .expect(name);

            assert_eq!(history, vec![(3, line[1]), (2, line[0])], "{name}");
        }
    }))
    .await;
}

/// Two revisions of one branch whose history lines don't meet take the branch point as the
/// candidate for their diff base. The branch point is in the branch's metadata, and the instance
/// reads metadata it does not hold from the remote. Where the remote refuses that read, the
/// resolve fails with the refusal. It does not treat the branch as one with no branch point.
#[tokio::test]
async fn a_diff_base_on_one_branch_reports_the_refusal_of_its_metadata() {
    Box::pin(with_execution(async {
        let (refused, linked, _tempdir) = refused_committed_instance().await;
        let (revision, current_branch) =
            lore_revision::instance::load_current_anchor_boxed(&refused)
                .await
                .expect("loading the current anchor");
        let metadata = branch::metadata_hash(refused.clone(), current_branch)
            .await
            .expect("the instance holds the metadata hash");
        drop_fragment(&refused, metadata).await;

        let error =
            branch::resolve_diff3_base(refused, current_branch, revision, current_branch, linked)
                .await
                .expect_err("the remote refuses the metadata");
        assert!(error.is_not_authorized(), "{error:?}");
    }))
    .await;
}

/// A create looks the new branch's metadata up, on the remote where the instance holds none. The
/// remote's refusal of the connect, of the revision service's connect or of the query fails the
/// create before it writes the branch or moves the instance onto it.
#[tokio::test]
async fn creating_a_branch_the_remote_refuses_writes_nothing() {
    Box::pin(with_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let anchor = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("loading the current anchor");
        let feature = BranchId::from([5; 16]);
        let mut differing = Vec::new();
        for (case, remote) in refusing_remotes(repository.id) {
            let refused = reopened(&repository, &tempdir, remote);
            let created =
                create_branch_on_instance(&refused, "feature", Some(feature), "", false).await;
            expect_refused(&mut differing, case, created);
            match branch::load_name_to_id_local(refused.clone(), "feature").await {
                Err(err) if err.is_branch_not_found() => {}
                mapped => differing.push(format!("{case}: the name maps to {mapped:?}")),
            }
            if branch::exist_local(refused.clone(), feature).await {
                differing.push(format!("{case}: the branch has metadata"));
            }
            let current = lore_revision::instance::load_current_anchor_boxed(&refused).await;
            if current.as_ref().ok() != Some(&anchor) {
                differing.push(format!("{case}: the current anchor is {current:?}"));
            }
        }
        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// A create makes the new branch in each linked repository, once the instance's own lookups are
/// answered. A linked repository the remote refuses the caller is skipped, and its link keeps its
/// pin, following the new branch.
#[tokio::test]
async fn creating_a_branch_skips_a_linked_repository_that_refuses_it() {
    Box::pin(with_execution(async {
        let (instance, _linked, _tempdir, protocol, _remote) = served_committed_instance().await;
        // The create reads the pinned revision for nested links before it asks the linked
        // repository for the branch, so the link pins a revision the instance holds.
        let (revision, _branch) = lore_revision::instance::load_current_anchor_boxed(&instance)
            .await
            .expect("loading the current anchor");
        let linked = state_linking(&instance, revision).await;
        lore_revision::instance::store_staged_anchor(&instance, linked)
            .await
            .expect("staging the link");

        create_feature_branch(instance.clone())
            .await
            .expect("the create skips the refusing linked repository");
        assert_eq!(
            *protocol.revision_connects.lock(),
            [instance.id, linked_repository()],
            "the revision services connected"
        );
        let staged = lore_revision::instance::load_staged_revision(&instance)
            .await
            .expect("loading the staged revision")
            .expect("the link is still staged");
        let pins: Vec<_> = State::deserialize(instance.clone(), staged)
            .await
            .expect("reading the staged state")
            .link_list(instance.clone())
            .await
            .expect("listing the links")
            .into_iter()
            .map(|link| (link.repository, link.signature, link.is_tracking()))
            .collect();
        assert_eq!(pins, [(linked_repository(), revision, true)]);
    }))
    .await;
}

/// A listing reports the mount of a linked repository whose pin the local store holds, and skips
/// the mount after it, whose pin only the remote, which refuses the caller, could serve.
#[tokio::test]
async fn listing_links_reports_the_mounts_read_before_their_repository_refuses() {
    let (listed, events) = recorded(
        LoreGlobalArgs::default(),
        Box::pin(async {
            let (committed, _linked, tempdir) = linked_committed_instance().await;
            let held = in_memory::linked_revision(&committed, linked_repository()).await;
            let (instance, _protocol, _remote) = served_instance(&committed, &tempdir).await;
            stage_mounts(
                &instance,
                &[
                    ("held", linked_repository(), held),
                    ("refused", linked_repository(), Hash::from([9; 32])),
                ],
            )
            .await;

            lore_revision::link::list::list(instance).await.is_ok()
        }),
    )
    .await;

    assert_eq!(
        (listed, listed_paths(&events)),
        (true, vec!["held".to_string()])
    );
}

/// A listing reports the mounts before one whose pin can't be read, and then fails, without
/// reporting a later mount it read alongside.
#[tokio::test]
async fn listing_links_fails_at_the_mount_that_fails_to_read() {
    let (failed, events) = recorded(
        LoreGlobalArgs::default(),
        Box::pin(async {
            let (instance, _tempdir) = committed_repository("", &[]).await;
            let held = in_memory::linked_revision(&instance, linked_repository()).await;
            stage_mounts(
                &instance,
                &[
                    ("a-held", linked_repository(), held),
                    (
                        "b-missing",
                        RepositoryId::from([8; 16]),
                        Hash::from([8; 32]),
                    ),
                    ("c-held", linked_repository(), held),
                ],
            )
            .await;

            lore_revision::link::list::list(instance).await.is_err()
        }),
    )
    .await;

    assert_eq!(
        (failed, listed_paths(&events)),
        (true, vec!["a-held".to_string()])
    );
}

/// A create makes the new branch in each layer, once the instance holds it. A layer the remote
/// refuses the caller fails the create with the refusal.
#[tokio::test]
async fn creating_a_branch_a_layer_refuses_reports_the_refusal() {
    #[derive(Serialize)]
    struct LayerConfig {
        layers: Vec<Layer>,
    }

    Box::pin(with_execution(async {
        let (instance, _linked, _tempdir, protocol, _remote) = served_committed_instance().await;
        let (revision, _branch) = lore_revision::instance::load_current_anchor_boxed(&instance)
            .await
            .expect("loading the current anchor");
        let layer_id = RepositoryId::from([8; 16]);
        lore_revision::util::config::save(
            &LayerConfig {
                layers: vec![Layer {
                    target_path: "layer".to_string(),
                    source_path: String::new(),
                    repository: layer_id,
                    metadata: None,
                    current: revision,
                    staged: Hash::default(),
                }],
            },
            layer::layer_config_path(&instance).expect("layer config path"),
        )
        .await
        .expect("writing the layer set");

        let error = create_feature_branch(instance.clone())
            .await
            .expect_err("the remote refuses the layer");
        assert!(error.is_not_authorized(), "{error:?}");
        let connects = protocol.revision_connects.lock().clone();
        assert!(connects.contains(&layer_id), "{connects:?}");
        branch::load_name_to_id_local(instance, "feature")
            .await
            .expect("the instance holds the branch");
    }))
    .await;
}

/// A push of the branch alone leaves the instance's layers out: it never reaches the layer's
/// repository, which a push of its layers connects to as it plans the layer.
#[tokio::test]
async fn a_push_of_the_branch_alone_leaves_the_layers_out() {
    #[derive(Serialize)]
    struct LayerConfig {
        layers: Vec<Layer>,
    }

    Box::pin(with_execution(async {
        let (instance, _linked, _tempdir, protocol, _remote) = served_committed_instance().await;
        let (revision, current_branch) =
            lore_revision::instance::load_current_anchor_boxed(&instance)
                .await
                .expect("loading the current anchor");
        let layer_id = RepositoryId::from([8; 16]);
        lore_revision::util::config::save(
            &LayerConfig {
                layers: vec![Layer {
                    target_path: "layer".to_string(),
                    source_path: String::new(),
                    repository: layer_id,
                    metadata: None,
                    current: revision,
                    staged: Hash::default(),
                }],
            },
            layer::layer_config_path(&instance).expect("layer config path"),
        )
        .await
        .expect("writing the layer set");
        let planned = |mounts| {
            let instance = instance.clone();
            let protocol = protocol.clone();
            async move {
                let run = PushRun {
                    mounts,
                    ..PushRun::default()
                };
                let _planned =
                    collect_targets(instance, current_branch, revision, &run, None).await;
                protocol.revision_connects.lock().contains(&layer_id)
            }
        };

        let alone = planned(MountPolicy::RequireOnRemote).await;
        let layered = planned(MountPolicy::Push).await;

        assert_eq!((alone, layered), (false, true));
    }))
    .await;
}

/// A forced create of a branch, under an id the instance holds for another branch, looks the new
/// name up to replace the branch it names. A name the instance does not hold is looked up on the
/// remote, whose refusal fails the create rather than reporting the branch as existing.
#[tokio::test]
async fn force_creating_a_branch_the_remote_refuses_reports_the_refusal() {
    Box::pin(with_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        create_feature_branch(repository.clone())
            .await
            .expect("creating the feature branch");
        let feature = branch::load_name_to_id_local(repository.clone(), "feature")
            .await
            .expect("the instance holds the feature branch");
        let refused = reopened(&repository, &tempdir, Err(refusal()));

        let error = create_branch_on_instance(&refused, "renamed", Some(feature), "", true)
            .await
            .expect_err("the remote refuses the lookup of the new name");
        assert!(error.is_not_authorized(), "{error:?}");
    }))
    .await;
}

/// An archive of a branch the instance holds no metadata for reads the metadata on the remote,
/// whose refusal fails the archive rather than reporting the branch as not found.
#[tokio::test]
async fn archiving_a_branch_the_remote_refuses_reports_the_refusal() {
    Box::pin(with_execution(async {
        for (name, repository) in refusing_contexts().await {
            let error = branch::delete(repository, BranchId::from([1; 16]))
                .await
                .expect_err(name);
            assert!(error.is_not_authorized(), "{name}: {error:?}");
        }
    }))
    .await;
}

#[tokio::test]
async fn a_layer_latest_lookup_reports_the_refusal() {
    Box::pin(with_execution(async {
        for (name, repository) in refusing_contexts().await {
            let error = lore_revision::layer::latest_revision(repository, BranchId::from([1; 16]))
                .await
                .expect_err(name);
            assert!(error.is_not_authorized(), "{name}: {error:?}");
        }
    }))
    .await;
}

#[tokio::test]
async fn merging_into_a_branch_reports_the_refusal() {
    Box::pin(with_execution(async {
        let instance = refused_instance().await;
        let error = branch::merge::merge_into(
            instance.repository.clone(),
            &instance.write_token,
            BranchId::from([1; 16]),
            MergeIntoOptions {
                message: String::new(),
                link: None,
                ignore_links: false,
                inherit_metadata: MetadataInherit::default(),
                metadata: Default::default(),
            },
        )
        .await
        .expect_err("the remote refuses the connect");
        assert!(error.is_not_authorized(), "{error:?}");
    }))
    .await;
}

/// The check of `merge into` that this branch holds the target's latest revision reports the
/// remote's refusal of a revision its history walk reads, rather than refusing the target as
/// advanced.
#[tokio::test]
async fn the_history_walk_of_a_merge_into_reports_the_refusal() {
    Box::pin(with_execution(async {
        let instance = refused_instance().await;
        let error = branch::merge::refuse_unmerged_target(
            &instance.repository,
            BranchId::from([1; 16]),
            Hash::from([7; 32]),
            Hash::from([8; 32]),
            Hash::from([9; 32]),
        )
        .await
        .expect_err("the remote refuses the connect");
        assert!(error.is_not_authorized(), "{error:?}");
    }))
    .await;
}

#[tokio::test]
async fn restoring_a_revision_reports_the_refusal() {
    Box::pin(with_execution(async {
        let instance = refused_instance().await;
        let error = lore_revision::revision::restore::restore_boxed(
            instance.repository.clone(),
            &instance.write_token,
            RestoreOptions { message: None },
        )
        .await
        .expect_err("the remote refuses the connect");
        assert!(error.is_not_authorized(), "{error:?}");
    }))
    .await;
}

/// A branch diff asks the remote for the latest revision of each branch the instance holds, so
/// the remote's refusal of the connect, of a service's connect or of the query is the command's
/// failure.
#[tokio::test]
async fn diffing_branches_reports_the_refusal() {
    Box::pin(with_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        create_feature_branch(repository.clone())
            .await
            .expect("creating the feature branch");
        let mut differing = Vec::new();
        for (case, remote) in refusing_remotes(repository.id) {
            let diffed = branch::diff::diff(
                reopened(&repository, &tempdir, remote),
                branch::DEFAULT_DEFAULT_NAME.to_string(),
                "feature".to_string(),
                String::new(),
                false,
            );
            expect_refused(&mut differing, case, diffed.await);
        }
        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// A branch diff and a layer's latest revision lookup take the higher-numbered of a branch's local
/// and remote latest revisions, read from their states. A state the instance does not hold is read
/// from the remote, whose refusal is the failure rather than the local latest.
#[tokio::test]
async fn a_refused_read_of_a_remote_latest_state_fails_the_lookup() {
    Box::pin(with_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        create_feature_branch(repository.clone())
            .await
            .expect("creating the feature branch");
        let (_revision, current_branch) =
            lore_revision::instance::load_current_anchor_boxed(&repository)
                .await
                .expect("loading the current anchor");
        let storage_refused = Connection::detached_revision(
            Vec::new(),
            Err(refusal()),
            repository.id,
            Arc::new(RefusingRevision {
                answer: BranchQueryAnswer::Latest(Hash::from([7; 32])),
                ..RefusingRevision::default()
            }),
        );
        let refused = reopened(&repository, &tempdir, Ok(storage_refused));

        let mut differing = Vec::new();
        let diffed = branch::diff::diff(
            refused.clone(),
            branch::DEFAULT_DEFAULT_NAME.to_string(),
            "feature".to_string(),
            String::new(),
            false,
        );
        expect_refused(&mut differing, "branch diff", diffed.await);
        let latest = lore_revision::layer::latest_revision(refused, current_branch);
        expect_refused(&mut differing, "layer latest", latest.await);
        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// A revision named on the branch the instance is on, by its latest or by a number, is looked up
/// from the remote's latest revision of the branch as well as the local one, and a number from the
/// remote's list of the branch's revisions. The remote's refusal of the connect, of a service's
/// connect, of the query or of the list fails the lookup, rather than leaving it to the local
/// latest.
#[tokio::test]
async fn resolving_a_revision_on_the_current_branch_reports_the_refusal() {
    Box::pin(with_execution(async {
        let (repository, tempdir) = committed_repository("", &[]).await;
        let mut differing = Vec::new();
        for (case, remote) in refusing_remotes(repository.id) {
            let refused = reopened(&repository, &tempdir, remote);
            for specifier in ["@LATEST", "@1"] {
                let resolved = lore_revision::revision::resolve_boxed(
                    refused.clone(),
                    specifier,
                    ResolveSearchLocation::RemoteOrLocal,
                );
                expect_refused(
                    &mut differing,
                    &format!("{case}, {specifier}"),
                    resolved.await,
                );
            }
        }

        let (latest, _branch) = lore_revision::instance::load_current_anchor_boxed(&repository)
            .await
            .expect("loading the current anchor");
        let listing_refused = Connection::detached_revision(
            Vec::new(),
            Ok(()),
            repository.id,
            Arc::new(RefusingRevision {
                answer: BranchQueryAnswer::Latest(latest),
                ..RefusingRevision::default()
            }),
        );
        let resolved = lore_revision::revision::resolve_boxed(
            reopened(&repository, &tempdir, Ok(listing_refused)),
            "@1",
            ResolveSearchLocation::RemoteOrLocal,
        );
        expect_refused(&mut differing, "refused list, @1", resolved.await);

        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// The address an obliterate test stores its payload at and obliterates.
fn obliterated() -> Address {
    Address {
        hash: Hash::from([3; 32]),
        context: Context::from([3; 16]),
    }
}

/// A context over `remote`, for a repository of its own, holding `payload` at [`obliterated`].
async fn context_holding(remote: RemoteState, payload: &Bytes) -> Arc<RepositoryContext> {
    let repository = context_with_remote(RepositoryId::from(uuid::Uuid::now_v7()), remote).await;
    repository
        .immutable_store()
        .put(
            repository.id,
            obliterated(),
            Fragment {
                flags: 0,
                size_payload: payload.len() as u32,
                size_content: payload.len() as u64,
            },
            Some(payload.clone()),
            false,
        )
        .await
        .expect("storing the content to obliterate");
    repository
}

/// An obliterate asks the remote before it changes the local store, so a remote that refuses the
/// connect, the admin service or the obliterate request fails it with the local content kept.
#[tokio::test]
async fn a_refused_obliterate_keeps_the_local_content() {
    Box::pin(with_execution(async {
        let address = obliterated();
        let payload = Bytes::from_static(b"payload");
        for (name, remote) in [
            ("refused connect", RemoteState::Failed(refusal())),
            ("refused admin", RemoteState::Connected(refusing_services())),
            (
                "refused request",
                RemoteState::Connected(failing_admin(refusal())),
            ),
        ] {
            let repository = context_holding(remote, &payload).await;

            let error = lore_revision::file::obliterate::obliterate_address_boxed(
                repository.clone(),
                address,
            )
            .await
            .expect_err(name);
            assert!(error.is_not_authorized(), "{name}: {error:?}");

            let held = repository
                .immutable_store()
                .get(repository.id, address)
                .await
                .unwrap_or_else(|err| panic!("{name}, local: {err:?}"));
            assert_eq!(held.payload.as_ref(), Some(&payload), "{name}");
        }
    }))
    .await;
}

/// A remote that does not hold the address counts it as obliterated, so the obliterate removes the
/// local content.
#[tokio::test]
async fn obliterating_content_the_remote_lacks_removes_the_local_content() {
    Box::pin(with_execution(async {
        let repository = context_holding(
            RemoteState::Connected(failing_admin(ProtocolError::from(NotFound))),
            &Bytes::from_static(b"payload"),
        )
        .await;

        lore_revision::file::obliterate::obliterate_address_boxed(
            repository.clone(),
            obliterated(),
        )
        .await
        .expect("the remote does not hold the address");

        let held = repository
            .immutable_store()
            .get(repository.id, obliterated())
            .await
            .expect_err("the local content is obliterated");
        assert!(held.is_address_not_found(), "{held:?}");
    }))
    .await;
}

/// Records `case` in `differing` unless `result` failed with `NotAuthorized`.
fn expect_refused<T, E: FfiError + std::fmt::Debug>(
    differing: &mut Vec<String>,
    case: &str,
    result: Result<T, E>,
) {
    match result {
        Err(error) if error.ffi_code() == NotAuthorized.ffi_code() => {}
        Err(error) => differing.push(format!("{case}: {error:?}")),
        Ok(_) => differing.push(format!("{case}: succeeded")),
    }
}

/// What [`refused_staged_instance`] drops from the store.
enum Dropped {
    /// The tree the staged state shares with the committed one.
    Tree,
    /// The staged state's link list.
    LinkList,
}

/// [`refused_committed_instance`] staged on the state holding the link, after the store drops
/// `dropped`, so a read of it goes to the remote.
async fn refused_staged_instance(dropped: Dropped) -> (Arc<RepositoryContext>, TempDir) {
    let (refused, linked, tempdir) = refused_committed_instance().await;
    lore_revision::instance::store_staged_anchor(&refused, linked)
        .await
        .expect("staging the link");
    let Ok(state) = State::deserialize(refused.clone(), linked).await else {
        panic!("the staged state is held locally");
    };
    let hash = match dropped {
        Dropped::Tree => state.tree_hash(),
        Dropped::LinkList => {
            let links = state
                .link_list(refused.clone())
                .await
                .expect("the link list is held locally");
            lore_storage::hash::hash_slice(links.as_bytes())
        }
    };
    drop_fragment(&refused, hash).await;
    (refused, tempdir)
}

/// The write token `repository` holds.
pub(crate) fn token_of(repository: &RepositoryContext) -> RepositoryWriteToken {
    repository
        .try_write_token()
        .expect("The repository was opened for writing")
        .share()
}

/// A command naming a revision on a branch the instance does not hold looks the branch up on the
/// remote, whose refusal is the command's failure.
#[tokio::test]
async fn a_revision_named_on_a_refused_branch_fails_the_command() {
    Box::pin(with_execution(async {
        let (refused, _linked, tempdir) = refused_committed_instance().await;
        let token = token_of(&refused);
        let file = tempdir
            .path()
            .join("seed.txt")
            .to_string_lossy()
            .to_string();
        let output = TempDir::new("refusal-write-");
        let named = || Some("feature@1".to_string());
        let diff_options = DiffOptions {
            context_lines: 3,
            ignore_whitespace_eol: false,
            ignore_whitespace_inline: false,
        };
        let mut differing = Vec::new();

        let diffed = diff::diff(
            refused.clone(),
            named(),
            None,
            vec![relative_path("seed.txt")],
            false,
            diff_options,
        );
        expect_refused(&mut differing, "file diff source", diffed.await);
        let diffed = diff::diff(
            refused.clone(),
            None,
            named(),
            vec![relative_path("seed.txt")],
            false,
            diff_options,
        );
        expect_refused(&mut differing, "file diff target", diffed.await);
        let listed = history::history(
            refused.clone(),
            file.clone(),
            HistoryOptions {
                revision: named(),
                branch: None,
                length: 1,
                depth: 0,
            },
        );
        expect_refused(&mut differing, "file history", listed.await);
        let written = write::write_file_boxed(
            refused.clone(),
            Some(&token),
            file.clone(),
            output.child("seed.txt").to_string_lossy().to_string(),
            WriteFileOptions { revision: named() },
        );
        expect_refused(&mut differing, "file write", written.await);
        let described = info::info(
            refused.clone(),
            vec![relative_path("seed.txt")],
            InfoOptions {
                revision: named(),
                local: false,
                filtered: false,
            },
        );
        expect_refused(&mut differing, "file info", described.await);
        let reset = reset::reset(
            refused.clone(),
            &token,
            path_arguments(tempdir.path(), &["seed.txt"]),
            LoreString::from("feature@1"),
            ResetOptions::default(),
        );
        expect_refused(&mut differing, "file reset", reset.await);

        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// A command reading a part of the staged state the instance does not hold, its tree or its link
/// list, reads it from the remote, whose refusal is the command's failure.
#[tokio::test]
async fn a_refused_read_of_the_staged_state_fails_the_command() {
    Box::pin(with_execution(async {
        let mut differing = Vec::new();

        let (refused, tempdir) = refused_staged_instance(Dropped::Tree).await;

        let token = token_of(&refused);
        let output = TempDir::new("refusal-write-");
        let written = write::write_file_boxed(
            refused.clone(),
            Some(&token),
            tempdir
                .path()
                .join("seed.txt")
                .to_string_lossy()
                .to_string(),
            output.child("seed.txt").to_string_lossy().to_string(),
            WriteFileOptions { revision: None },
        );
        expect_refused(&mut differing, "file write", written.await);

        let (refused, tempdir) = refused_staged_instance(Dropped::Tree).await;

        let token = token_of(&refused);
        let obliterated = obliterate::obliterate_file_boxed(
            refused.clone(),
            &token,
            tempdir
                .path()
                .join("seed.txt")
                .to_string_lossy()
                .to_string(),
        );
        expect_refused(&mut differing, "file obliterate", obliterated.await);

        let (refused, tempdir) = refused_staged_instance(Dropped::LinkList).await;

        let token = token_of(&refused);
        let reset = reset::reset(
            refused.clone(),
            &token,
            path_arguments(tempdir.path(), &["seed.txt"]),
            LoreString::from(""),
            ResetOptions::default(),
        );
        expect_refused(&mut differing, "file reset", reset.await);

        let (refused, _tempdir) = refused_staged_instance(Dropped::Tree).await;

        let token = token_of(&refused);
        let committed = commit::commit_boxed(
            refused.clone(),
            &token,
            CommitOptions {
                link: Some("link".to_string()),
                ..CommitOptions::new("Link".to_string())
            },
        );
        expect_refused(&mut differing, "commit --link", committed.await);

        let (refused, tempdir) = refused_staged_instance(Dropped::Tree).await;

        let token = token_of(&refused);
        test_file_write(tempdir.path().join("added.txt").as_path(), b"added");
        let staged = stage::stage(
            refused.clone(),
            &token,
            path_arguments(tempdir.path(), &["added.txt"]),
            StageOptions::default(),
        );
        expect_refused(&mut differing, "stage", staged.await);

        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// `lore file info` finds a path's node in the tree of the current revision. Where the instance
/// does not hold the tree, it reads it from the remote, whose refusal is the command's failure
/// rather than a path the revision lacks.
#[tokio::test]
async fn a_refused_read_of_the_current_tree_fails_file_info() {
    Box::pin(with_execution(async {
        let (refused, _linked, _tempdir) = refused_committed_instance().await;
        let (revision, _branch) = lore_revision::instance::load_current_anchor_boxed(&refused)
            .await
            .expect("loading the current anchor");
        let tree = state_of(&refused, revision).await.tree_hash();
        drop_fragment(&refused, tree).await;

        let error = info::info(
            refused,
            vec![relative_path("seed.txt")],
            InfoOptions {
                revision: None,
                local: false,
                filtered: false,
            },
        )
        .await
        .expect_err("the remote refuses the tree");
        assert!(error.is_not_authorized(), "{error:?}");
    }))
    .await;
}

/// A committed instance holding more files in `dir` than a node block holds, opened again over a
/// remote that refuses the connect, after the store drops the second node block of its revision,
/// so a read of a node there goes to the remote. The instance's directory is removed with the
/// [`TempDir`].
async fn refused_node_block_instance() -> (Arc<RepositoryContext>, TempDir) {
    let files: Vec<String> = (0..BLOCK_NODE_COUNT)
        .map(|index| format!("dir/{index}"))
        .collect();
    let (repository, tempdir) = committed_repository("", &files).await;
    let (revision, _branch) = lore_revision::instance::load_current_anchor_boxed(&repository)
        .await
        .expect("loading the current anchor");
    let (blocks, _file_metadata) = state_of(&repository, revision)
        .await
        .block_address_lists(repository.clone())
        .await
        .expect("the block address lists are held locally");
    drop_fragment(&repository, blocks.as_type_slice::<Hash>()[1]).await;
    (reopened(&repository, &tempdir, Err(refusal())), tempdir)
}

/// A reset of a directory and a filtered `file info` of it walk the nodes below it. A node block
/// the instance does not hold is read from the remote, whose refusal is the command's failure.
#[tokio::test]
async fn a_refused_read_of_a_node_block_below_a_directory_fails_the_command() {
    Box::pin(with_execution(async {
        let mut differing = Vec::new();

        let (refused, tempdir) = refused_node_block_instance().await;
        let token = token_of(&refused);
        let reset = reset::reset(
            refused.clone(),
            &token,
            path_arguments(tempdir.path(), &["dir"]),
            LoreString::from(""),
            ResetOptions::default(),
        );
        expect_refused(&mut differing, "file reset", reset.await);

        let (refused, _tempdir) = refused_node_block_instance().await;
        let described = info::info(
            refused,
            vec![relative_path("dir")],
            InfoOptions {
                revision: None,
                local: false,
                filtered: true,
            },
        );
        expect_refused(&mut differing, "file info --filtered", described.await);

        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// What a reset to where `file.txt` was last merged finds the instance lacks, so it reads that
/// from the remote.
#[derive(Debug, Clone, Copy)]
enum LastMergedGap {
    /// The state of the revision the file changed in before its latest change.
    EarlierState,
    /// The tree of that revision, whose state the instance holds.
    EarlierTree,
    /// The merged-in parent of the revision the reset starts from, which is a merge.
    MergedInParent,
    /// The metadata of that merged-in parent, here the branch point, whose state the instance
    /// holds.
    MergedInParentMetadata,
    /// The state of the last revision holding the file, which the current revision removed.
    StateBeforeRemoval,
    /// The tree of that revision, whose state the instance holds.
    TreeBeforeRemoval,
    /// The tree of the current revision.
    CurrentTree,
}

/// A committed instance on the branch `feature`, created from the default branch, which changed
/// `file.txt` twice and then, where `removed` says, removed it. Answers the instance, its
/// directory, and the revisions of those commits in order.
async fn last_merged_instance(removed: bool) -> (Arc<RepositoryContext>, TempDir, Vec<Hash>) {
    let (repository, tempdir) = committed_repository("", &["file.txt".to_string()]).await;
    create_feature_branch(repository.clone())
        .await
        .expect("creating the feature branch");
    let feature = branch::load_name_to_id(repository.clone(), "feature")
        .await
        .expect("the feature branch is held locally");
    lore_revision::instance::store_current_anchor_branch(&repository, feature)
        .await
        .expect("moving the instance to the feature branch");
    let file = tempdir.path().join("file.txt");
    let mut commits = Vec::new();
    for content in ["second", "third"] {
        test_file_write(file.as_path(), content.as_bytes());
        commits.push(commit_file(&repository, &tempdir).await);
    }
    if removed {
        #[allow(clippy::disallowed_methods)] // A test fixture in its own temporary directory.
        std::fs::remove_file(&file).expect("removing the file");
        commits.push(commit_file(&repository, &tempdir).await);
    }
    (repository, tempdir, commits)
}

/// Stages and commits `file.txt` of `repository`, rooted at `tempdir`, answering the revision.
async fn commit_file(repository: &Arc<RepositoryContext>, tempdir: &TempDir) -> Hash {
    stage_paths(repository, tempdir.path(), &["file.txt"], true, false).await;
    commit::commit_boxed(
        repository.clone(),
        &token_of(repository),
        CommitOptions::new("Change".to_string()),
    )
    .await
    .expect("committing the change")
}

/// The state of `revision`, which `repository` holds.
async fn state_of(repository: &Arc<RepositoryContext>, revision: Hash) -> Arc<State> {
    State::deserialize(repository.clone(), revision)
        .await
        .expect("the state is held locally")
}

/// Makes `repository`'s current revision a merge of `merged_in` into the state of `revision`.
async fn start_from_merge(repository: &Arc<RepositoryContext>, revision: Hash, merged_in: Hash) {
    let state = state_of(repository, revision).await;
    state.set_parent_other(merged_in);
    state.mark_dirty();
    let merge = state
        .serialize(repository.clone(), &token_of(repository))
        .await
        .expect("storing the merge");
    lore_revision::instance::store_current_anchor(repository, merge)
        .await
        .expect("moving the instance to the merge");
}

/// A reset to where a file was last merged from a branch reads the revisions the file was in,
/// back to the branch point, and the merged-in parent of each merge on the way. A read of one the
/// instance does not hold goes to the remote, whose refusal is the command's failure, and the
/// working tree keeps the file as it was.
#[tokio::test]
async fn a_refused_read_of_a_revision_a_last_merged_reset_walks_fails_the_command() {
    Box::pin(with_execution(async {
        let mut differing = Vec::new();
        for gap in [
            LastMergedGap::EarlierState,
            LastMergedGap::EarlierTree,
            LastMergedGap::MergedInParent,
            LastMergedGap::MergedInParentMetadata,
            LastMergedGap::StateBeforeRemoval,
            LastMergedGap::TreeBeforeRemoval,
            LastMergedGap::CurrentTree,
        ] {
            let removed = matches!(
                gap,
                LastMergedGap::StateBeforeRemoval | LastMergedGap::TreeBeforeRemoval
            );
            let (repository, tempdir, commits) = last_merged_instance(removed).await;
            match gap {
                LastMergedGap::EarlierState => drop_fragment(&repository, commits[0]).await,
                LastMergedGap::EarlierTree => {
                    let tree = state_of(&repository, commits[0]).await.tree_hash();
                    drop_fragment(&repository, tree).await;
                }
                LastMergedGap::MergedInParent => {
                    start_from_merge(&repository, commits[1], Hash::from([7; 32])).await;
                }
                LastMergedGap::MergedInParentMetadata => {
                    let branch_point = state_of(&repository, commits[0]).await.parent_self();
                    let metadata = state_of(&repository, branch_point).await.metadata_hash();
                    start_from_merge(&repository, commits[1], branch_point).await;
                    drop_fragment(&repository, metadata).await;
                }
                LastMergedGap::StateBeforeRemoval => drop_fragment(&repository, commits[1]).await,
                LastMergedGap::TreeBeforeRemoval | LastMergedGap::CurrentTree => {
                    let tree = state_of(&repository, commits[1]).await.tree_hash();
                    drop_fragment(&repository, tree).await;
                }
            }
            let file = tempdir.path().join("file.txt");
            let before = std::fs::read(&file).ok();

            let reset = reset::reset_to_last_merged(
                reopened(&repository, &tempdir, Err(refusal())),
                path_arguments(tempdir.path(), &["file.txt"]),
                LoreString::from(branch::DEFAULT_DEFAULT_NAME),
                ResetMergeSide::default(),
                ResetOptions::default(),
            )
            .await;

            expect_refused(&mut differing, &format!("{gap:?}"), reset);
            if std::fs::read(&file).ok() != before {
                differing.push(format!("{gap:?}: the reset changed the file"));
            }
        }
        assert!(differing.is_empty(), "{differing:#?}");
    }))
    .await;
}

/// A link cycle check skips a linked repository that refuses the caller.
#[tokio::test]
async fn a_link_cycle_check_skips_a_repository_refusing_the_caller() {
    with_execution(async {
        let link = context_with_remote(
            RepositoryId::from(uuid::Uuid::now_v7()),
            RemoteState::Failed(refusal()),
        )
        .await;
        let state = State::new();
        state
            .link_add(
                link.clone(),
                linked_repository(),
                BranchId::default(),
                Hash::from([5; 32]),
                1,
                LinkFlags::NoFlags,
            )
            .await
            .expect("adding a link");
        let refused = refuse_link_cycle(&link, &state, &[linked_repository()], "mount")
            .await
            .expect_err("a holder linked directly is refused");
        assert!(refused.is_invalid_arguments(), "{refused}");
        refuse_link_cycle(&link, &state, &[], "mount")
            .await
            .expect("the refusing repository is skipped");
    })
    .await;
}

/// `revision info` in another repository fails as refused when the remote refuses the connect or
/// the connect of its services, whether it reads the repository's default branch or not.
///
/// The services are refused over a [`connected`] remote, which hands the other repository's
/// context the connection it holds, as a remote does for a link.
#[tokio::test]
async fn revision_info_in_another_repository_over_a_refusing_remote_is_refused() {
    Box::pin(with_execution(async {
        let other = RepositoryId::from(uuid::Uuid::now_v7());
        let instance_id = RepositoryId::from(uuid::Uuid::now_v7());
        let cached = connected(Arc::new(RefusingProtocol::default()), instance_id).await;
        for (name, remote) in [
            ("refused connect", RemoteState::Failed(refusal())),
            ("refused service", RemoteState::Connected(cached.0.clone())),
        ] {
            let instance = context_with_remote(instance_id, remote).await;
            for signature in [None, Some(Hash::from([3; 32]).to_string())] {
                let error = lore_revision::revision::info::info_boxed(
                    instance.clone(),
                    lore_revision::revision::info::InfoOptions {
                        signature: signature.clone(),
                        delta: false,
                        metadata: false,
                        repository: Some(other),
                    },
                )
                .await
                .expect_err(name);
                assert!(
                    error.is_not_authorized(),
                    "{name}, {signature:?}: {error:?}"
                );
            }
        }
    }))
    .await;
}

/// A whole hash the local store holds reads in another repository without waiting for the remote,
/// as it does in the instance's own repository: here the remote's connect never completes.
#[tokio::test]
async fn revision_info_reads_a_local_hash_in_another_repository_without_connecting() {
    Box::pin(with_execution(async {
        let hanging = lore_revision::protocol::lazy_shared_connect(std::future::pending());
        let instance = context_with_remote(
            RepositoryId::from(uuid::Uuid::now_v7()),
            RemoteState::Pending(hanging),
        )
        .await;
        let other = RepositoryId::from(uuid::Uuid::now_v7());
        let stored = instance.to_mounted_context_on_first_use(other, MountKind::Link);
        let line = crate::branch::write_line(&stored, Hash::default(), 1, 1).await;

        tokio::time::timeout(
            Duration::from_secs(10),
            lore_revision::revision::info::info_boxed(
                instance,
                lore_revision::revision::info::InfoOptions {
                    signature: Some(line[0].to_string()),
                    delta: false,
                    metadata: false,
                    repository: Some(other),
                },
            ),
        )
        .await
        .expect("the read doesn't wait for the remote")
        .expect("the local store holds the revision");
    }))
    .await;
}
