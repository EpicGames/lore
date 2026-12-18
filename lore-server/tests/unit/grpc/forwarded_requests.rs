// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
mod lock_service;
mod repository_service;

use lore_revision::lore::RepositoryId;
use lore_server::auth::jwt::AuthorizationToken;
use lore_server::grpc::forwarded_requests::*;
use lore_transport::grpc::CORRELATION_ID_HEADER;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use rand::random;
use tonic::Request;
use tonic::Response;
use tonic::Status;

fn insert_repository<T>(request: &mut Request<T>, repository: RepositoryId) {
    request.metadata_mut().insert_bin(
        REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(repository.data()),
    );
}

mod from_original_request {
    use super::*;

    #[test]
    fn extracts_all_fields() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);
        request.extensions_mut().insert(AuthorizationToken {
            user_id: "alice".into(),
            ..AuthorizationToken::default()
        });
        request
            .metadata_mut()
            .insert(CORRELATION_ID_HEADER, "corr-123".parse().unwrap());

        let ctx = CallerContext::from_original_request(&request).unwrap();
        assert_eq!(ctx.repository_id, repository);
        assert_eq!(ctx.user_id, "alice");
        assert!(!ctx.is_service_account);
        assert_eq!(ctx.correlation_id, "corr-123");
        assert_eq!(ctx.authorization, None);
    }

    #[test]
    fn service_account_claim_is_extracted() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);
        request.extensions_mut().insert(AuthorizationToken {
            user_id: "ci-bot".into(),
            is_service_account: Some(true),
            ..AuthorizationToken::default()
        });

        let ctx = CallerContext::from_original_request(&request).unwrap();
        assert!(ctx.is_service_account);
    }

    #[test]
    fn authorization_is_extracted_when_present() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);
        request
            .metadata_mut()
            .insert("authorization", "Bearer token-abc".parse().unwrap());

        let ctx = CallerContext::from_original_request(&request).unwrap();
        assert_eq!(ctx.authorization.as_deref(), Some("Bearer token-abc"));
    }

    #[test]
    fn authorization_is_none_when_absent() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);

        let ctx = CallerContext::from_original_request(&request).unwrap();
        assert_eq!(ctx.authorization, None);
    }
}

mod from_forwarded_request {
    use super::*;

    #[test]
    fn missing_user_id_returns_internal_error() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);

        let err = CallerContext::from_forwarded_request(&request).unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        assert_eq!(
            err.message(),
            "missing/invalid `on-behalf-of-user-id` field"
        );
    }

    #[test]
    fn extracts_all_fields() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);
        request
            .metadata_mut()
            .insert("on-behalf-of-user-id", "alice".parse().unwrap());
        request
            .metadata_mut()
            .insert(CORRELATION_ID_HEADER, "corr-456".parse().unwrap());

        let ctx = CallerContext::from_forwarded_request(&request).unwrap();
        assert_eq!(ctx.repository_id, repository);
        assert_eq!(ctx.user_id, "alice");
        assert_eq!(ctx.correlation_id, "corr-456");
        assert_eq!(ctx.authorization, None);
    }

    #[test]
    fn authorization_is_extracted_when_present() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);
        request
            .metadata_mut()
            .insert("on-behalf-of-user-id", "alice".parse().unwrap());
        request
            .metadata_mut()
            .insert("on-behalf-of-authorization", "Bearer tok".parse().unwrap());

        let ctx = CallerContext::from_forwarded_request(&request).unwrap();
        assert_eq!(ctx.authorization.as_deref(), Some("Bearer tok"));
    }

    #[test]
    fn authorization_is_none_when_absent() {
        let repository = random::<RepositoryId>();
        let mut request = Request::new(());
        insert_repository(&mut request, repository);
        request
            .metadata_mut()
            .insert("on-behalf-of-user-id", "alice".parse().unwrap());

        let ctx = CallerContext::from_forwarded_request(&request).unwrap();
        assert_eq!(ctx.authorization, None);
    }

    /// The user agent `on-behalf-of-user-agent` gives a forwarded request from `alice`.
    fn forwarded_user_agent(value: Option<&str>) -> Option<String> {
        let mut request = Request::new(());
        insert_repository(&mut request, random::<RepositoryId>());
        request
            .metadata_mut()
            .insert("on-behalf-of-user-id", "alice".parse().unwrap());
        request
            .metadata_mut()
            .insert("user-agent", "lore-server/9.9".parse().unwrap());
        if let Some(value) = value {
            request
                .metadata_mut()
                .insert("on-behalf-of-user-agent", value.parse().unwrap());
        }
        CallerContext::from_forwarded_request(&request)
            .unwrap()
            .user_agent
    }

    #[test]
    fn user_agent_is_extracted_when_present() {
        assert_eq!(
            forwarded_user_agent(Some("lore-cli/1.2")).as_deref(),
            Some("lore-cli/1.2")
        );
    }

    /// A peer that predates the header sends none, and the request's own `user-agent` header,
    /// which names the peer's gRPC client, is not the caller's.
    #[test]
    fn user_agent_is_none_when_absent() {
        assert_eq!(forwarded_user_agent(None), None);
    }

    #[test]
    fn user_agent_is_none_when_invalid() {
        assert_eq!(forwarded_user_agent(Some(&"a".repeat(257))), None);
        assert_eq!(forwarded_user_agent(Some("lore\tcli")), None);
        assert_eq!(
            forwarded_user_agent(Some(&"a".repeat(256))).as_deref(),
            Some("a".repeat(256).as_str())
        );
    }
}

