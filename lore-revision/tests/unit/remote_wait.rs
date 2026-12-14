// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A cancel of a call waiting for a connection to the remote: at the wait for a connection's
//! revision service, at the wait for a connect the connection cache holds no connection for, and
//! at each lookup that lets the cancel through in place of the remote's answer.

use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthorized;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::errors::absent_unless_refused;
use lore_revision::find;
use lore_revision::find::FindError;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lore::RepositoryId;
use lore_revision::protocol::connect_unless_cancelled;
use lore_revision::repository;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryAccess;
use lore_revision::repository::RepositoryConfig;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryError;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::revision;
use lore_revision::state::StateError;
use lore_revision::test_util::context_with_state;
use lore_transport::Connection;
use lore_transport::ProtocolError;
use lore_transport::Revision;
use lore_transport::SuppliedCredentials;
use lore_transport::auth::AuthEndpoint;
use lore_transport::auth::AuthMode;
use lore_transport::connection::cached_connection;
use lore_transport::quic::client::CongestionAlgorithm;
use lore_transport::traits::Admin;
use lore_transport::traits::Environment;
use lore_transport::traits::Lock;
use lore_transport::traits::Protocol;
use lore_transport::traits::Repository;
use lore_transport::traits::Storage;
use tokio::sync::Semaphore;

use crate::helper::setup_test_execution;
use crate::refusal::CachedConnection;
use crate::refusal::RefusingRevision;
use crate::refusal::Unauthenticated;
use crate::refusal::connected;
use crate::repository::repository_lock_tests::cancelled_at_its_first_wait;
use crate::repository::repository_lock_tests::cancelled_at_its_first_wait_with;

/// What a [`HeldProtocol`] holds until its permit is released.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    /// The answer to the environment request, which every connect makes first.
    Environment,
    /// The connect of the revision service.
    Revision,
}

/// A remote that holds one step of a connect until `release` has a permit, answers its revision
/// service with a service that holds no branch, and fails the connect of every other service as
/// disconnected. It counts the environment requests it answers.
struct HeldProtocol {
    held: Held,
    release: Arc<Semaphore>,
    environments: AtomicUsize,
}

impl HeldProtocol {
    fn holding(held: Held) -> Self {
        Self {
            held,
            release: Arc::new(Semaphore::new(0)),
            environments: AtomicUsize::new(0),
        }
    }

    /// Waits for the release where the protocol holds `step`.
    async fn hold(&self, step: Held) {
        if self.held == step {
            let _released = self
                .release
                .acquire()
                .await
                .expect("the release stays open");
        }
    }

    /// Lets every held step go on.
    fn release(&self) {
        self.release.add_permits(Semaphore::MAX_PERMITS);
    }
}

#[async_trait]
impl Protocol for HeldProtocol {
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
        Err(ProtocolError::from(Disconnected))
    }

    async fn revision(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: RepositoryId,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Revision>, ProtocolError> {
        self.hold(Held::Revision).await;
        Ok(Arc::new(RefusingRevision::holding_none()))
    }

    async fn repository(
        &self,
        _: Weak<Connection>,
        _: &str,
        _: &AuthEndpoint,
        _: &str,
        _: &Arc<SuppliedCredentials>,
    ) -> Result<Arc<dyn Repository>, ProtocolError> {
        Err(ProtocolError::from(Disconnected))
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
        Err(ProtocolError::from(Disconnected))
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
        Err(ProtocolError::from(Disconnected))
    }

    async fn environment(
        &self,
        _: Weak<Connection>,
        _: &str,
    ) -> Result<Arc<dyn Environment>, ProtocolError> {
        self.environments.fetch_add(1, Ordering::SeqCst);
        self.hold(Held::Environment).await;
        Ok(Arc::new(Unauthenticated))
    }
}

/// Whether `sites`, where a sweep counted a check or wait, is one wait in a file ending in `file`.
pub(crate) fn one_wait_in(sites: &[&'static std::panic::Location<'static>], file: &str) -> bool {
    matches!(sites, [site] if site.file().ends_with(file))
}

