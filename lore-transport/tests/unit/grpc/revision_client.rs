// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::cancellation::test_util::cancelled_at_its_first_wait;
use lore_base::cancellation::test_util::on_call;
use lore_base::types::RepositoryId;
use lore_base::types::ScopeId;
use lore_proto::lore::model::v1 as model;
use lore_proto::lore::revision::v1 as proto;
use lore_proto::lore::revision::v1::revision_service_server::RevisionService as RevisionServiceV1;
use lore_proto::lore::revision::v1::revision_service_server::RevisionServiceServer;
use lore_transport::Revision;
use lore_transport::auth::AuthEndpoint;
use lore_transport::connection::SuppliedCredentials;
use lore_transport::error::ProtocolError;
use lore_transport::grpc::CONNECT_ATTEMPT_TIMEOUT;
use lore_transport::grpc::GRPCAuth;
use lore_transport::grpc::GRPCConnection;
use lore_transport::grpc::revision_client;
use lore_transport::grpc::revision_client::RevisionService;
use lore_transport::grpc::revision_client::collect_branch_list;
use lore_transport::grpc::revision_client::first_throttle_reason;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::service::Routes;

use crate::quic::storage_service::test_server::wait_until;
use crate::types::full_branch;

/// The first throttled answer of a call gives the remote's reason. A later answer of the same
/// call, an answer with no reason, and an answer with another code give none.
#[test]
fn first_throttle_reason_is_given_once_and_only_with_a_reason() {
    let mut retry = lore_transport::util::retry(1, 1, 3);
    let throttled = Status::resource_exhausted("use branch info");

    assert_eq!(
        first_throttle_reason(&retry, &throttled),
        Some("use branch info")
    );
    assert_eq!(
        first_throttle_reason(&retry, &Status::resource_exhausted("")),
        None
    );
    assert_eq!(
        first_throttle_reason(&retry, &Status::internal("use branch info")),
        None
    );

    retry.next_interval();
    assert_eq!(first_throttle_reason(&retry, &throttled), None);
}

fn branch(index: usize) -> Result<proto::BranchListResponse, tonic::Status> {
    Ok(proto::BranchListResponse {
        branch: Some(model::Branch {
            name: index.to_string(),
            ..Default::default()
        }),
    })
}

#[tokio::test]
async fn exact_limit_preserves_all_branches() {
    let result = collect_branch_list(tokio_stream::iter((0..10_000).map(branch)), Some(10_000))
        .await
        .unwrap()
        .expect("complete listing");
    assert_eq!(result.list.len(), 10_000);
    assert_eq!(result.list.first().unwrap().name, "0");
    assert_eq!(result.list.last().unwrap().name, "9999");
}

#[tokio::test]
async fn over_limit_stops_consuming_the_stream() {
    let consumed = AtomicUsize::new(0);
    let stream = tokio_stream::iter((0..20_000).map(branch)).map(|item| {
        consumed.fetch_add(1, Ordering::Relaxed);
        item
    });
    let result = collect_branch_list(stream, Some(10_000)).await.unwrap();
    assert!(result.is_none(), "must report incomplete enumeration");
    assert_eq!(consumed.load(Ordering::Relaxed), 10_001);
}

