// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use lore_server::auth::jwt::TokenVerification;
use lore_server::authnz::repository_authorizer::Action;
use lore_server::authnz::repository_authorizer::RepositoryAuthorizer;
use lore_server::authnz::repository_authorizer::VerifiedToken;
use lore_server::hooks::HookDispatcher;
use lore_server::protocol::attribute_map::AttributeMap;
use lore_server::protocol::storage::messages::MessageHandleError;
use lore_server::protocol::storage::session::MAX_CONCURRENT_SESSIONS;
use lore_server::protocol::storage::session::SessionMap;
use lore_server::quic::QuicService;
use lore_server::quic::storage_service_v4::*;
use lore_telemetry::user_agent_filter::UserAgentFilter;
use lore_transport::quic::QuicErrorStatus;
use lore_transport::quic::QuicServiceError;
use lore_transport::quic::command_header::CommandHeader;
use lore_transport::quic::storage_service::Command;
use rand::random;

use crate::store::test_support::test_store_create;

fn make_service(
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> StorageServiceV4 {
    make_service_dispatching_to(
        immutable_store,
        mutable_store,
        Arc::new(HookDispatcher::empty()),
    )
}

fn make_service_dispatching_to(
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    hook_dispatcher: Arc<HookDispatcher>,
) -> StorageServiceV4 {
    StorageServiceV4::new(
        Arc::new(TokenVerification::Ignore),
        Arc::new(lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer),
        immutable_store.clone(),
        immutable_store.clone(),
        mutable_store,
        Arc::new(UserAgentFilter::default()),
        SessionMap::default(),
        hook_dispatcher,
    )
}

fn make_header(cmd: u8) -> CommandHeader {
    CommandHeader {
        cmd,
        ..CommandHeader::default()
    }
}

#[tokio::test]
async fn parse_client_identify_opcode_returns_variant() {
    use lore_transport::quic::storage_service::Command;
    // The stores are unused by parse_request_bytes, so a minimal service suffices.
    let (immutable_store, mutable_store, _exec) =
        test_store_create().await.expect("Failed to create stores");
    let service = make_service(immutable_store, mutable_store);

    let header = make_header(Command::ClientIdentify as u8);
    let payload = Bytes::from("my-client/1.0");

    let parsed = service
        .parse_request_bytes(&header, payload)
        .expect("parsing a ClientIdentify request must succeed");

    assert!(
        matches!(parsed, ParsedStorageRequestV4::ClientIdentify(_)),
        "expected ClientIdentify variant, got {parsed:?}"
    );
}

#[tokio::test]
async fn parse_client_identify_stores_value() {
    use lore_transport::quic::storage_service::Command;
    let (immutable_store, mutable_store, _exec) =
        test_store_create().await.expect("Failed to create stores");
    let service = make_service(immutable_store, mutable_store);

    let header = make_header(Command::ClientIdentify as u8);
    let payload = Bytes::from("my-client/1.0");

    let parsed = service
        .parse_request_bytes(&header, payload)
        .expect("parsing a ClientIdentify request must succeed");
    let ParsedStorageRequestV4::ClientIdentify(ci) = parsed else {
        panic!("wrong variant");
    };
    assert_eq!(ci.user_agent.as_deref(), Some("my-client/1.0"));
}

#[tokio::test]
async fn run_request_handler_client_identify_returns_empty_ok() {
    let (immutable_store, mutable_store, _exec) =
        test_store_create().await.expect("Failed to create stores");
    let service = make_service(immutable_store, mutable_store);

    let ci = lore_server::protocol::client_identify::ClientIdentify {
        user_agent: Some(Arc::from("my-client/1.0")),
        is_trusted: false,
    };

    let response = service
        .run_request_handler(
            Arc::new(AttributeMap::default()),
            ParsedStorageRequestV4::ClientIdentify(ci),
        )
        .await
        .expect("ClientIdentify must be handled successfully");

    assert!(response.is_empty(), "expected empty response vec");
}

/// Fill the session map to capacity then attempt one more `AuthorizeStart`,
/// verifying the handler returns `SlowDown` and that `transform_protocol_error`
/// classifies it the same way `stream_handler` would.
#[tokio::test]
async fn authorize_start_returns_slow_down_when_session_limit_reached() {
    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");

    let service = make_service(immutable_store, mutable_store);

    let repo = random::<lore_revision::lore::RepositoryId>();

    // Fill the session map to capacity via the handler (jwt_verifier is None,
    // so each call goes straight to session_map.start with no I/O).
    for i in 0..MAX_CONCURRENT_SESSIONS {
        let result = service
            .run_request_handler(
                AttributeMap::default().into(),
                ParsedStorageRequestV4::AuthorizeStart {
                    repository: repo,
                    correlation_id: format!("fill-{i}"),
                    auth_token: vec![],
                },
            )
            .await;
        assert!(result.is_ok(), "session {i} should succeed");
    }

    // One more must hit the limit.
    let err = service
        .run_request_handler(
            AttributeMap::default().into(),
            ParsedStorageRequestV4::AuthorizeStart {
                repository: repo,
                correlation_id: "over-limit".into(),
                auth_token: vec![],
            },
        )
        .await
        .expect_err("expected SlowDown when session limit is reached");

    assert!(
        matches!(err, MessageHandleError::SessionLimitReached),
        "expected SessionLimitReached, got {err:?}"
    );

    // Verify stream_handler classification: SlowDown on the wire, not an internal
    // error, and suppressed from logging (same suppression path as SlowDown).
    let error_info = service.transform_protocol_error(&err);
    assert_eq!(
        error_info.response_error_code,
        QuicServiceError::SlowDown as QuicErrorStatus,
    );
    assert_eq!(error_info.message_handle_label, "SessionLimitReached");
    assert!(!error_info.is_internal_error);
    assert!(!error_info.is_appropriate_for_logging);
}

/// QUIC has no code for a rejected argument, so `InvalidArgument` answers the
/// generic `Failed`, is labelled as itself, and is not an internal error.
#[tokio::test]
async fn transform_protocol_error_maps_invalid_argument_to_failed() {
    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");
    let service = make_service(immutable_store, mutable_store);

    let error_info = service
        .transform_protocol_error(&MessageHandleError::InvalidArgument("bad key_type".into()));

    assert_eq!(
        error_info.response_error_code,
        QuicServiceError::Failed as QuicErrorStatus,
    );
    assert_eq!(error_info.message_handle_label, "InvalidArgument");
    assert!(!error_info.is_internal_error);
}

mod authorized_session {
    use std::ops::Add;
    use std::time::Duration;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use jsonwebtoken::Algorithm;
    use jsonwebtoken::DecodingKey;
    use jsonwebtoken::EncodingKey;
    use jsonwebtoken::Header;
    use jsonwebtoken::encode;
    use lore_server::auth::jwk::JWKService;
    use lore_server::auth::jwk::JWKServiceError;
    use lore_server::auth::jwt::AuthorizationToken;
    use lore_server::auth::jwt::JwtVerifier;
    use lore_server::auth::jwt::ResourcePermission;
    use lore_server::authnz::repository_authorizer::AuthClientAuthorizer;

    use super::*;

    const ALGORITHM: Algorithm = Algorithm::HS256;
    const SIGNING_SECRET: &str = "storage-v4-test-secret";
    const TEST_AUDIENCE: &str = "lore-test";

    mockall::mock! {
        TestJWKService {}

        #[async_trait]
        impl JWKService for TestJWKService {
            async fn get_key(
                &self,
                kid: &str,
            ) -> Result<(DecodingKey, jsonwebtoken::Algorithm), JWKServiceError>;

            fn get_cached_key(
                &self,
                kid: &str,
            ) -> Option<(DecodingKey, jsonwebtoken::Algorithm)>;

            async fn refresh_key(
                &self,
                kid: &str,
            ) -> Result<Option<(DecodingKey, jsonwebtoken::Algorithm)>, JWKServiceError>;
        }
    }

    fn verifier() -> JwtVerifier {
        let mut jwk_service = MockTestJWKService::new();
        jwk_service
            .expect_get_key()
            .returning(|_| Ok((DecodingKey::from_secret(SIGNING_SECRET.as_ref()), ALGORITHM)));
        JwtVerifier {
            jwk_service: Arc::new(jwk_service),
            jwt_issuer: None,
            jwt_audience: Some(vec![TEST_AUDIENCE.to_string()]),
            jwt_typ: None,
            exchange_issuer: None,
        }
    }

    fn signed_token(resource_ids: &[&str], permissions: &[&str]) -> String {
        let claims = AuthorizationToken {
            user_id: "test-user".to_string(),
            issuer: "test-issuer".to_string(),
            issued_at: 1,
            audience: vec![TEST_AUDIENCE.to_string()],
            expires: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .add(Duration::from_secs(60))
                .as_secs(),
            resources: Some(
                resource_ids
                    .iter()
                    .map(|resource_id| ResourcePermission {
                        resource_id: (*resource_id).to_string(),
                        permission: permissions.iter().map(ToString::to_string).collect(),
                    })
                    .collect(),
            ),
            ..Default::default()
        };
        let mut header = Header::new(ALGORITHM);
        header.kid = Some("test-kid".to_string());
        encode(
            &header,
            &claims,
            &EncodingKey::from_secret(SIGNING_SECRET.as_ref()),
        )
        .unwrap()
    }

    async fn authenticated_service() -> StorageServiceV4 {
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("Failed to create stores");
        StorageServiceV4::new(
            Arc::new(TokenVerification::Verify(verifier())),
            Arc::new(AuthClientAuthorizer::new(
                crate::util::test_support::auth_channel("https://auth.invalid"),
            )),
            immutable_store.clone(),
            immutable_store,
            mutable_store,
            Arc::new(UserAgentFilter::default()),
            SessionMap::default(),
            Arc::new(HookDispatcher::empty()),
        )
    }

    async fn start_session(
        service: &StorageServiceV4,
        repository: lore_revision::lore::RepositoryId,
        token: &str,
    ) -> Result<u32, MessageHandleError> {
        let response = service
            .run_request_handler(
                AttributeMap::default().into(),
                ParsedStorageRequestV4::AuthorizeStart {
                    repository,
                    correlation_id: "corr".to_string(),
                    auth_token: token.as_bytes().to_vec(),
                },
            )
            .await?;
        Ok(u32::from_le_bytes(response[0][..4].try_into().unwrap()))
    }

    /// A granted session stores the enumerated grants and the verified
    /// token, so a per-operation action check answers from the session.
    #[tokio::test]
    async fn session_start_stores_grants_and_token() {
        let service = authenticated_service().await;
        let repository = random::<lore_revision::lore::RepositoryId>();
        let token = signed_token(&[&format!("urc-{repository}")], &["read", "migrate"]);

        let session_id = start_session(&service, repository, &token).await.unwrap();

        let session = service.session_map.get(session_id).unwrap();
        assert_eq!(session.token.as_ref().unwrap().raw, token);
        assert!(
            session
                .permits(&*service.repository_authorizer, Action::Migrate)
                .await
                .unwrap()
        );
        assert!(
            !session
                .permits(&*service.repository_authorizer, Action::Obliterate)
                .await
                .unwrap()
        );
    }

    fn copy_command(
        session_id: u32,
        source: lore_revision::lore::RepositoryId,
    ) -> ParsedStorageRequestV4 {
        use zerocopy::IntoBytes;
        let mut payload = bytes::BytesMut::with_capacity(80);
        payload.extend_from_slice(source.as_bytes());
        payload.extend_from_slice(&[0u8; 32]); // hash
        payload.extend_from_slice(&[0u8; 16]); // source context
        payload.extend_from_slice(&[0u8; 16]); // target context
        ParsedStorageRequestV4::StorageCommand {
            session_id,
            opcode: Command::Copy as u8,
            payload: payload.freeze(),
        }
    }

    /// One connection, two sessions with different credentials: the
    /// destination session's own token decides the copy source, so a
    /// grant another session brought to the connection must not vouch
    /// for it.
    #[tokio::test]
    async fn copy_source_is_checked_against_the_sessions_own_token() {
        let service = authenticated_service().await;
        let repo_a = random::<lore_revision::lore::RepositoryId>();
        let repo_b = random::<lore_revision::lore::RepositoryId>();
        let token_a = signed_token(&[&format!("urc-{repo_a}")], &["read", "write"]);
        let token_b = signed_token(&[&format!("urc-{repo_b}")], &["read", "write"]);

        let _session_a = start_session(&service, repo_a, &token_a).await.unwrap();
        let session_b = start_session(&service, repo_b, &token_b).await.unwrap();

        let err = service
            .run_request_handler(
                AttributeMap::default().into(),
                copy_command(session_b, repo_a),
            )
            .await
            .expect_err("session A's grant must not vouch for session B's copy source");
        assert!(matches!(err, MessageHandleError::AuthorizationFailure(_)));
    }

    /// The same shape with the destination session's token granting both
    /// partitions passes the source check and reaches the store, which
    /// answers `FragmentNotFound` for the absent address.
    #[tokio::test]
    async fn copy_source_granted_to_the_sessions_token_is_permitted() {
        let service = authenticated_service().await;
        let repo_a = random::<lore_revision::lore::RepositoryId>();
        let repo_b = random::<lore_revision::lore::RepositoryId>();
        let token = signed_token(
            &[&format!("urc-{repo_a}"), &format!("urc-{repo_b}")],
            &["read", "write"],
        );

        let session_b = start_session(&service, repo_b, &token).await.unwrap();

        let err = service
            .run_request_handler(
                AttributeMap::default().into(),
                copy_command(session_b, repo_a),
            )
            .await
            .expect_err("the absent address must be the only failure");
        assert!(matches!(err, MessageHandleError::FragmentNotFound));
    }

    /// Each command asks the action it performs, from the grants stored at
    /// session start: an in-partition copy is a write, so a `read`-only
    /// session is refused before the store, and a `write`-only one reaches
    /// it, where the absent address is the only failure.
    #[tokio::test]
    async fn a_command_needs_its_own_action_on_the_session() {
        let service = authenticated_service().await;
        let repository = random::<lore_revision::lore::RepositoryId>();
        let resource = format!("urc-{repository}");

        let read_only = start_session(&service, repository, &signed_token(&[&resource], &["read"]))
            .await
            .unwrap();
        let err = service
            .run_request_handler(
                AttributeMap::default().into(),
                copy_command(read_only, repository),
            )
            .await
            .expect_err("a copy needs `write`");
        assert!(matches!(err, MessageHandleError::AuthorizationFailure(_)));

        let write_only = start_session(
            &service,
            repository,
            &signed_token(&[&resource], &["write"]),
        )
        .await
        .unwrap();
        let err = service
            .run_request_handler(
                AttributeMap::default().into(),
                copy_command(write_only, repository),
            )
            .await
            .expect_err("the absent address must be the only failure");
        assert!(matches!(err, MessageHandleError::FragmentNotFound));
    }

    /// Any grant on the session's partition permits a read command.
    #[tokio::test]
    async fn any_grant_on_the_session_permits_a_read_command() {
        let service = authenticated_service().await;
        let repository = random::<lore_revision::lore::RepositoryId>();
        let resource = format!("urc-{repository}");
        let write_only = start_session(
            &service,
            repository,
            &signed_token(&[&resource], &["write"]),
        )
        .await
        .unwrap();

        let result = service
            .run_request_handler(
                AttributeMap::default().into(),
                ParsedStorageRequestV4::StorageCommand {
                    session_id: write_only,
                    opcode: Command::Query as u8,
                    payload: Bytes::from(vec![0u8; 48]),
                },
            )
            .await;
        assert!(
            !matches!(result, Err(MessageHandleError::AuthorizationFailure(_))),
            "{result:?}"
        );
    }

    /// A repeated cross-partition copy from a source the session's token
    /// already cleared reuses the cached decision instead of re-asking the
    /// authorizer — the per-session form of the retired connection-wide
    /// skip, safe because the cache is scoped to one token.
    #[tokio::test]
    async fn repeated_copy_from_a_cleared_source_skips_the_authorizer() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use tonic::Status;

        struct CountingAuthorizer {
            watched: lore_revision::lore::RepositoryId,
            source_checks: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl RepositoryAuthorizer for CountingAuthorizer {
            async fn check_repository_access(
                &self,
                token: Option<&VerifiedToken<'_>>,
                repository_id: lore_revision::lore::RepositoryId,
                _action: Action,
            ) -> Result<(), Status> {
                if repository_id == self.watched {
                    self.source_checks.fetch_add(1, Ordering::Relaxed);
                }
                if token.is_some() {
                    Ok(())
                } else {
                    Err(Status::permission_denied("no token"))
                }
            }
        }

        let repo_a = random::<lore_revision::lore::RepositoryId>();
        let repo_b = random::<lore_revision::lore::RepositoryId>();
        let source_checks = Arc::new(AtomicUsize::new(0));
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("Failed to create stores");
        let service = StorageServiceV4::new(
            Arc::new(TokenVerification::Verify(verifier())),
            Arc::new(CountingAuthorizer {
                watched: repo_a,
                source_checks: source_checks.clone(),
            }),
            immutable_store.clone(),
            immutable_store,
            mutable_store,
            Arc::new(UserAgentFilter::default()),
            SessionMap::default(),
            Arc::new(HookDispatcher::empty()),
        );

        let token = signed_token(&[&format!("urc-{repo_b}")], &["read", "write"]);
        let session_b = start_session(&service, repo_b, &token).await.unwrap();

        for _ in 0..2 {
            let err = service
                .run_request_handler(
                    AttributeMap::default().into(),
                    copy_command(session_b, repo_a),
                )
                .await
                .expect_err("the absent address must be the only failure");
            assert!(matches!(err, MessageHandleError::FragmentNotFound));
        }

        assert_eq!(source_checks.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn ungranted_session_start_is_refused() {
        let service = authenticated_service().await;
        let repository = random::<lore_revision::lore::RepositoryId>();
        let token = signed_token(&["urc-somewhere-else"], &["read"]);

        let err = start_session(&service, repository, &token)
            .await
            .expect_err("a token granting another partition must be refused");
        assert!(matches!(err, MessageHandleError::AuthorizationFailure(_)));
    }

    /// A session start whose check failed is not refused as unauthorized: a
    /// retryable failure answers `SlowDown`, which the client retries, and any
    /// other `InternalError`.
    #[tokio::test]
    async fn failed_session_start_check_is_not_a_refusal() {
        use crate::authnz::repository_authorizer::RefusingAuthorizer;

        let repository = random::<lore_revision::lore::RepositoryId>();
        let token = signed_token(&[&format!("urc-{repository}")], &["read"]);
        for (refusal, expected) in [
            (
                tonic::Status::permission_denied("denied"),
                "AuthorizationFailure",
            ),
            (
                tonic::Status::resource_exhausted("rate limited"),
                "SlowDown",
            ),
            (tonic::Status::internal("failed"), "InternalError"),
        ] {
            let (immutable_store, mutable_store, _execution) =
                test_store_create().await.expect("Failed to create stores");
            let service = StorageServiceV4::new(
                Arc::new(TokenVerification::Verify(verifier())),
                Arc::new(RefusingAuthorizer(refusal)),
                immutable_store.clone(),
                immutable_store,
                mutable_store,
                Arc::new(UserAgentFilter::default()),
                SessionMap::default(),
                Arc::new(HookDispatcher::empty()),
            );
            let err = start_session(&service, repository, &token)
                .await
                .expect_err("a refused check must not start a session");
            let matched = match err {
                MessageHandleError::AuthorizationFailure(_) => "AuthorizationFailure",
                MessageHandleError::SlowDown => "SlowDown",
                MessageHandleError::InternalError => "InternalError",
                _ => "other",
            };
            assert_eq!(matched, expected);
        }
    }

    /// Starts a session on the connection `context` describes.
    async fn start_session_on(
        service: &StorageServiceV4,
        context: &Arc<AttributeMap>,
        repository: lore_revision::lore::RepositoryId,
        token: &str,
    ) -> Result<Vec<Bytes>, MessageHandleError> {
        service
            .run_request_handler(
                context.clone(),
                ParsedStorageRequestV4::AuthorizeStart {
                    repository,
                    correlation_id: "corr".to_string(),
                    auth_token: token.as_bytes().to_vec(),
                },
            )
            .await
    }

    #[tokio::test]
    async fn a_connection_is_authorized_once_a_session_verifies_its_token() {
        let service = authenticated_service().await;
        let context = Arc::new(AttributeMap::default());
        let repository = random::<lore_revision::lore::RepositoryId>();
        assert!(!service.connection_authorized(&context));

        let refused = start_session_on(&service, &context, repository, "not-a-token").await;
        assert!(
            matches!(refused, Err(MessageHandleError::AuthorizationFailure(_))),
            "got {refused:?}"
        );
        assert!(!service.connection_authorized(&context));

        let token = signed_token(&[&format!("urc-{repository}")], &["read"]);
        start_session_on(&service, &context, repository, &token)
            .await
            .expect("a verified token starts a session");
        assert!(service.connection_authorized(&context));
    }

    #[tokio::test]
    async fn a_connection_stays_unauthorized_when_its_verified_token_is_denied_access() {
        let service = authenticated_service().await;
        let context = Arc::new(AttributeMap::default());
        let token = signed_token(&["urc-somewhere-else"], &["read"]);

        let refused = start_session_on(&service, &context, random(), &token).await;
        assert!(
            matches!(refused, Err(MessageHandleError::AuthorizationFailure(_))),
            "got {refused:?}"
        );

        assert!(!service.connection_authorized(&context));
    }

    #[tokio::test]
    async fn every_connection_is_authorized_without_a_token_verifier() {
        let (immutable_store, mutable_store, _execution) =
            test_store_create().await.expect("Failed to create stores");
        let service = make_service(immutable_store, mutable_store);

        assert!(service.connection_authorized(&AttributeMap::default()));
    }
}

/// Without a verifier the session still stores the allow-all grants, so a
/// command is a set lookup rather than an authorizer call.
#[tokio::test]
async fn session_start_without_a_verifier_stores_the_allow_all_grants() {
    use lore_server::authnz::repository_authorizer::ALLOW_ALL_ACTIONS;
    use lore_server::authnz::repository_authorizer::Grants;
    use lore_server::protocol::attribute_map::AttributeMap;

    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");
    let service = make_service(immutable_store, mutable_store);
    let response = service
        .run_request_handler(
            AttributeMap::default().into(),
            ParsedStorageRequestV4::AuthorizeStart {
                repository: random(),
                correlation_id: "corr".to_string(),
                auth_token: vec![],
            },
        )
        .await
        .expect("session start");
    let session_id = u32::from_le_bytes(response[0][..4].try_into().unwrap());

    let session = service.session_map.get(session_id).unwrap();
    assert_eq!(
        session.grants,
        Some(Grants::Actions(
            ALLOW_ALL_ACTIONS.iter().map(ToString::to_string).collect()
        ))
    );
}

#[tokio::test]
async fn session_start_trusting_unsigned_identity_names_the_caller_without_a_token() {
    let (immutable_store, mutable_store, _execution) =
        test_store_create().await.expect("Failed to create stores");
    let service = StorageServiceV4::new(
        Arc::new(TokenVerification::TrustUnsigned),
        Arc::new(lore_server::authnz::repository_authorizer::AllowAllRepositoryAuthorizer),
        immutable_store.clone(),
        immutable_store,
        mutable_store,
        Arc::new(UserAgentFilter::default()),
        SessionMap::default(),
        Arc::new(HookDispatcher::empty()),
    );
    let start = |auth_token: Vec<u8>| {
        service.run_request_handler(
            AttributeMap::default().into(),
            ParsedStorageRequestV4::AuthorizeStart {
                repository: random(),
                correlation_id: "corr".to_string(),
                auth_token,
            },
        )
    };

    let token = lore_credential::unsigned_identity_token("alice").expect("encodes");
    let response = start(token.into_bytes()).await.expect("session start");
    let session_id = u32::from_le_bytes(response[0][..4].try_into().unwrap());
    let session = service.session_map.get(session_id).unwrap();
    assert_eq!(session.user_id, "alice");
    assert!(session.token.is_none());
    drop(session);

    let response = start(vec![]).await.expect("a token is not required");
    let session_id = u32::from_le_bytes(response[0][..4].try_into().unwrap());
    assert!(
        service
            .session_map
            .get(session_id)
            .unwrap()
            .user_id
            .is_empty()
    );

    let error = start(b"not.a.jwt".to_vec())
        .await
        .expect_err("a malformed token is refused");
    assert!(matches!(error, MessageHandleError::AuthorizationFailure(_)));
}

/// The `StorageUsage` reports of a session: one usage window per authorization.
mod storage_usage {
    use std::time::Duration;

    use lore_base::types::Address;
    use lore_revision::fragment;
    use lore_server::hooks::HookContext;
    use lore_server::hooks::context::*;
    use lore_server::protocol::client_identify::ClientIdentify;
    use lore_server::protocol::storage::put::UnvalidatedPut;
    use tokio::sync::mpsc::UnboundedReceiver;
    use zerocopy::IntoBytes;

    use super::*;
    use crate::util::hook_recorder::next_context;
    use crate::util::hook_recorder::usage_recording_dispatcher;

    async fn service() -> (StorageServiceV4, UnboundedReceiver<HookContext>) {
        let (immutable_store, mutable_store, _exec) =
            test_store_create().await.expect("Failed to create stores");
        let (dispatcher, contexts) = usage_recording_dispatcher(Duration::from_secs(3600));
        (
            make_service_dispatching_to(immutable_store, mutable_store, dispatcher),
            contexts,
        )
    }

    async fn run(
        service: &StorageServiceV4,
        context: &Arc<AttributeMap>,
        request: ParsedStorageRequestV4,
    ) -> Result<Vec<Bytes>, MessageHandleError> {
        service.run_request_handler(context.clone(), request).await
    }

    async fn identify(service: &StorageServiceV4, context: &Arc<AttributeMap>, user_agent: &str) {
        let message = ClientIdentify::parse(Bytes::copy_from_slice(user_agent.as_bytes()), false)
            .expect("ClientIdentify parses");
        run(
            service,
            context,
            ParsedStorageRequestV4::ClientIdentify(message),
        )
        .await
        .expect("ClientIdentify succeeds");
    }

    async fn authorize(
        service: &StorageServiceV4,
        context: &Arc<AttributeMap>,
        repository: lore_revision::lore::RepositoryId,
    ) -> u32 {
        let response = run(
            service,
            context,
            ParsedStorageRequestV4::AuthorizeStart {
                repository,
                correlation_id: "corr".to_string(),
                auth_token: Vec::new(),
            },
        )
        .await
        .expect("Authorize succeeds");
        u32::from_le_bytes(response[0][..4].try_into().unwrap())
    }

    fn command(session_id: u32, command: Command, payload: Bytes) -> ParsedStorageRequestV4 {
        ParsedStorageRequestV4::StorageCommand {
            session_id,
            opcode: command as u8,
            payload,
        }
    }

    /// Puts a random leaf fragment, then gets it, gets its metadata, copies it to another context
    /// of `repository`, and fails to get an absent one. Returns the fragment's payload size and
    /// content size.
    async fn transfer(
        service: &StorageServiceV4,
        context: &Arc<AttributeMap>,
        session_id: u32,
        repository: lore_revision::lore::RepositoryId,
    ) -> (usize, u64) {
        let (fragment, address, payload) = fragment::generate_random();
        let put = UnvalidatedPut {
            address,
            fragment,
            payload: Some(payload.clone()),
        }
        .validate()
        .expect("a valid put");
        run(
            service,
            context,
            command(session_id, Command::Put, put.to_bytes()),
        )
        .await
        .expect("the put succeeds");
        let address_bytes = Bytes::copy_from_slice(address.as_bytes());
        run(
            service,
            context,
            command(session_id, Command::Get, address_bytes.clone()),
        )
        .await
        .expect("the get succeeds");
        run(
            service,
            context,
            command(session_id, Command::GetMetadata, address_bytes),
        )
        .await
        .expect("the metadata get succeeds");
        let mut copy = bytes::BytesMut::new();
        copy.extend_from_slice(repository.as_bytes());
        copy.extend_from_slice(address.hash.as_bytes());
        copy.extend_from_slice(address.context.as_bytes());
        copy.extend_from_slice(random::<lore_base::types::Context>().as_bytes());
        run(
            service,
            context,
            command(session_id, Command::Copy, copy.freeze()),
        )
        .await
        .expect("the copy succeeds");
        let absent = Bytes::copy_from_slice(random::<Address>().as_bytes());
        run(service, context, command(session_id, Command::Get, absent))
            .await
            .expect_err("an absent fragment fails");
        (payload.len(), fragment.size_content)
    }

    #[tokio::test]
    async fn an_authorization_reports_its_successful_operations_when_it_stops() {
        let (service, mut contexts) = service().await;
        let context: Arc<AttributeMap> = AttributeMap::default().into();
        let repository = random::<lore_revision::lore::RepositoryId>();
        identify(&service, &context, "lore-test/1.0").await;
        let session_id = authorize(&service, &context, repository).await;

        let (payload_len, content_size) =
            transfer(&service, &context, session_id, repository).await;
        run(
            &service,
            &context,
            ParsedStorageRequestV4::AuthorizeStop { session_id },
        )
        .await
        .expect("the stop succeeds");

        let ctx = next_context(&mut contexts).await;
        assert_eq!(ctx.repository(), repository);
        assert_eq!(ctx.correlation_id(), "corr");
        assert_eq!(ctx.user_agent(), Some("lore-test/1.0"));
        assert_eq!(
            ctx.get_metadata(METADATA_STORAGE_PROTOCOL),
            Some(STORAGE_PROTOCOL_LORE_STORAGE)
        );
        let payload = payload_len.to_string();
        let content = content_size.to_string();
        // The metadata get and the failed get count nothing.
        assert_eq!(ctx.get_metadata(METADATA_GET_COUNT), Some("1"));
        assert_eq!(
            ctx.get_metadata(METADATA_GET_PAYLOAD_BYTES),
            Some(payload.as_str())
        );
        assert_eq!(
            ctx.get_metadata(METADATA_GET_LEAF_CONTENT_BYTES),
            Some(content.as_str())
        );
        assert_eq!(ctx.get_metadata(METADATA_PUT_COUNT), Some("1"));
        assert_eq!(
            ctx.get_metadata(METADATA_PUT_PAYLOAD_BYTES),
            Some(payload.as_str())
        );
        assert_eq!(
            ctx.get_metadata(METADATA_PUT_LEAF_CONTENT_BYTES),
            Some(content.as_str())
        );
        assert_eq!(ctx.get_metadata(METADATA_LEAF_PUT_COUNT), Some("1"));
        assert_eq!(ctx.get_metadata(METADATA_COPY_COUNT), Some("1"));
    }

    #[tokio::test]
    async fn resolved_puts_and_gets_count_as_puts_and_gets() {
        let (service, mut contexts) = service().await;
        let context: Arc<AttributeMap> = AttributeMap::default().into();
        let repository = random::<lore_revision::lore::RepositoryId>();
        let session_id = authorize(&service, &context, repository).await;
        let (fragment, address, payload) = fragment::generate_random();
        let key = random::<lore_base::types::Hash>();

        let mut publish = bytes::BytesMut::new();
        publish.extend_from_slice(key.as_bytes());
        publish.extend_from_slice(address.as_bytes());
        publish.extend_from_slice(fragment.as_bytes());
        publish.extend_from_slice(&payload);
        run(
            &service,
            &context,
            command(session_id, Command::PutResolved, publish.freeze()),
        )
        .await
        .expect("the resolved put succeeds");
        let mut resolve = bytes::BytesMut::new();
        resolve.extend_from_slice(key.as_bytes());
        resolve.extend_from_slice(address.context.as_bytes());
        resolve.extend_from_slice(&0u32.to_le_bytes());
        run(
            &service,
            &context,
            command(session_id, Command::GetResolved, resolve.freeze()),
        )
        .await
        .expect("the resolved get succeeds");
        let mut delete = bytes::BytesMut::new();
        delete.extend_from_slice(key.as_bytes());
        delete.extend_from_slice(Address::default().as_bytes());
        delete.extend_from_slice(lore_base::types::Fragment::default().as_bytes());
        run(
            &service,
            &context,
            command(session_id, Command::PutResolved, delete.freeze()),
        )
        .await
        .expect("the resolved delete succeeds");
        run(
            &service,
            &context,
            ParsedStorageRequestV4::AuthorizeStop { session_id },
        )
        .await
        .expect("the stop succeeds");

        let ctx = next_context(&mut contexts).await;
        let payload_len = payload.len().to_string();
        // The resolved delete stores no fragment, so it counts nothing.
        assert_eq!(ctx.get_metadata(METADATA_PUT_COUNT), Some("1"));
        assert_eq!(
            ctx.get_metadata(METADATA_PUT_PAYLOAD_BYTES),
            Some(payload_len.as_str())
        );
        assert_eq!(ctx.get_metadata(METADATA_LEAF_PUT_COUNT), Some("1"));
        assert_eq!(ctx.get_metadata(METADATA_GET_COUNT), Some("1"));
        assert_eq!(
            ctx.get_metadata(METADATA_GET_PAYLOAD_BYTES),
            Some(payload_len.as_str())
        );
    }

    #[tokio::test]
    async fn a_window_keeps_the_user_agent_it_started_with() {
        let (service, mut contexts) = service().await;
        let context: Arc<AttributeMap> = AttributeMap::default().into();
        identify(&service, &context, "first/1.0").await;
        let (first_repository, second_repository) = (random(), random());
        let first = authorize(&service, &context, first_repository).await;
        identify(&service, &context, "second/2.0").await;
        let second = authorize(&service, &context, second_repository).await;
        transfer(&service, &context, first, first_repository).await;
        transfer(&service, &context, second, second_repository).await;

        run(
            &service,
            &context,
            ParsedStorageRequestV4::AuthorizeStop { session_id: first },
        )
        .await
        .expect("the stop succeeds");
        assert_eq!(
            next_context(&mut contexts).await.user_agent(),
            Some("first/1.0")
        );
        run(
            &service,
            &context,
            ParsedStorageRequestV4::AuthorizeStop { session_id: second },
        )
        .await
        .expect("the stop succeeds");
        assert_eq!(
            next_context(&mut contexts).await.user_agent(),
            Some("second/2.0")
        );
    }

    #[tokio::test]
    async fn the_end_of_the_connection_ends_its_windows() {
        let (service, mut contexts) = service().await;
        let context: Arc<AttributeMap> = AttributeMap::default().into();
        let repository = random();
        let session_id = authorize(&service, &context, repository).await;
        transfer(&service, &context, session_id, repository).await;

        drop(service);

        let ctx = next_context(&mut contexts).await;
        assert_eq!(ctx.user_agent(), None);
        assert_eq!(ctx.user(), Some("<unknown>"));
        assert_eq!(ctx.get_metadata(METADATA_PUT_COUNT), Some("1"));
    }

    #[tokio::test]
    async fn keeps_no_window_without_a_storage_usage_hook() {
        let (immutable_store, mutable_store, _exec) =
            test_store_create().await.expect("Failed to create stores");
        let service = make_service(immutable_store, mutable_store);
        let context: Arc<AttributeMap> = AttributeMap::default().into();

        let session_id = authorize(&service, &context, random()).await;

        let session = service.session_map.get(session_id).expect("the session");
        assert!(session.usage.is_none());
    }
}
