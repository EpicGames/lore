// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A cancel of a call waiting for a connection to the remote: at the wait for a connection's
//! revision service, at the wait for a connect the connection cache holds no connection for, and
//! at each lookup that lets the cancel through in place of the remote's answer, a request to the
//! remote that a cancel of the call ends included.

use std::sync::Arc;
use std::time::Duration;

use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthorized;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_revision::branch;
use lore_revision::branch::BranchError;
use lore_revision::branch::merge::MergeScope;
use lore_revision::branch::merge::MergeStartOptions;
use lore_revision::errors::absent_unless_refused;
use lore_revision::find;
use lore_revision::find::FindError;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lock::causal_client::moves::check_source_scope;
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
use lore_transport::auth::AuthMode;
use lore_transport::connection::cached_connection;
use lore_transport::test_util::ScopeAnswer;
use lore_transport::test_util::ScopeService;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::held_protocol::register_scheme;
use lore_transport::test_util::revision_server::Reply;
use lore_transport::test_util::revision_server::ScriptedRevisionServer;
use tokio::sync::Semaphore;

use crate::helper::TempDir;
use crate::helper::cancellable_test_execution;
use crate::helper::committed_repository;
use crate::helper::setup_test_execution;
use crate::refusal::BranchQueryAnswer;
use crate::refusal::CachedConnection;
use crate::refusal::ListingAnswer;
use crate::refusal::RefusingProtocol;
use crate::refusal::RefusingRevision;
use crate::refusal::connected;
use crate::refusal::context_with_remote;
use crate::refusal::reopened_over;
use crate::refusal::token_of;
use crate::repository::repository_lock_tests::cancelled_at_its_first_wait;
use crate::repository::repository_lock_tests::cancelled_at_its_first_wait_with;

/// A revision service that holds no branch.
fn holding_no_branch() -> Arc<dyn Revision> {
    Arc::new(RefusingRevision::holding_none())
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
    let protocol = Arc::new(HeldProtocol::holding_revision(holding_no_branch));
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
    let protocol =
        Arc::new(HeldProtocol::holding_environment().serving_revision(holding_no_branch));
    let scheme = register_scheme(protocol.clone());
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
    assert_eq!(protocol.environment_requests(), 1);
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

/// A remote whose connect never ends.
fn never_connecting() -> RemoteState {
    RemoteState::Pending(futures::FutureExt::shared(futures::FutureExt::boxed(
        std::future::pending(),
    )))
}

/// A context whose connect never ends, on in-memory stores that hold nothing.
async fn waiting_for_its_connect() -> Arc<RepositoryContext> {
    context_with_state(never_connecting()).await
}

/// A committed instance opened again over a remote whose connect never ends, beside the
/// directory that holds it.
async fn instance_waiting_for_its_connect() -> (Arc<RepositoryContext>, TempDir) {
    let (repository, tempdir) = LORE_CONTEXT
        .scope(setup_test_execution(), committed_repository("", &[]))
        .await;
    (
        reopened_over(&repository, tempdir.path(), never_connecting()),
        tempdir,
    )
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

/// **A cancel stops a merge's read of the latest of the branch it merges** that the local store
/// lacks, while it waits for the connect to look the branch up on the remote, and the merge reads
/// nothing more.
#[tokio::test]
async fn a_cancel_stops_a_merges_read_of_its_source_latest_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) = cancelled_at_its_first_wait(branch::merge::resolve_merge_source(
        &repository,
        unknown_branch(),
        unknown_branch(),
        Hash::default(),
    ))
    .await;
    assert!(answer.is_err_and(|err| err.is_cancelled()));
    assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
}