/// The connection the connection cache holds for an unauthenticated connect to `remote_url`, once
/// it holds one, waited for up to ten seconds, which is taken out of the cache when dropped.
async fn cached_within_ten_seconds(remote_url: &str) -> CachedConnection {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(cached) = cached_connection(remote_url, "", "", "", AuthMode::Auto) {
                return CachedConnection(cached);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the connect caches its connection")
}

/// **A cancel stops a caller waiting for the revision service to connect**, a caller with no
/// cancel waiting for it is unaffected, and a later caller takes the service.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_stops_a_caller_waiting_for_the_revision_service() {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let protocol = Arc::new(HeldProtocol::holding(Held::Revision));
    let CachedConnection(connection) = &connected(protocol.clone(), repository).await;
    let mut waiting = std::pin::pin!(connection.revision(repository));
    assert!(futures::poll!(waiting.as_mut()).is_pending());

    let (answer, sites) =
        cancelled_at_its_first_wait(connection.revision_unless_cancelled(repository)).await;
    assert!(
        matches!(answer, Err(ProtocolError::Cancelled(_))),
        "{:?}",
        answer.err()
    );
    assert!(one_wait_in(&sites, "connection.rs"), "{sites:?}");

    protocol.release();
    let waited = waiting
        .await
        .expect("the caller with no cancel takes the service");
    let later = connection
        .revision_unless_cancelled(repository)
        .await
        .expect("a later caller takes the service");
    assert!(Arc::ptr_eq(&waited, &later));
}

/// **A cancel stops an open waiting for a connect the connection cache holds none for**, the
/// connect runs to its end and caches its connection, and a later open takes that connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_stops_an_open_waiting_for_a_connect() {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let protocol = Arc::new(HeldProtocol::holding(Held::Environment));
    let scheme = format!("held-{}", uuid::Uuid::now_v7().simple());
    lore_transport::connection::add(&scheme, protocol.clone()).expect("registering the scheme");
    let remote_url = format!("{scheme}://remote.invalid");

    let (answer, sites) =
        cancelled_at_its_first_wait(connect_unless_cancelled(&remote_url, "", repository)).await;
    assert!(
        matches!(answer, Err(ProtocolError::Cancelled(_))),
        "{:?}",
        answer.err()
    );
    assert!(one_wait_in(&sites, "protocol.rs"), "{sites:?}");

    protocol.release();
    let cached = cached_within_ten_seconds(&remote_url).await;
    let later = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            connect_unless_cancelled(&remote_url, "", repository),
        )
        .await
        .expect("a later open connects");
    assert!(Arc::ptr_eq(&later, &cached.0));
    assert_eq!(protocol.environments.load(Ordering::SeqCst), 1);
}

/// **A lookup that takes a failure of the remote as no answer lets a cancel through**, and a
/// refusal, and takes any other failure as no answer.
#[test]
fn a_lookup_lets_a_cancel_through() {
    let answer = |error: ProtocolError| absent_unless_refused::<(), _, StateError>(Err(error), "");
    assert!(matches!(
        answer(ProtocolError::from(Cancelled)),
        Err(StateError::Cancelled(_))
    ));
    assert!(matches!(
        answer(ProtocolError::from(NotAuthorized)),
        Err(StateError::NotAuthorized(_))
    ));
    assert!(matches!(
        answer(ProtocolError::from(Disconnected)),
        Ok(None)
    ));
}

/// A context whose connect never ends, on in-memory stores that hold nothing.
async fn waiting_for_its_connect() -> Arc<RepositoryContext> {
    context_with_state(RemoteState::Pending(futures::FutureExt::shared(
        futures::FutureExt::boxed(std::future::pending()),
    )))
    .await
}

/// A branch no store holds.
fn unknown_branch() -> BranchId {
    BranchId::from(uuid::Uuid::now_v7())
}