#[tokio::test]
async fn empty_and_zero_limit_are_distinguished_from_over_limit() {
    let empty = collect_branch_list(tokio_stream::iter(std::iter::empty()), Some(0))
        .await
        .unwrap()
        .unwrap();
    assert!(empty.list.is_empty());
    assert!(
        collect_branch_list(tokio_stream::iter([branch(0)]), Some(0))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn stream_failure_does_not_return_a_partial_listing() {
    let result = collect_branch_list(
        tokio_stream::iter([branch(0), Err(tonic::Status::unavailable("stream failed"))]),
        Some(10_000),
    )
    .await;
    assert_eq!(result.err().unwrap().code(), tonic::Code::Unavailable);
}

#[tokio::test]
async fn unbounded_listing_still_returns_every_branch() {
    let result = collect_branch_list(tokio_stream::iter((0..10_001).map(branch)), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.list.len(), 10_001);
}

#[tokio::test]
async fn absent_branch_messages_do_not_spend_branch_budget() {
    let result = collect_branch_list(
        tokio_stream::iter([Ok(proto::BranchListResponse { branch: None }), branch(0)]),
        Some(1),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.list.len(), 1);
    assert_eq!(result.list[0].name, "0");
}

/// A revision server that answers each branch get and create with [`Self::branch`], and records
/// each branch create and listing request and answers the listing with no branches. It refuses
/// every other request.
struct BranchServer {
    branch: model::Branch,
    created: Arc<Mutex<Vec<proto::BranchCreateRequest>>>,
    listed: Arc<Mutex<Vec<proto::BranchListRequest>>>,
    /// The number of branch listing requests still to answer with `RESOURCE_EXHAUSTED`.
    throttles: AtomicUsize,
    /// The number of branch get requests still to answer with `UNAVAILABLE`.
    disconnects: AtomicUsize,
    /// The branch get requests received.
    gets: Arc<AtomicUsize>,
}

impl BranchServer {
    /// A server that answers with `branch`, throttles its first `throttles` listings and answers
    /// its first `disconnects` branch gets with `UNAVAILABLE`.
    fn new(branch: model::Branch, throttles: usize, disconnects: usize) -> Self {
        Self {
            branch,
            created: Arc::default(),
            listed: Arc::default(),
            throttles: AtomicUsize::new(throttles),
            disconnects: AtomicUsize::new(disconnects),
            gets: Arc::default(),
        }
    }
}

#[tonic::async_trait]
impl RevisionServiceV1 for BranchServer {
    async fn branch_create(
        &self,
        request: Request<proto::BranchCreateRequest>,
    ) -> Result<Response<proto::BranchCreateResponse>, Status> {
        self.created
            .lock()
            .expect("the created requests' lock")
            .push(request.into_inner());
        Ok(Response::new(proto::BranchCreateResponse {
            branch: Some(self.branch.clone()),
        }))
    }

    async fn branch_delete(
        &self,
        _: Request<proto::BranchDeleteRequest>,
    ) -> Result<Response<proto::BranchDeleteResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn branch_get(
        &self,
        _: Request<proto::BranchGetRequest>,
    ) -> Result<Response<proto::BranchGetResponse>, Status> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        if self
            .disconnects
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(Status::unavailable("going away"));
        }
        Ok(Response::new(proto::BranchGetResponse {
            branch: Some(self.branch.clone()),
        }))
    }

    type BranchListStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<proto::BranchListResponse, Status>>>;

    async fn branch_list(
        &self,
        request: Request<proto::BranchListRequest>,
    ) -> Result<Response<Self::BranchListStream>, Status> {
        self.listed
            .lock()
            .expect("the listed requests' lock")
            .push(request.into_inner());
        let throttled = self
            .throttles
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            });
        // As Lore Server does, a throttled listing answers with a stream that carries the status.
        let items = if throttled.is_ok() {
            vec![Err(Status::resource_exhausted("use branch info"))]
        } else {
            Vec::new()
        };
        Ok(Response::new(tokio_stream::iter(items)))
    }

    async fn branch_push(
        &self,
        _: Request<proto::BranchPushRequest>,
    ) -> Result<Response<proto::BranchPushResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn branch_metadata_get(
        &self,
        _: Request<proto::BranchMetadataGetRequest>,
    ) -> Result<Response<proto::BranchMetadataGetResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn branch_metadata_set(
        &self,
        _: Request<proto::BranchMetadataSetRequest>,
    ) -> Result<Response<proto::BranchMetadataSetResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }

    async fn revision_list(
        &self,
        _: Request<proto::RevisionListRequest>,
    ) -> Result<Response<proto::RevisionListResponse>, Status> {
        Err(Status::unimplemented("not used by this test"))
    }
}

/// A revision client over a [`BranchServer`] that answers with `branch`, and the listing requests
/// that server records.
async fn start_branch_service(
    branch: model::Branch,
) -> (RevisionService, Arc<Mutex<Vec<proto::BranchListRequest>>>) {
    start_throttled_branch_service(branch, 0).await
}

/// [`start_branch_service`] with a server that answers its first `throttles` branch listing
/// requests with a stream that carries `RESOURCE_EXHAUSTED`.
async fn start_throttled_branch_service(
    branch: model::Branch,
    throttles: usize,
) -> (RevisionService, Arc<Mutex<Vec<proto::BranchListRequest>>>) {
    let (service, server) = start_branch_server(branch, throttles).await;
    (service, server.listed)
}

/// The records of a started [`BranchServer`].
struct BranchServerRecords {
    created: Arc<Mutex<Vec<proto::BranchCreateRequest>>>,
    listed: Arc<Mutex<Vec<proto::BranchListRequest>>>,
}

/// A revision client over a [`BranchServer`] that answers with `branch` and throttles its first
/// `throttles` listings, and the requests the server records.
async fn start_branch_server(
    branch: model::Branch,
    throttles: usize,
) -> (RevisionService, BranchServerRecords) {
    let server = BranchServer::new(branch, throttles, 0);
    let records = BranchServerRecords {
        created: server.created.clone(),
        listed: server.listed.clone(),
    };
    let (_, channel) = super::serve_logged(Routes::new(RevisionServiceServer::new(server))).await;
    let auth = Arc::new(parking_lot::RwLock::new(GRPCAuth::default()));
    (
        RevisionService::new(channel, RepositoryId::default(), auth),
        records,
    )
}

