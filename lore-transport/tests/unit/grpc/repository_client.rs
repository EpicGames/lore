// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::cancellation::test_util::cancelled_at_its_first_wait;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthenticated;
use lore_base::error::NotAuthorized;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_base::types::ScopeId;
use lore_proto::lore::model::v1 as model;
use lore_proto::lore::repository::v1 as proto;
use lore_proto::lore::repository::v1::repository_service_server::RepositoryService as RepositoryServiceV1;
use lore_proto::lore::repository::v1::repository_service_server::RepositoryServiceServer;
use lore_transport::auth::AuthEndpoint;
use lore_transport::connection::SuppliedCredentials;
use lore_transport::error::ProtocolError;
use lore_transport::error::scope_request_error;
use lore_transport::grpc::AuthzInterceptor;
use lore_transport::grpc::GRPCAuth;
use lore_transport::grpc::GRPCConnection;
use lore_transport::grpc::repository_client;
use lore_transport::grpc::repository_client::RepositoryService;
use lore_transport::traits::Repository;
use lore_transport::types::ScopeQuery;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::service::Routes;

use crate::auth::stub::AUTHN_ONE;
use crate::auth::stub::AUTHN_TWO;
use crate::auth::stub::AUTHZ_ONE;
use crate::auth::stub::StubAuthentication;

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
        ("scope purge", service.scope_purge(id).await),
    ];

    for (verb, result) in failures {
        assert!(
            result.as_ref().is_err_and(|err| err.is_not_supported()),
            "{verb}: {result:?}"
        );
    }
}

/// A repository server that answers each scope lookup with the next of its lookups, and counts
/// them, and answers each scope purge, recording the ID it names. It refuses every other request.
#[derive(Default)]
struct ScriptedScopes {
    lookups: Mutex<VecDeque<Result<proto::ScopeGetResponse, Status>>>,
    looked_up: AtomicUsize,
    /// Whether each lookup asked for the live latest count.
    counts_asked: Mutex<Vec<bool>>,
    purged: Mutex<Vec<ScopeId>>,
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
        request: Request<proto::ScopeGetRequest>,
    ) -> Result<Response<proto::ScopeGetResponse>, Status> {
        self.looked_up.fetch_add(1, Ordering::SeqCst);
        self.counts_asked
            .lock()
            .expect("the asked counts' lock")
            .push(request.get_ref().live_latest_count);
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

    async fn scope_purge(
        &self,
        request: Request<proto::ScopePurgeRequest>,
    ) -> Result<Response<proto::ScopePurgeResponse>, Status> {
        self.purged
            .lock()
            .expect("the purges' lock")
            .push(ScopeId::from(&request.get_ref().id[..]));
        Ok(Response::new(proto::ScopePurgeResponse {}))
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
                    live_latest_count: None,
                }),
            ]
            .into(),
        ),
        ..ScriptedScopes::default()
    })
    .await;

    let lookup = service
        .scope_get(ScopeQuery::Name("release"))
        .await
        .expect("the answer after the throttled one");

    assert_eq!(lookup.name, "release");
    assert_eq!(server.looked_up.load(Ordering::SeqCst), 2);
}

/// A counted lookup asks for the live latest count, and answers the count the remote sends with
/// the scope, and none where the remote sends none. A plain lookup doesn't ask for it.
#[tokio::test]
async fn a_scope_lookup_answers_the_live_latest_count_the_remote_sends() {
    let (service, server) = scripted(ScriptedScopes {
        lookups: Mutex::new(
            [Some(7), None, None]
                .map(|live_latest_count| {
                    Ok(proto::ScopeGetResponse {
                        scope: Some(scope_message("release")),
                        live_latest_count,
                    })
                })
                .into(),
        ),
        ..ScriptedScopes::default()
    })
    .await;

    for expected in [Some(7), None] {
        let lookup = service
            .scope_get_counted(ScopeQuery::Name("release"))
            .await
            .expect("the scripted lookup");
        assert_eq!(lookup.live_latest_count, expected);
    }
    service
        .scope_get(ScopeQuery::Name("release"))
        .await
        .expect("the scripted lookup");
    assert_eq!(
        *server.counts_asked.lock().expect("the asked counts' lock"),
        [true, true, false]
    );
}