mod with_hook_user_agent {
    use lore_server::hooks::HookPoint;

    use super::*;
    use crate::util::hook_recorder::post_recording_dispatcher;

    fn user_agent(hook_points: &'static [HookPoint]) -> Option<String> {
        let (dispatcher, _received) = post_recording_dispatcher(hook_points);
        let request = request_from_client("lore-cli/1.2");
        CallerContext::from_original_request(&request)
            .unwrap()
            .with_hook_user_agent(&request, &dispatcher, HookPoint::Lock)
            .user_agent
    }

    #[tokio::test]
    async fn reads_the_header_when_a_hook_is_registered_for_the_point() {
        assert_eq!(
            user_agent(&[HookPoint::Lock]).as_deref(),
            Some("lore-cli/1.2")
        );
    }

    #[tokio::test]
    async fn is_none_without_a_hook_for_the_point() {
        assert_eq!(user_agent(&[HookPoint::BranchCreate]), None);
    }

    #[tokio::test]
    async fn is_none_for_an_invalid_header() {
        let (dispatcher, _received) = post_recording_dispatcher(&[HookPoint::Lock]);
        let request = request_from_client("lore\tcli");
        let ctx = CallerContext::from_original_request(&request)
            .unwrap()
            .with_hook_user_agent(&request, &dispatcher, HookPoint::Lock);
        assert_eq!(ctx.user_agent, None);
    }
}

mod with_forwarded_user_agent {
    use super::*;

    fn user_agent(header: &str) -> Option<String> {
        let request = request_from_client(header);
        CallerContext::from_original_request(&request)
            .unwrap()
            .with_forwarded_user_agent(&request)
            .user_agent
    }

    #[test]
    fn reads_the_header_without_a_local_hook() {
        assert_eq!(user_agent("lore-cli/1.2").as_deref(), Some("lore-cli/1.2"));
    }

    #[test]
    fn is_none_for_an_invalid_header() {
        assert_eq!(user_agent("lore\tcli"), None);
    }
}

/// A request as a client sends it, naming a repository and carrying `user_agent` as its
/// `user-agent` header.
fn request_from_client(user_agent: &str) -> Request<()> {
    let mut request = Request::new(());
    insert_repository(&mut request, random::<RepositoryId>());
    request
        .metadata_mut()
        .insert("user-agent", user_agent.parse().unwrap());
    request
}

mod classify_forwarded_result {
    use super::*;

    /// Stands in for a transport failure: tonic reports one as a `Status`
    /// carrying the underlying error as its source.
    fn locally_synthesized_status() -> Status {
        Status::from_error(Box::new(std::io::Error::other("tcp connect error")))
    }

    #[test]
    fn success_is_passed_through() {
        let response = classify_forwarded_result(Ok(Response::new(42)))
            .expect("a response is not a client error")
            .expect("a response is not a peer error");
        assert_eq!(response.into_inner(), 42);
    }