#[tokio::test]
async fn branch_query_returns_every_field_of_the_answer() {
    let (branch, expected) = full_branch();
    let (service, _) = start_branch_service(branch).await;

    let record = service
        .branch_query(None, Some("feature"))
        .await
        .expect("the branch's record");

    assert_eq!(record, expected);
}

#[tokio::test]
async fn a_query_by_id_keeps_the_queried_id_where_the_answer_has_none() {
    let (mut branch, expected) = full_branch();
    branch.id = Default::default();
    let (service, _) = start_branch_service(branch).await;

    let record = service
        .branch_query(Some(expected.id), None)
        .await
        .expect("the branch's record");

    assert_eq!(record, expected);
}

#[tokio::test]
async fn branch_create_returns_every_field_of_the_answer() {
    let (branch, expected) = full_branch();
    let (service, _) = start_branch_service(branch).await;

    let record = service
        .branch_create(
            expected.id,
            "feature",
            "release",
            "alice",
            &expected.stack,
            None,
        )
        .await
        .expect("the created branch's record");

    assert_eq!(record, expected);
}

/// A branch create carries the scope it names, and a create that names none carries no scope.
#[tokio::test]
async fn branch_create_carries_only_the_scope_it_names() {
    let (branch, expected) = full_branch();
    let (service, records) = start_branch_server(branch, 0).await;
    let scope = ScopeId::from([7u8; 16]);

    for named in [Some(scope), None] {
        service
            .branch_create(
                expected.id,
                "feature",
                "release",
                "alice",
                &expected.stack,
                named,
            )
            .await
            .expect("the created branch's record");
    }

    let sent: Vec<_> = records
        .created
        .lock()
        .expect("the created requests' lock")
        .iter()
        .map(|request| request.scope.as_deref().map(ScopeId::from))
        .collect();
    assert_eq!(sent, [Some(scope), None]);
}

/// A throttled branch listing is sent again, and the call answers with the list of the next
/// answer.
#[tokio::test]
async fn branch_list_sends_a_throttled_listing_again() {
    let (service, listed) = start_throttled_branch_service(model::Branch::default(), 1).await;

    let list = service
        .branch_list(None, false)
        .await
        .expect("the listing after the throttled answer");

    assert!(list.list.is_empty());
    assert_eq!(listed.lock().expect("the listed requests' lock").len(), 2);
}

/// A cancel stops a request in its wait after a throttled answer, with `Cancelled`, and the next
/// request on the same client is answered.
#[tokio::test]
async fn a_cancel_stops_the_wait_after_a_throttled_answer() {
    let (service, listed) = start_throttled_branch_service(model::Branch::default(), 1).await;

    let (listing, sites) = cancelled_at_its_first_wait(service.branch_list(None, false)).await;

    assert!(matches!(listing, Err(ProtocolError::Cancelled(_))));
    assert!(super::one_wait_in_the_grpc_client(&sites), "{sites:?}");
    assert_eq!(listed.lock().expect("the listed requests' lock").len(), 1);
    service
        .branch_list(None, false)
        .await
        .expect("the next listing");
}

/// A revision client over a connection to a [`BranchServer`] that answers its first `disconnects`
/// branch gets with `UNAVAILABLE`, whose reconnects connect to the URL `reconnect_to`, the
/// server's own where `None`, with the connection and the branch gets the server received.
async fn disconnecting_revision(
    disconnects: usize,
    reconnect_to: Option<String>,
) -> (Arc<dyn Revision>, Arc<GRPCConnection>, Arc<AtomicUsize>) {
    let server = BranchServer::new(model::Branch::default(), 0, disconnects);
    let gets = server.gets.clone();
    let (address, channel) =
        super::serve_logged(Routes::new(RevisionServiceServer::new(server))).await;
    let url = reconnect_to.unwrap_or_else(|| format!("http://{address}"));
    let connection = Arc::new(GRPCConnection::for_test(
        url.parse().expect("the remote's URL"),
        channel,
    ));
    let revision = revision_client(
        connection.clone(),
        &AuthEndpoint::none(),
        "",
        RepositoryId::default(),
        &Arc::new(SuppliedCredentials::default()),
    )
    .await
    .expect("the revision client");
    (revision, connection, gets)
}

