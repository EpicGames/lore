// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::types::RepositoryId;
use lore_base::types::ScopeId;
use lore_proto::lore::model::v1 as model;
use lore_proto::lore::repository::v1 as proto;
use lore_proto::lore::repository::v1::repository_service_server::RepositoryService as RepositoryServiceV1;
use lore_proto::lore::repository::v1::repository_service_server::RepositoryServiceServer;
use lore_transport::error::scope_request_error;
use lore_transport::grpc::AuthzInterceptor;
use lore_transport::grpc::GRPCAuth;
use lore_transport::grpc::repository_client::RepositoryService;
use lore_transport::types::ScopeQuery;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::service::Routes;

/// A server that predates scopes answers `UNIMPLEMENTED`, which is `NotSupported`, and the
/// remote's refusals keep their kinds: a name or an ID it refuses, and a write the scope's state
/// refuses, are `InvalidArguments`.
#[test]
fn scope_statuses_map_to_their_errors() {
    assert!(scope_request_error(Status::unimplemented(""), "scope create").is_not_supported());
    assert!(
        scope_request_error(Status::invalid_argument("scope name"), "scope create")
            .is_invalid_arguments()
    );
    assert!(
        scope_request_error(Status::failed_precondition("archived"), "scope rename")
            .is_invalid_arguments()
    );
    assert!(
        scope_request_error(Status::already_exists("scope name a"), "scope create")
            .is_already_exists()
    );
    assert!(scope_request_error(Status::not_found("scope a"), "scope lookup").is_not_found());
    assert!(scope_request_error(Status::unavailable(""), "scope create").is_disconnected());
    assert!(scope_request_error(Status::permission_denied(""), "scope rename").is_not_authorized());
}

/// Every scope request to a server without the scope requests fails as `NotSupported`.
#[tokio::test]
async fn a_server_without_scopes_fails_every_scope_request_as_not_supported() {
    let (_, channel) = super::serve_logged(Routes::default()).await;
    let auth = Arc::new(parking_lot::RwLock::new(GRPCAuth::default()));
    let service = RepositoryService::for_partition(channel, RepositoryId::from([1u8; 16]), auth);
    let id = ScopeId::from([2u8; 16]);

    let failures = [
        (
            "scope create",
            service.scope_create(id, "release").await.map(|_| ()),
        ),
        (
            "scope lookup",
            service
                .scope_get(ScopeQuery::Name("release"))
                .await
                .map(|_| ()),
        ),
        (
            "scope rename",
            service.scope_rename(id, "release").await.map(|_| ()),
        ),
        ("scope archive", service.scope_archive(id).await.map(|_| ())),
    ];

    for (verb, result) in failures {
        assert!(
            result.as_ref().is_err_and(|err| err.is_not_supported()),
            "{verb}: {result:?}"
        );
    }
}

/// A repository server that answers each scope lookup with the next of its lookups, and counts
/// them. It refuses every other request.
#[derive(Default)]
struct ScriptedScopes {
    lookups: Mutex<VecDeque<Result<proto::ScopeGetResponse, Status>>>,
    looked_up: AtomicUsize,
}

/// The refusal of a request no scripted test sends.
fn not_scripted<T>() -> Result<Response<T>, Status> {
    Err(Status::unimplemented("not used by this test"))
}

#[tonic::async_trait]
impl RepositoryServiceV1 for ScriptedScopes {
    async fn repository_create(
        &self,
        _: Request<proto::RepositoryCreateRequest>,
    ) -> Result<Response<proto::RepositoryCreateResponse>, Status> {
        not_scripted()
    }

    async fn repository_delete(
        &self,
        _: Request<proto::RepositoryDeleteRequest>,
    ) -> Result<Response<proto::RepositoryDeleteResponse>, Status> {
        not_scripted()
    }

    async fn repository_rename(
        &self,
        _: Request<proto::RepositoryRenameRequest>,
    ) -> Result<Response<proto::RepositoryRenameResponse>, Status> {
        not_scripted()
    }