/// **A cancel stops a read of a branch's latest** that the local store lacks, while it waits for the
/// connect to look the branch up on the remote.
#[tokio::test]
async fn a_cancel_stops_a_read_of_a_branch_latest_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) =
        cancelled_at_its_first_wait(branch::load_latest(repository, unknown_branch())).await;
    assert!(
        matches!(answer, Err(BranchError::Cancelled(_))),
        "{answer:?}"
    );
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
}

/// **A cancel stops a read of a branch's metadata** that the local store lacks, while it waits for
/// the connect to look the branch up on the remote.
#[tokio::test]
async fn a_cancel_stops_a_read_of_a_branch_metadata_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) =
        cancelled_at_its_first_wait(branch::metadata(repository, unknown_branch())).await;
    assert!(
        matches!(answer, Err(BranchError::Cancelled(_))),
        "{:?}",
        answer.err()
    );
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
}

/// **A cancel stops a read of the repository's metadata** that the local store lacks, and of its
/// default branch, while they wait for the connect to ask the remote.
#[tokio::test]
async fn a_cancel_stops_a_read_of_the_repository_metadata_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) =
        cancelled_at_its_first_wait(repository::metadata_hash(repository.clone())).await;
    assert!(
        matches!(answer, Err(RepositoryError::Cancelled(_))),
        "{answer:?}"
    );
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");

    let (answer, sites) =
        cancelled_at_its_first_wait(repository::default_branch(&repository)).await;
    assert!(
        matches!(answer, Err(RepositoryError::Cancelled(_))),
        "{answer:?}"
    );
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
}

/// **A cancel stops a walk from a branch's latest** while it waits for the connect to read the
/// remote latest it starts from.
#[tokio::test]
async fn a_cancel_stops_a_walk_from_the_latest_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) = cancelled_at_its_first_wait(find::find_revision(
        repository,
        unknown_branch(),
        Hash::default(),
        false,
        None,
        |_, _| find::FindMatchResult::Match,
    ))
    .await;
    assert!(matches!(answer, Err(FindError::Cancelled(_))), "{answer:?}");
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
}

/// **A lookup of a branch on the remote passes a cancel on**, and a refusal, and takes any other
/// failure to connect as a branch the remote doesn't hold.
#[test]
fn a_lookup_of_a_branch_on_the_remote_passes_a_cancel_on() {
    let failure = |error| branch::remote_lookup_failure(error, "main");
    assert!(matches!(
        failure(ProtocolError::from(Cancelled)),
        BranchError::Cancelled(_)
    ));
    assert!(matches!(
        failure(ProtocolError::from(NotAuthorized)),
        BranchError::NotAuthorized(_)
    ));
    assert!(matches!(
        failure(ProtocolError::from(Disconnected)),
        BranchError::BranchNotFound(_)
    ));
}

/// **A cancel stops an open of an instance with no identity** while it waits for the connect that
/// resolves the identity, and the open goes on once that connect has cached its connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_stops_an_open_waiting_to_resolve_its_identity() {
    let protocol = Arc::new(HeldProtocol::holding(Held::Environment));
    let scheme = format!("held-{}", uuid::Uuid::now_v7().simple());
    lore_transport::connection::add(&scheme, protocol.clone()).expect("registering the scheme");
    let remote_url = format!("{scheme}://remote.invalid");
    let root = lore_base::test_util::TempDir::new("lore-open-cancel-identity-");
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let token = RepositoryWriteToken::acquire(root.path()).await;
            repository::create_local(
                root.path(),
                &token,
                RepositoryId::from(uuid::Uuid::now_v7()),
                BranchId::from(uuid::Uuid::now_v7()),
                branch::DEFAULT_DEFAULT_NAME.to_string(),
                RepositoryConfig {
                    remote_url: Some(remote_url.clone()),
                    ..RepositoryConfig::default()
                },
                false,
            )
            .await
            .expect("creates the instance");
        })
        .await;

    let (opened, sites) = cancelled_at_its_first_wait(repository::load_and_connect(
        root.path(),
        RepositoryAccess::ReadOnly,
    ))
    .await;
    assert!(
        matches!(opened, Err(RepositoryError::Cancelled(_))),
        "{:?}",
        opened.err()
    );
    assert!(one_wait_in(&sites, "protocol.rs"), "{sites:?}");

    protocol.release();
    let _cached = cached_within_ten_seconds(&remote_url).await;
    let opened = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            repository::load_and_connect(root.path(), RepositoryAccess::ReadOnly),
        )
        .await;
    assert!(opened.is_ok(), "{:?}", opened.err());
    assert_eq!(protocol.environments.load(Ordering::SeqCst), 1);
}