/// **A cancel stops a merge start's read of the latest of the branch it merges** that the local
/// store lacks, while it waits for the connect, in each scope that reads it there, and the merge
/// reads nothing more.
#[tokio::test]
async fn a_cancel_stops_a_merge_start_reading_its_source_latest_waiting_for_the_connect() {
    for scope in [MergeScope::MainOnly, MergeScope::All] {
        let (repository, _tempdir) = instance_waiting_for_its_connect().await;
        let token = token_of(&repository);
        let (answer, sites) = cancelled_at_its_first_wait(Box::pin(branch::merge::merge_start(
            repository,
            &token,
            unknown_branch(),
            MergeStartOptions {
                message: String::new(),
                link_messages: std::collections::HashMap::new(),
                no_commit: true,
                scope,
                inherit_metadata: Default::default(),
                metadata: Default::default(),
            },
        )))
        .await;
        assert!(
            answer.as_ref().is_err_and(|err| err.is_cancelled()),
            "{answer:?}"
        );
        assert!(one_wait_in(&sites, "repository.rs"), "{sites:?}");
    }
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

/// **A cancel stops the comparison of the scopes of a move of locks** while it waits for the connect
/// to ask the remote for the metadata of the branch the locks come from.
#[tokio::test]
async fn a_cancel_stops_the_scope_check_of_a_move_waiting_for_the_connect() {
    let repository = waiting_for_its_connect().await;
    let (answer, sites) = cancelled_at_its_first_wait(check_source_scope(
        &repository,
        unknown_branch(),
        unknown_branch(),
    ))
    .await;
    assert!(
        answer.as_ref().is_err_and(|err| err.is_cancelled()),
        "{answer:?}"
    );
    assert!(one_wait_in(&sites, "moves.rs"), "{sites:?}");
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
        0,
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
    let failure = |error| branch::remote_lookup_failure(error, "main", "looking up");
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
    let protocol =
        Arc::new(HeldProtocol::holding_environment().serving_revision(holding_no_branch));
    let scheme = register_scheme(protocol.clone());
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
    assert_eq!(protocol.environment_requests(), 1);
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
            0,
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
    let protocol = Arc::new(HeldProtocol::holding_revision(holding_no_branch));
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
    let protocol = Arc::new(HeldProtocol::holding_revision(holding_no_branch));
    let (repository, _cached) =
        connected_over(protocol.clone(), RepositoryId::from(uuid::Uuid::now_v7())).await;
    let (answer, sites) = cancelled_at_its_first_wait(find::find_revision(
        repository,
        unknown_branch(),
        Hash::default(),
        0,
        false,
        None,
        |_, _| find::FindMatchResult::Match,
    ))
    .await;
    assert!(matches!(answer, Err(FindError::Cancelled(_))), "{answer:?}");
    assert!(one_wait_in(&sites, "connection.rs"), "{sites:?}");
    protocol.release();
}

/// A context on in-memory stores that hold nothing but what a test writes, for a repository of its
/// own, whose remote answers with `revision`.
async fn answered_by(revision: Arc<dyn Revision>) -> Arc<RepositoryContext> {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    context_with_remote(
        repository,
        RemoteState::Connected(Connection::detached_revision(
            Vec::new(),
            Ok(()),
            repository,
            revision,
        )),
    )
    .await
}

/// **A query of a branch's remote latest that a cancel of the call ends fails as cancelled**, not
/// as a branch the remote doesn't hold.
#[tokio::test]
async fn a_remote_latest_query_a_cancel_ends_fails_as_cancelled() {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    let remote = Connection::detached_revision(
        Vec::new(),
        Ok(()),
        repository,
        Arc::new(RefusingRevision::answering(BranchQueryAnswer::Cancelled)),
    );
    let answer = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            branch::load_remote_latest(remote, repository, unknown_branch()),
        )
        .await;
    assert!(
        matches!(answer, Err(BranchError::Cancelled(_))),
        "{answer:?}"
    );
}

/// **A branch query that a cancel of the call ends fails as cancelled**, not as an internal error.
#[test]
fn a_branch_query_a_cancel_ends_fails_as_cancelled() {
    let answer = branch::queried_status(Err(ProtocolError::from(Cancelled)), "main");
    assert!(
        matches!(answer, Err(BranchError::Cancelled(_))),
        "{answer:?}"
    );
}

/// **A read of the repository's metadata that the local store lacks fails as cancelled where a
/// cancel of the call ends the remote's query**, not as the local miss.
#[tokio::test]
async fn a_read_of_the_repository_metadata_a_cancel_ends_fails_as_cancelled() {
    let protocol = RefusingProtocol::serving_repository(ScopeService::querying(
        ScopeAnswer::Scopes(Vec::new()),
        ProtocolError::from(Cancelled),
    ));
    let id = RepositoryId::from(uuid::Uuid::now_v7());
    let remote = connected(Arc::new(protocol), id).await;
    let repository = context_with_remote(id, RemoteState::Connected(remote.0.clone())).await;
    let answer = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            repository::metadata_hash(repository),
        )
        .await;
    assert!(
        matches!(answer, Err(RepositoryError::Cancelled(_))),
        "{answer:?}"
    );
}

/// **A load of history whose listing the remote answers as cancelled fails as cancelled**, not as
/// the history the local store holds.
#[tokio::test]
async fn a_load_of_history_the_remote_answers_as_cancelled_fails_as_cancelled() {
    let repository = answered_by(Arc::new(RefusingRevision::listing(
        ListingAnswer::Cancelled,
    )))
    .await;
    let answer = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            find::batch_load_history(repository, Hash::from([5; 32])),
        )
        .await;
    assert!(matches!(answer, Err(FindError::Cancelled(_))), "{answer:?}");
}