/// A purge sends the ID of the scope it names.
#[tokio::test]
async fn a_scope_purge_sends_the_scope_id() {
    let (service, server) = scripted(ScriptedScopes::default()).await;
    let id = ScopeId::from([5u8; 16]);

    service.scope_purge(id).await.expect("the scripted purge");

    assert_eq!(*server.purged.lock().expect("the purges' lock"), [id]);
}

/// A cancel stops a scope lookup in the wait between two connect attempts of the reconnect after
/// its connection dropped, to port 1 of the loopback address, which nothing listens on, with
/// `Cancelled`, and leaves the connection as it was: the permit free and the epoch unchanged. The
/// next lookup is answered on the connection.
#[tokio::test]
async fn a_cancel_stops_a_scope_lookup_between_the_connect_attempts_of_its_reconnect() {
    let server = Arc::new(ScriptedScopes {
        lookups: Mutex::new(
            [
                Err(Status::unavailable("going away")),
                Ok(proto::ScopeGetResponse {
                    scope: Some(scope_message("release")),
                    live_latest_count: None,
                }),
            ]
            .into(),
        ),
        ..ScriptedScopes::default()
    });
    let (_, channel) = super::serve_logged(Routes::new(RepositoryServiceServer::from_arc(
        server.clone(),
    )))
    .await;
    let connection = Arc::new(GRPCConnection::for_test(
        "http://127.0.0.1:1".parse().expect("the remote's URL"),
        channel,
    ));
    let repository = repository_client(
        connection.clone(),
        &AuthEndpoint::none(),
        "",
        &Arc::new(SuppliedCredentials::default()),
    )
    .await
    .expect("the repository client");
    let epoch = connection.reconnect_epoch();

    let (looked_up, sites) = cancelled_at_its_first_wait(
        repository.scope_get(RepositoryId::from([1u8; 16]), ScopeQuery::Name("release")),
    )
    .await;

    assert!(looked_up.is_err_and(|err| err.is_cancelled()));
    assert!(super::one_wait_in_the_grpc_client(&sites), "{sites:?}");
    assert_eq!(connection.reconnector.available_permits(), 1);
    assert_eq!(connection.reconnect_epoch(), epoch);
    let lookup = repository
        .scope_get(RepositoryId::from([1u8; 16]), ScopeQuery::Name("release"))
        .await
        .expect("the next lookup");
    assert_eq!(lookup.name, "release");
}

/// A scope response without a scope fails as internal, rather than answering a scope with a zero
/// ID.
#[tokio::test]
async fn a_scope_response_without_a_scope_fails() {
    let (service, _) = scripted(ScriptedScopes {
        lookups: Mutex::new(
            [Ok(proto::ScopeGetResponse {
                scope: None,
                live_latest_count: None,
            })]
            .into(),
        ),
        ..ScriptedScopes::default()
    })
    .await;

    let looked_up = service.scope_get(ScopeQuery::Name("release")).await;

    assert!(
        looked_up.as_ref().is_err_and(|err| err.is_internal()),
        "{looked_up:?}"
    );
}

#[derive(Default)]
struct CountingRepositoryServer {
    calls: AtomicUsize,
    authorizations: Mutex<Vec<Option<String>>>,
}

impl CountingRepositoryServer {
    fn reject<T, R>(&self, request: &Request<R>) -> Result<Response<T>, Status> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let authorization = request
            .metadata()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(ToOwned::to_owned);
        self.authorizations.lock().unwrap().push(authorization);
        Err(Status::unauthenticated("authorization header required"))
    }
}

#[tonic::async_trait]
impl RepositoryServiceV1 for CountingRepositoryServer {
    async fn repository_create(
        &self,
        request: Request<proto::RepositoryCreateRequest>,
    ) -> Result<Response<proto::RepositoryCreateResponse>, Status> {
        self.reject(&request)
    }

    async fn repository_delete(
        &self,
        request: Request<proto::RepositoryDeleteRequest>,
    ) -> Result<Response<proto::RepositoryDeleteResponse>, Status> {
        self.reject(&request)
    }

    async fn repository_rename(
        &self,
        request: Request<proto::RepositoryRenameRequest>,
    ) -> Result<Response<proto::RepositoryRenameResponse>, Status> {
        self.reject(&request)
    }

    async fn repository_get(
        &self,
        request: Request<proto::RepositoryGetRequest>,
    ) -> Result<Response<proto::RepositoryGetResponse>, Status> {
        self.reject(&request)
    }