/// The globals of a call that reads the local store alone.
fn local_only() -> LoreGlobalArgs {
    LoreGlobalArgs {
        local: 1,
        ..LoreGlobalArgs::default()
    }
}

/// **A cancel stops a walk from a branch's local latest** that the local store lacks, while it
/// waits for the connect to look the branch up on the remote.
#[tokio::test]
async fn a_cancel_stops_a_walk_from_the_local_latest_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) = cancelled_at_its_first_wait_with(
        local_only(),
        find::find_revision(
            repository,
            unknown_branch(),
            Hash::default(),
            false,
            None,
            |_, _| find::FindMatchResult::Match,
        ),
    )
    .await;
    assert!(matches!(answer, Err(FindError::Cancelled(_))), "{answer:?}");
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
}

/// **A cancel stops a resolution of a branch's local latest** that the local store lacks, while it
/// waits for the connect to look the branch up on the remote.
#[tokio::test]
async fn a_cancel_stops_a_resolution_of_the_local_latest_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) = cancelled_at_its_first_wait(revision::resolve_revision(
        repository,
        "@latest",
        revision::ImpliedBranch::Given(unknown_branch()),
        revision::ResolveSearchLocation::Local,
    ))
    .await;
    assert!(
        matches!(answer, Err(StateError::Cancelled(_))),
        "{:?}",
        answer.err()
    );
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
}

/// A context on in-memory stores that hold nothing, connected over `protocol` for `repository`,
/// with the connection the connection cache holds for it.
async fn connected_over(
    protocol: Arc<HeldProtocol>,
    repository: RepositoryId,
) -> (Arc<RepositoryContext>, CachedConnection) {
    let cached = connected(protocol, repository).await;
    let context = context_with_state(RemoteState::Connected(cached.0.clone())).await;
    (context, cached)
}

/// **A cancel stops a read of a branch's latest** that the local store lacks, while it waits for the
/// revision service of an established connection to look the branch up on the remote.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_stops_a_read_of_a_branch_latest_waiting_for_the_revision_service() {
    let protocol = Arc::new(HeldProtocol::holding(Held::Revision));
    let (repository, _cached) =
        connected_over(protocol.clone(), RepositoryId::from(uuid::Uuid::now_v7())).await;
    let (answer, sites) =
        cancelled_at_its_first_wait(branch::load_latest(repository, unknown_branch())).await;
    assert!(
        matches!(answer, Err(BranchError::Cancelled(_))),
        "{answer:?}"
    );
    assert!(one_wait_in(&sites, "connection.rs"), "{sites:?}");
    protocol.release();
}

/// **A cancel stops a walk from a branch's latest** while it waits for the revision service of an
/// established connection to read the remote latest it starts from.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancel_stops_a_walk_from_the_latest_waiting_for_the_revision_service() {
    let protocol = Arc::new(HeldProtocol::holding(Held::Revision));
    let (repository, _cached) =
        connected_over(protocol.clone(), RepositoryId::from(uuid::Uuid::now_v7())).await;
    let (answer, sites) = cancelled_at_its_first_wait(find::find_revision(
        repository,
        unknown_branch(),
        Hash::default(),
        false,
        None,
        |_, _| find::FindMatchResult::Match,
    ))
    .await;
    assert!(matches!(answer, Err(FindError::Cancelled(_))), "{answer:?}");
    assert!(one_wait_in(&sites, "connection.rs"), "{sites:?}");
    protocol.release();
}