    async fn repository_get(
        &self,
        _: Request<proto::RepositoryGetRequest>,
    ) -> Result<Response<proto::RepositoryGetResponse>, Status> {
        not_scripted()
    }

    type RepositoryListStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<proto::RepositoryListResponse, Status>>>;

    async fn repository_list(
        &self,
        _: Request<proto::RepositoryListRequest>,
    ) -> Result<Response<Self::RepositoryListStream>, Status> {
        not_scripted()
    }

    async fn repository_metadata_get(
        &self,
        _: Request<proto::RepositoryMetadataGetRequest>,
    ) -> Result<Response<proto::RepositoryMetadataGetResponse>, Status> {
        not_scripted()
    }

    async fn repository_metadata_set(
        &self,
        _: Request<proto::RepositoryMetadataSetRequest>,
    ) -> Result<Response<proto::RepositoryMetadataSetResponse>, Status> {
        not_scripted()
    }

    async fn scope_create(
        &self,
        _: Request<proto::ScopeCreateRequest>,
    ) -> Result<Response<proto::ScopeCreateResponse>, Status> {
        not_scripted()
    }

    async fn scope_get(
        &self,
        _: Request<proto::ScopeGetRequest>,
    ) -> Result<Response<proto::ScopeGetResponse>, Status> {
        self.looked_up.fetch_add(1, Ordering::SeqCst);
        let answer = self
            .lookups
            .lock()
            .expect("the lookups' lock")
            .pop_front()
            .expect("a scripted lookup");
        answer.map(Response::new)
    }

    async fn scope_rename(
        &self,
        _: Request<proto::ScopeRenameRequest>,
    ) -> Result<Response<proto::ScopeRenameResponse>, Status> {
        not_scripted()
    }

    async fn scope_archive(
        &self,
        _: Request<proto::ScopeArchiveRequest>,
    ) -> Result<Response<proto::ScopeArchiveResponse>, Status> {
        not_scripted()
    }
}

/// The scope named `name`, as the remote sends it.
fn scope_message(name: &str) -> model::Scope {
    model::Scope {
        id: vec![name.len() as u8; 16].into(),
        name: name.to_string(),
        ..model::Scope::default()
    }
}

/// A client of a [`ScriptedScopes`] server, and the server.
async fn scripted(
    server: ScriptedScopes,
) -> (RepositoryService<AuthzInterceptor>, Arc<ScriptedScopes>) {
    let server = Arc::new(server);
    let (_, channel) = super::serve_logged(Routes::new(RepositoryServiceServer::from_arc(
        server.clone(),
    )))
    .await;
    let auth = Arc::new(parking_lot::RwLock::new(GRPCAuth::default()));
    (
        RepositoryService::for_partition(channel, RepositoryId::from([1u8; 16]), auth),
        server,
    )
}

/// A scope request the remote throttles is sent again, and answers with the next answer.
#[tokio::test]
async fn a_throttled_scope_request_is_sent_again() {
    let (service, server) = scripted(ScriptedScopes {
        lookups: Mutex::new(
            [
                Err(Status::resource_exhausted("slow down")),
                Ok(proto::ScopeGetResponse {
                    scope: Some(scope_message("release")),
                }),
            ]
            .into(),
        ),
        ..ScriptedScopes::default()
    })
    .await;

    let scope = service
        .scope_get(ScopeQuery::Name("release"))
        .await
        .expect("the answer after the throttled one");

    assert_eq!(scope.name, "release");
    assert_eq!(server.looked_up.load(Ordering::SeqCst), 2);
}

/// A scope response without a scope fails as internal, rather than answering a scope with a zero
/// ID.
#[tokio::test]
async fn a_scope_response_without_a_scope_fails() {
    let (service, _) = scripted(ScriptedScopes {
        lookups: Mutex::new([Ok(proto::ScopeGetResponse { scope: None })].into()),
        ..ScriptedScopes::default()
    })
    .await;

    let looked_up = service.scope_get(ScopeQuery::Name("release")).await;

    assert!(
        looked_up.as_ref().is_err_and(|err| err.is_internal()),
        "{looked_up:?}"
    );
}