    type RepositoryListStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<proto::RepositoryListResponse, Status>>>;

    async fn repository_list(
        &self,
        request: Request<proto::RepositoryListRequest>,
    ) -> Result<Response<Self::RepositoryListStream>, Status> {
        self.reject(&request)
    }

    async fn repository_metadata_get(
        &self,
        request: Request<proto::RepositoryMetadataGetRequest>,
    ) -> Result<Response<proto::RepositoryMetadataGetResponse>, Status> {
        self.reject(&request)
    }

    async fn repository_metadata_set(
        &self,
        request: Request<proto::RepositoryMetadataSetRequest>,
    ) -> Result<Response<proto::RepositoryMetadataSetResponse>, Status> {
        self.reject(&request)
    }

    async fn scope_create(
        &self,
        request: Request<proto::ScopeCreateRequest>,
    ) -> Result<Response<proto::ScopeCreateResponse>, Status> {
        self.reject(&request)
    }

    async fn scope_get(
        &self,
        request: Request<proto::ScopeGetRequest>,
    ) -> Result<Response<proto::ScopeGetResponse>, Status> {
        self.reject(&request)
    }

    async fn scope_rename(
        &self,
        request: Request<proto::ScopeRenameRequest>,
    ) -> Result<Response<proto::ScopeRenameResponse>, Status> {
        self.reject(&request)
    }

    async fn scope_archive(
        &self,
        request: Request<proto::ScopeArchiveRequest>,
    ) -> Result<Response<proto::ScopeArchiveResponse>, Status> {
        self.reject(&request)
    }

    async fn scope_purge(
        &self,
        request: Request<proto::ScopePurgeRequest>,
    ) -> Result<Response<proto::ScopePurgeResponse>, Status> {
        self.reject(&request)
    }
}

struct CountingFixture {
    server: Arc<CountingRepositoryServer>,
    connection: Arc<GRPCConnection>,
    repository: Arc<dyn Repository>,
    auth_endpoint: AuthEndpoint,
    credentials: Arc<SuppliedCredentials>,
}

async fn counting_fixture(
    auth_endpoint: AuthEndpoint,
    identity: &str,
    credentials: SuppliedCredentials,
) -> CountingFixture {
    let server = Arc::new(CountingRepositoryServer::default());
    let (address, channel) = super::serve_logged(Routes::new(RepositoryServiceServer::from_arc(
        server.clone(),
    )))
    .await;
    // Domain-shaped URL so `verify_jwt_usage_for_remote` matches the stub tokens' `example.com`
    // audience when an exchange succeeds.
    let remote_url = if auth_endpoint.is_none() {
        format!("http://{address}")
    } else {
        "lore://example.com:41337".to_string()
    };
    let connection = Arc::new(GRPCConnection::for_test(
        remote_url.parse().expect("valid url"),
        channel,
    ));
    let credentials = Arc::new(credentials);
    let repository = repository_client(connection.clone(), &auth_endpoint, identity, &credentials)
        .await
        .expect("repository client");
    CountingFixture {
        server,
        connection,
        repository,
        auth_endpoint,
        credentials,
    }
}