/// A cancel stops a request waiting for the reconnect another request makes, with `Cancelled`, and
/// leaves that request, which takes no cancel, to reconnect and be answered, as is the next request.
#[tokio::test]
async fn a_cancel_stops_a_request_waiting_for_another_reconnect() {
    let (revision, connection, gets) = disconnecting_revision(2, None).await;
    let epoch = connection.reconnect_epoch();
    let reconnecting = connection
        .reconnector
        .acquire()
        .await
        .expect("the reconnect permit");
    let uncancelled = lore_base::lore_spawn!({
        let revision = revision.clone();
        async move { revision.branch_query(None, Some("feature")).await }
    });
    wait_until(
        || gets.load(Ordering::SeqCst) == 1,
        "the request reaches the server",
    )
    .await;

    let (queried, sites) =
        cancelled_at_its_first_wait(revision.branch_query(None, Some("feature"))).await;

    assert!(matches!(queried, Err(ProtocolError::Cancelled(_))));
    assert!(super::one_wait_in_the_grpc_client(&sites), "{sites:?}");
    drop(reconnecting);
    uncancelled
        .await
        .expect("joins")
        .expect("the request that takes no cancel");
    assert_eq!(connection.reconnect_epoch(), epoch + 1);
    revision
        .branch_query(None, Some("feature"))
        .await
        .expect("the next request");
}

/// A cancel of a request whose reconnect has a connect attempt in flight, to a remote that accepts
/// the connection and never answers its TLS handshake, waits for the attempt to end at its limit
/// and stops the request in the wait before the next attempt, with `Cancelled`. It leaves the
/// connection as it was: the permit free and the epoch unchanged, so the next request is answered
/// on it.
#[tokio::test]
async fn a_cancel_during_a_connect_attempt_stops_the_request_once_the_attempt_ends() {
    use lore_base::cancellation::test_util;

    let (unanswering, accepted) = super::unanswering_listener().await;
    let reconnect_to = format!("https://{unanswering}");
    let (revision, connection, _) = disconnecting_revision(1, Some(reconnect_to)).await;
    let epoch = connection.reconnect_epoch();
    let call = lore_base::cancellation::Cancellation::new();
    let sweep = test_util::start_sweep_with(&call, 1, |_| {});
    let queried = lore_base::lore_spawn!({
        let (call, revision) = (call.clone(), revision.clone());
        async move {
            on_call(&call, revision.branch_query(None, Some("feature")))
                .await
                .map(|_| ())
        }
    });
    wait_until(
        || accepted.load(Ordering::SeqCst) == 1,
        "the connect attempt reaches the remote",
    )
    .await;
    assert!(sweep.sites().is_empty(), "{:?}", sweep.sites());

    call.cancel();

    let queried = tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT * 2, queried)
        .await
        .expect("the cancel ends the request once the attempt ends")
        .expect("joins");
    test_util::end_sweep(&sweep);
    assert!(matches!(queried, Err(ProtocolError::Cancelled(_))));
    assert!(
        super::one_wait_in_the_grpc_client(&sweep.sites()),
        "{:?}",
        sweep.sites()
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    assert_eq!(connection.reconnector.available_permits(), 1);
    assert_eq!(connection.reconnect_epoch(), epoch);
    revision
        .branch_query(None, Some("feature"))
        .await
        .expect("the next request");
}

/// A cancel stops a request in the wait between two connect attempts of its reconnect, to port 1
/// of the loopback address, which nothing listens on, with `Cancelled`, and leaves the connection
/// as it was: the permit free and the epoch unchanged. The next request is answered on the
/// connection.
#[tokio::test]
async fn a_cancel_stops_a_request_between_the_connect_attempts_of_its_reconnect() {
    let refusing = "http://127.0.0.1:1".to_string();
    let (revision, connection, _) = disconnecting_revision(1, Some(refusing)).await;
    let epoch = connection.reconnect_epoch();

    let (queried, sites) =
        cancelled_at_its_first_wait(revision.branch_query(None, Some("feature"))).await;

    assert!(matches!(queried, Err(ProtocolError::Cancelled(_))));
    assert!(super::one_wait_in_the_grpc_client(&sites), "{sites:?}");
    assert_eq!(connection.reconnector.available_permits(), 1);
    assert_eq!(connection.reconnect_epoch(), epoch);
    revision
        .branch_query(None, Some("feature"))
        .await
        .expect("the next request");
}

#[tokio::test]
async fn branch_list_sends_its_creator_and_include_deleted() {
    let (service, listed) = start_branch_service(model::Branch::default()).await;

    service
        .branch_list(Some("alice"), true)
        .await
        .expect("a filtered listing");
    service
        .branch_list(None, false)
        .await
        .expect("an unfiltered listing");

    assert_eq!(
        *listed.lock().expect("the listed requests' lock"),
        [
            proto::BranchListRequest {
                creator: Some("alice".to_string()),
                include_deleted: true,
            },
            proto::BranchListRequest {
                creator: None,
                include_deleted: false,
            },
        ]
    );
}