/// **A walk past a revision the local store lacks fails as cancelled where a cancel of the call
/// ends the remote's listing of it**, before it reads the revision.
#[tokio::test]
async fn a_walk_whose_listing_a_cancel_ends_fails_as_cancelled() {
    let call = lore_revision::runtime::Cancellation::new();
    let repository = answered_by(Arc::new(RefusingRevision::listing(
        ListingAnswer::CancellingTheCall(call.clone()),
    )))
    .await;
    let answer = LORE_CONTEXT
        .scope(
            cancellable_test_execution(call),
            find::find_revision(
                repository,
                unknown_branch(),
                Hash::from([5; 32]),
                0,
                false,
                None,
                |_, _| find::FindMatchResult::Match,
            ),
        )
        .await;
    assert!(matches!(answer, Err(FindError::Cancelled(_))), "{answer:?}");
}

/// **A walk for deleted paths whose listing a cancel of the call ends fails as cancelled**, before
/// it reads the revision the local store lacks.
#[tokio::test]
async fn a_deleted_path_walk_whose_listing_a_cancel_ends_fails_as_cancelled() {
    use lore_revision::revision::deletions::LineWalks;
    use lore_revision::revision::deletions::walk_line;
    use lore_revision::state::State;

    let call = lore_revision::runtime::Cancellation::new();
    let repository = answered_by(Arc::new(RefusingRevision::listing(
        ListingAnswer::CancellingTheCall(call.clone()),
    )))
    .await;
    let answer = LORE_CONTEXT
        .scope(cancellable_test_execution(call), async {
            let line = crate::branch::write_line(&repository, Hash::from([5; 32]), 2, 1).await;
            let start = State::deserialize(repository.clone(), line[0])
                .await
                .expect("reading the walk's start");
            walk_line(
                repository.clone(),
                start,
                vec!["gone.txt".to_string()],
                0,
                &LineWalks::new(1),
            )
            .await
        })
        .await;
    assert!(
        matches!(answer, Err(StateError::Cancelled(_))),
        "{answer:?}"
    );
}

/// **A history listing whose listing of a page a cancel of the call ends fails as cancelled**,
/// before it reads the revision the local store lacks.
#[tokio::test]
async fn a_history_listing_whose_listing_a_cancel_ends_fails_as_cancelled() {
    use lore_revision::revision::history::HistoryOptions;
    use lore_revision::revision::history::RevisionHistoryError;
    use lore_revision::revision::history::history_boxed;

    let call = lore_revision::runtime::Cancellation::new();
    let repository = answered_by(Arc::new(RefusingRevision::listing(
        ListingAnswer::CancellingTheCall(call.clone()),
    )))
    .await;
    let answer = LORE_CONTEXT
        .scope(cancellable_test_execution(call), async {
            let line = crate::branch::write_line(&repository, Hash::from([5; 32]), 2, 1).await;
            history_boxed(
                repository.clone(),
                HistoryOptions {
                    revision: Some(line[0].to_string()),
                    branch: None,
                    date: 0,
                    length: 10,
                    only_branch: false,
                },
            )
            .await
        })
        .await;
    assert!(
        matches!(answer, Err(RevisionHistoryError::Cancelled(_))),
        "{answer:?}"
    );
}

/// **A history listing checks for a cancel at each revision**, so a cancel at that check ends the
/// listing as cancelled.
#[tokio::test]
async fn a_history_listing_checks_for_a_cancel_at_each_revision() {
    use lore_base::cancellation::test_util;
    use lore_revision::revision::history::HistoryOptions;
    use lore_revision::revision::history::RevisionHistoryError;
    use lore_revision::revision::history::history_boxed;

    let repository = answered_by(Arc::new(RefusingRevision::listing(
        ListingAnswer::Cancelled,
    )))
    .await;
    let line = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            crate::branch::write_line(&repository, Hash::default(), 1, 3),
        )
        .await;
    let options = HistoryOptions {
        revision: Some(line[2].to_string()),
        branch: None,
        date: 0,
        length: 10,
        only_branch: false,
    };
    let in_the_listing = |site: &&'static std::panic::Location<'static>| {
        std::path::Path::new(site.file())
            .ends_with(std::path::Path::new("revision").join("history.rs"))
    };

    let call = lore_revision::runtime::Cancellation::new();
    let counting = test_util::start_sweep(&call, 0);
    let listed = LORE_CONTEXT
        .scope(
            cancellable_test_execution(call.clone()),
            history_boxed(repository.clone(), options.clone()),
        )
        .await;
    test_util::end_sweep(&counting);
    let sites: Vec<_> = counting
        .sites()
        .into_iter()
        .filter(in_the_listing)
        .collect();
    assert!(listed.is_ok(), "{listed:?}");
    assert_eq!(sites.len(), 3, "{:?}", counting.sites());

    let call = lore_revision::runtime::Cancellation::new();
    let stopping = test_util::start_sweep_at(&call, sites[0]);
    let answer = LORE_CONTEXT
        .scope(
            cancellable_test_execution(call.clone()),
            history_boxed(repository.clone(), options),
        )
        .await;
    test_util::end_sweep(&stopping);
    assert!(
        matches!(answer, Err(RevisionHistoryError::Cancelled(_))),
        "{answer:?}"
    );
}