#[tokio::test]
async fn oidc_repository_calls_report_not_authorized_when_exchange_is_refused() {
    let stub = StubAuthentication::failing_exchanges(|| ProtocolError::from(NotAuthorized));
    let fixture = counting_fixture(
        AuthEndpoint::new(
            "oidc+https://auth.example.com/oidc-refused-partition-test".to_string(),
            stub.clone(),
        ),
        "alice",
        SuppliedCredentials::new(AUTHN_ONE, ""),
    )
    .await;
    let repo_id = RepositoryId::from([0x42; 16]);
    let scope_id = ScopeId::from([0x43; 16]);

    assert!(
        fixture
            .repository
            .rename(repo_id, "org/renamed")
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .delete(repo_id)
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .metadata_get(repo_id)
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .metadata_set(repo_id, Hash::default(), Hash::default())
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .scope_create(repo_id, scope_id, "release")
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .scope_get(repo_id, ScopeQuery::Name("release"))
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .scope_rename(repo_id, scope_id, "release-2")
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .scope_archive(repo_id, scope_id)
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert!(
        fixture
            .repository
            .scope_purge(repo_id, scope_id)
            .await
            .is_err_and(|err| err.is_not_authorized())
    );

    assert_eq!(
        fixture.server.calls.load(Ordering::SeqCst),
        0,
        "an unexchanged call must not be sent without an authorization header"
    );
    assert_eq!(
        stub.exchanges(),
        1,
        "the process remembers the refusal for every call after the first"
    );
}

#[tokio::test]
async fn oidc_exchange_not_authenticated_surfaces_as_not_authenticated() {
    let stub = StubAuthentication::failing_exchanges(|| ProtocolError::from(NotAuthenticated));
    let fixture = counting_fixture(
        AuthEndpoint::new(
            "oidc+https://auth.example.com/oidc-unauth-exchange-test".to_string(),
            stub.clone(),
        ),
        "alice",
        SuppliedCredentials::new(AUTHN_ONE, ""),
    )
    .await;
    let repo_id = RepositoryId::from([0x46; 16]);

    assert!(
        fixture
            .repository
            .rename(repo_id, "org/renamed")
            .await
            .is_err_and(|err| err.is_not_authenticated())
    );
    assert_eq!(fixture.server.calls.load(Ordering::SeqCst), 0);
    assert_eq!(stub.exchanges(), 1);
}

#[tokio::test]
async fn cached_empty_authz_from_infallible_path_does_not_mask_exchange_refusal() {
    let stub = StubAuthentication::failing_exchanges(|| ProtocolError::from(NotAuthorized));
    let fixture = counting_fixture(
        AuthEndpoint::new(
            "oidc+https://auth.example.com/oidc-poisoned-cache-test".to_string(),
            stub.clone(),
        ),
        "alice",
        SuppliedCredentials::new(AUTHN_ONE, ""),
    )
    .await;
    let repo_id = RepositoryId::from([0x47; 16]);

    // Simulate another service on the same connection caching an empty authorization token after
    // a refused exchange.
    let cached = fixture
        .connection
        .repository_authz(
            &fixture.auth_endpoint,
            "alice",
            repo_id,
            &fixture.credentials,
        )
        .await;
    assert!(cached.read().authorization_token.is_empty());

    assert!(
        fixture
            .repository
            .rename(repo_id, "org/renamed")
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert_eq!(fixture.server.calls.load(Ordering::SeqCst), 0);
    assert_eq!(stub.exchanges(), 1);
}

#[tokio::test]
async fn refused_refresh_after_credential_rotation_still_reports_not_authorized() {
    let stub = StubAuthentication::with_exchange(
        |authn_token, _| {
            if authn_token == AUTHN_ONE {
                Ok(AUTHZ_ONE.to_string())
            } else {
                Err(ProtocolError::from(NotAuthorized))
            }
        },
        None,
    );
    let fixture = counting_fixture(
        AuthEndpoint::new(
            "oidc+https://auth.example.com/oidc-refresher-rotation-test".to_string(),
            stub.clone(),
        ),
        "alice",
        SuppliedCredentials::new(AUTHN_ONE, ""),
    )
    .await;
    let repo_id = RepositoryId::from([0x48; 16]);

    let cached = fixture
        .connection
        .try_repository_authz(
            &fixture.auth_endpoint,
            "alice",
            repo_id,
            &fixture.credentials,
        )
        .await
        .expect("initial exchange succeeds");
    assert_eq!(cached.read().authorization_token, AUTHZ_ONE);

    let reused = fixture
        .connection
        .try_repository_authz(
            &fixture.auth_endpoint,
            "alice",
            repo_id,
            &fixture.credentials,
        )
        .await
        .expect("cache hit succeeds");
    assert!(Arc::ptr_eq(&cached, &reused));
    assert_eq!(stub.exchanges(), 1);

    fixture.credentials.update(AUTHN_TWO, "");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !cached.read().authorization_token.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("refresher should process credential rotation");

    assert!(
        fixture
            .repository
            .rename(repo_id, "org/renamed")
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert_eq!(fixture.server.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn grpc_auth_path_exchanges_for_scopes_and_keeps_login_token_for_rename() {
    let stub = StubAuthentication::failing_exchanges(|| ProtocolError::from(NotAuthorized));
    let fixture = counting_fixture(
        AuthEndpoint::new(
            "ucs-auth://auth.example.com/grpc-path-scope-vs-rename-test".to_string(),
            stub.clone(),
        ),
        "alice",
        SuppliedCredentials::new(AUTHN_ONE, ""),
    )
    .await;
    let repo_id = RepositoryId::from([0x49; 16]);

    assert!(
        fixture
            .repository
            .scope_get(repo_id, ScopeQuery::Name("release"))
            .await
            .is_err_and(|err| err.is_not_authorized())
    );
    assert_eq!(fixture.server.calls.load(Ordering::SeqCst), 0);
    assert_eq!(stub.exchanges(), 1);

    let rename_err = fixture
        .repository
        .rename(repo_id, "org/renamed")
        .await
        .expect_err("counting server rejects with Unauthenticated");
    assert!(rename_err.is_not_authenticated());
    assert_eq!(fixture.server.calls.load(Ordering::SeqCst), 1);
    assert_eq!(stub.exchanges(), 1);
    assert_eq!(
        *fixture.server.authorizations.lock().unwrap(),
        vec![Some(format!("Bearer {AUTHN_ONE}"))]
    );
}

#[tokio::test]
async fn unauthenticated_server_still_allows_scope_calls_with_or_without_identity_token() {
    let repo_id = RepositoryId::from([0x43; 16]);

    let anonymous =
        counting_fixture(AuthEndpoint::none(), "", SuppliedCredentials::default()).await;
    assert!(
        anonymous
            .repository
            .scope_get(repo_id, ScopeQuery::Name("release"))
            .await
            .is_err_and(|err| err.is_not_authenticated())
    );
    assert_eq!(anonymous.server.calls.load(Ordering::SeqCst), 1);

    let with_token = counting_fixture(
        AuthEndpoint::none(),
        "alice",
        SuppliedCredentials::new(AUTHN_ONE, ""),
    )
    .await;
    assert!(
        with_token
            .repository
            .scope_get(repo_id, ScopeQuery::Name("release"))
            .await
            .is_err_and(|err| err.is_not_authenticated())
    );
    assert_eq!(with_token.server.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn disconnected_exchange_does_not_reconnect_the_repository_channel() {
    let server = Arc::new(CountingRepositoryServer::default());
    let (address, channel) = super::serve_logged(Routes::new(RepositoryServiceServer::from_arc(
        server.clone(),
    )))
    .await;
    // Point at the live loopback address so a mistaken reconnect attempt would succeed and bump
    // `reconnect_epoch()` (and re-run the exchange) instead of failing DNS/TCP first.
    let connection = Arc::new(GRPCConnection::for_test(
        format!("http://{address}").parse().expect("valid url"),
        channel,
    ));
    let stub = StubAuthentication::failing_exchanges(|| ProtocolError::from(Disconnected));
    let auth_endpoint = AuthEndpoint::new(
        "oidc+https://auth.example.com/oidc-disconnected-exchange-test".to_string(),
        stub.clone(),
    );
    let credentials = Arc::new(SuppliedCredentials::new(AUTHN_ONE, ""));
    let repository = repository_client(connection.clone(), &auth_endpoint, "alice", &credentials)
        .await
        .expect("repository client");
    let repo_id = RepositoryId::from([0x44; 16]);
    let epoch_before = connection.reconnect_epoch();

    let rename_err = repository
        .rename(repo_id, "org/renamed")
        .await
        .expect_err("rename with unreachable issuer must fail");
    assert!(
        rename_err.is_disconnected(),
        "expected Disconnected, got {rename_err:?}"
    );
    assert_eq!(connection.reconnect_epoch(), epoch_before);
    assert_eq!(stub.exchanges(), 1);
    assert_eq!(server.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn supplied_access_token_without_identity_reaches_server() {
    let stub = StubAuthentication::failing_exchanges(|| ProtocolError::from(NotAuthorized));
    let fixture = counting_fixture(
        AuthEndpoint::new(
            "oidc+https://auth.example.com/oidc-supplied-access-token-test".to_string(),
            stub.clone(),
        ),
        "",
        SuppliedCredentials::new("", "supplied-access-token"),
    )
    .await;
    let repo_id = RepositoryId::from([0x45; 16]);

    let _ = fixture.repository.rename(repo_id, "org/renamed").await;
    assert_eq!(
        fixture.server.calls.load(Ordering::SeqCst),
        1,
        "a supplied access token must bypass the exchange and reach the server"
    );
    assert_eq!(
        *fixture.server.authorizations.lock().unwrap(),
        vec![Some("Bearer supplied-access-token".to_string())]
    );
    assert_eq!(stub.exchanges(), 0);
}