    #[test]
    fn sourceless_status_is_the_peer_answer_for_the_client() {
        let result: ForwardedRequestResult<()> =
            classify_forwarded_result(Err(Status::not_found("no such repository")));

        let status = result
            .expect("a peer answer is not a client error")
            .expect_err("the peer answered with an error");
        assert_eq!(status.code(), tonic::Code::NotFound);
        assert_eq!(status.message(), "no such repository");
    }

    #[test]
    fn sourced_status_becomes_an_internal_client_error() {
        let result: ForwardedRequestResult<()> =
            classify_forwarded_result(Err(locally_synthesized_status()));

        let err = result.expect_err("a transport failure is a client error");
        assert!(
            err.to_string().contains("did not reach the peer"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn transport_detail_is_kept_for_the_log() {
        let result: ForwardedRequestResult<()> =
            classify_forwarded_result(Err(locally_synthesized_status()));

        let err = result.expect_err("a transport failure is a client error");
        let detail = format!("{err:?}");
        assert!(
            detail.contains("tcp connect error"),
            "the failing status should stay in the error chain: {detail}"
        );
    }
}

mod to_forwarded_request {
    use super::*;

    fn make_context(repository: RepositoryId, authorization: Option<&str>) -> CallerContext {
        CallerContext {
            repository_id: repository,
            user_id: "alice".into(),
            is_service_account: false,
            correlation_id: "corr-789".into(),
            authorization: authorization.map(|s| s.to_string()),
            user_agent: None,
        }
    }

    #[test]
    fn authorization_is_stamped_when_some() {
        let repository = random::<RepositoryId>();
        let ctx = make_context(repository, Some("Bearer secret"));

        let request = ctx.to_forwarded_request(()).unwrap();
        let value = request
            .metadata()
            .get("on-behalf-of-authorization")
            .and_then(|v| v.to_str().ok());
        assert_eq!(value, Some("Bearer secret"));
    }

    #[test]
    fn authorization_is_absent_when_none() {
        let repository = random::<RepositoryId>();
        let ctx = make_context(repository, None);

        let request = ctx.to_forwarded_request(()).unwrap();
        assert!(
            request
                .metadata()
                .get("on-behalf-of-authorization")
                .is_none(),
            "on-behalf-of-authorization should not be set when authorization is None"
        );
    }

    #[test]
    fn round_trip_preserves_authorization() {
        let repository = random::<RepositoryId>();
        let ctx = make_context(repository, Some("Bearer round-trip"));

        let forwarded = ctx.to_forwarded_request(()).unwrap();
        let recovered = CallerContext::from_forwarded_request(&forwarded).unwrap();
        assert_eq!(
            recovered.authorization.as_deref(),
            Some("Bearer round-trip")
        );
    }

    #[test]
    fn round_trip_preserves_none_authorization() {
        let repository = random::<RepositoryId>();
        let ctx = make_context(repository, None);

        let forwarded = ctx.to_forwarded_request(()).unwrap();
        let recovered = CallerContext::from_forwarded_request(&forwarded).unwrap();
        assert_eq!(recovered.authorization, None);
    }

    #[test]
    fn round_trip_preserves_service_account() {
        for is_service_account in [true, false] {
            let ctx = CallerContext {
                is_service_account,
                ..make_context(random::<RepositoryId>(), None)
            };

            let forwarded = ctx.to_forwarded_request(()).unwrap();
            let recovered = CallerContext::from_forwarded_request(&forwarded).unwrap();
            assert_eq!(recovered.is_service_account, is_service_account);
        }
    }

    #[test]
    fn round_trip_preserves_user_agent() {
        let ctx = CallerContext {
            user_agent: Some("lore-cli/1.2 (linux)".into()),
            ..make_context(random::<RepositoryId>(), None)
        };

        let forwarded = ctx.to_forwarded_request(()).unwrap();
        let recovered = CallerContext::from_forwarded_request(&forwarded).unwrap();
        assert_eq!(
            recovered.user_agent.as_deref(),
            Some("lore-cli/1.2 (linux)")
        );
    }

    #[test]
    fn user_agent_is_absent_when_none() {
        let ctx = make_context(random::<RepositoryId>(), None);

        let forwarded = ctx.to_forwarded_request(()).unwrap();
        assert!(
            forwarded
                .metadata()
                .get("on-behalf-of-user-agent")
                .is_none()
        );
        let recovered = CallerContext::from_forwarded_request(&forwarded).unwrap();
        assert_eq!(recovered.user_agent, None);
    }
}