/// **A walk for a branch point whose listing the remote answers as cancelled fails as cancelled in
/// that round**, at its one check, and walks no further.
#[tokio::test]
async fn a_branch_point_walk_whose_listing_the_remote_answers_as_cancelled_fails_in_that_round() {
    use lore_base::cancellation::test_util;

    let repository = answered_by(Arc::new(RefusingRevision::listing(
        ListingAnswer::Cancelled,
    )))
    .await;
    let call = lore_revision::runtime::Cancellation::new();
    let counting = test_util::start_sweep(&call, 0);
    let answer = LORE_CONTEXT
        .scope(cancellable_test_execution(call.clone()), async {
            let line = crate::branch::write_line(&repository, Hash::default(), 1, 3).await;
            lore_revision::history::find_branch_point(
                repository.clone(),
                line[2],
                Hash::from([5; 32]),
            )
            .await
        })
        .await;
    test_util::end_sweep(&counting);
    assert!(
        matches!(
            answer,
            Err(lore_revision::history::HistoryError::Cancelled(_))
        ),
        "{answer:?}"
    );
    let walks = counting
        .sites()
        .iter()
        .filter(|site| site.file().ends_with("history.rs"))
        .count();
    assert_eq!(walks, 1, "{:?}", counting.sites());
}

/// **A resolution of a branch the remote holds fails as cancelled where a cancel of the call ends
/// the read of its latest**, rather than resolving it with no latest.
#[tokio::test]
async fn a_branch_resolution_whose_latest_read_a_cancel_ends_fails_as_cancelled() {
    let repository = answered_by(Arc::new(RefusingRevision::answering(
        BranchQueryAnswer::KnownThenCancelled(Hash::from([3; 32])),
    )))
    .await;
    let answer = LORE_CONTEXT
        .scope(
            setup_test_execution(),
            branch::resolve(repository, &unknown_branch().to_string()),
        )
        .await;
    assert!(
        matches!(answer, Err(BranchError::Cancelled(_))),
        "{answer:?}"
    );
}

/// **A walk for a branch point that fails on the page a cancel of the call ends waits for the other
/// line's request**, which it asked beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_point_walk_failing_on_a_cancelled_page_waits_for_the_other_request() {
    let release = Arc::new(Semaphore::new(0));
    let (left, right) = (Hash::from([5; 32]), Hash::from([6; 32]));
    let revision = Arc::new(RefusingRevision::listing(
        ListingAnswer::CancelledFromElseHeld {
            cancelled: left,
            release: release.clone(),
        },
    ));
    let repository = answered_by(revision.clone()).await;
    let walk = lore_base::lore_spawn!(LORE_CONTEXT.scope(
        setup_test_execution(),
        lore_revision::history::find_branch_point(repository, left, right),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while revision.listings() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both lines' listings reach the remote");
    release.add_permits(1);
    let answer = tokio::time::timeout(Duration::from_secs(10), walk)
        .await
        .expect("the walk ends")
        .expect("joins");
    assert!(
        matches!(
            answer,
            Err(lore_revision::history::HistoryError::Cancelled(_))
        ),
        "{answer:?}"
    );
    assert_eq!(revision.held_answered(), 1);
}

/// **A walk for a branch point that a cancel of the call ends while both lines' listings wait after
/// a throttled answer fails as cancelled**: the other line's request, which the walk waits for,
/// runs in the call's context and takes the same cancel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_branch_point_walk_cancelled_in_its_throttle_waits_fails_as_cancelled() {
    let server = ScriptedRevisionServer::new(Default::default());
    server.script_revision_listings([Reply::Throttled]);
    let repository = answered_by(server.revision().await).await;
    let call = lore_revision::runtime::Cancellation::new();
    let walk = lore_base::lore_spawn!(LORE_CONTEXT.scope(
        cancellable_test_execution(call.clone()),
        lore_revision::history::find_branch_point(
            repository,
            Hash::from([5; 32]),
            Hash::from([6; 32]),
        ),
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.revision_listings() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("both lines' listings reach the remote");
    call.cancel();
    let answer = tokio::time::timeout(Duration::from_secs(10), walk)
        .await
        .expect("the cancel ends the walk")
        .expect("joins");
    assert!(
        matches!(
            answer,
            Err(lore_revision::history::HistoryError::Cancelled(_))
        ),
        "{answer:?}"
    );
}
