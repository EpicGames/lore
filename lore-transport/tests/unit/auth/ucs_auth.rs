// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use lore_base::types::RepositoryId;
use lore_proto::auth::ExchangeUserTokenForMultiresourceTokenRequest;
use lore_proto::auth::ExchangeUserTokenForMultiresourceTokenResponse;
use lore_proto::auth::StartAuthSessionResponse;
use lore_proto::auth::UserToken;
use lore_transport::Authentication;
use lore_transport::auth::ucs_auth::*;
use prost::Message as _;

#[test]
fn grpc_endpoint_ucs_auth() {
    assert_eq!(
        grpc_endpoint("ucs-auth://auth.example.com"),
        "https://auth.example.com"
    );
}

#[test]
fn grpc_endpoint_https() {
    assert_eq!(
        grpc_endpoint("https://auth.example.com"),
        "https://auth.example.com"
    );
}

#[test]
fn grpc_endpoint_http_to_loopback_is_preserved() {
    assert_eq!(
        grpc_endpoint("http://127.0.0.1:41339"),
        "http://127.0.0.1:41339"
    );
    assert_eq!(
        grpc_endpoint("http://localhost:41339"),
        "http://localhost:41339"
    );
    // A parsed loopback IP literal counts, IPv6 included.
    assert_eq!(grpc_endpoint("http://[::1]:41339"), "http://[::1]:41339");
}

/// The downgrade defence: a rogue server advertising a plaintext variant
/// of a real auth host must not steer login and exchange tokens onto an
/// unencrypted channel. Any non-loopback http URL is upgraded to https.
#[test]
fn grpc_endpoint_http_to_remote_host_is_upgraded() {
    assert_eq!(
        grpc_endpoint("http://auth.example.com"),
        "https://auth.example.com"
    );
    assert_eq!(
        grpc_endpoint("http://auth.example.com:8080/path"),
        "https://auth.example.com:8080/path"
    );
    // A crafted host that merely starts with a local name is not local.
    assert_eq!(
        grpc_endpoint("http://localhost.evil.example"),
        "https://localhost.evil.example"
    );
}

/// Userinfo in the authority is the classic trick against hand-rolled
/// host extraction: the URL's host below is `auth.example.com`, and a
/// splitter taking the first `:`/`/` segment reads `localhost`. Such a
/// URL must never keep plaintext — and any URL carrying userinfo is
/// refused the loopback exemption outright.
#[test]
fn grpc_endpoint_userinfo_cannot_spoof_loopback() {
    assert_eq!(
        grpc_endpoint("http://localhost:password@auth.example.com"),
        "https://localhost:password@auth.example.com"
    );
    assert_eq!(
        grpc_endpoint("http://localhost@auth.example.com"),
        "https://localhost@auth.example.com"
    );
    // Even a genuine loopback host gets no plaintext with userinfo present.
    assert_eq!(
        grpc_endpoint("http://user:password@127.0.0.1:41339"),
        "https://user:password@127.0.0.1:41339"
    );
}

#[test]
fn grpc_endpoint_no_scheme() {
    assert_eq!(
        grpc_endpoint("auth.example.com"),
        "https://auth.example.com"
    );
}

#[test]
fn grpc_endpoint_custom_scheme() {
    assert_eq!(
        grpc_endpoint("custom://auth.example.com:8443/path"),
        "https://auth.example.com:8443/path"
    );
}

#[test]
fn resource_id_format() {
    let repo_id = RepositoryId::default();
    let rid = resource_id(repo_id);
    assert!(rid.starts_with("urc-"));
    // Default RepositoryId is all zeros, displayed as hex
    assert_eq!(rid, "urc-00000000000000000000000000000000");
}

#[tokio::test]
async fn refresh_returns_not_supported() {
    let auth = UcsAuthentication;
    let result = auth
        .refresh_authentication("ucs-auth://auth.example.com", "refresh-tok", "corr-1")
        .await;
    assert!(result.is_err());
    assert!(result.unwrap_err().is_not_supported());
}

/// A unary gRPC answer carrying `message`.
fn grpc_answer(message: &impl prost::Message) -> http::Response<axum::body::Body> {
    let encoded = message.encode_to_vec();
    let mut framed = Vec::with_capacity(5 + encoded.len());
    framed.push(0);
    framed.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
    framed.extend_from_slice(&encoded);
    http::Response::builder()
        .header("content-type", "application/grpc")
        .header("grpc-status", "0")
        .body(axum::body::Body::from(framed))
        .unwrap()
}

/// Serves `app` on loopback, returning its address.
async fn serve_app(app: axum::Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let address = listener.local_addr().expect("listener address");
    #[allow(clippy::disallowed_methods)] // Test-local server task.
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    address
}

struct CapturedExchange {
    authorization: Option<String>,
    request: ExchangeUserTokenForMultiresourceTokenRequest,
}

async fn serve_multiresource_exchange() -> (String, Arc<Mutex<Vec<CapturedExchange>>>) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_in_service = captured.clone();

    // `lore-proto` generates only the client for `auth_api.proto`, so the test
    // captures the gRPC framing directly on the unary endpoint.
    let app = axum::Router::new().route(
        "/epic_urc.UrcAuthApi/ExchangeUserTokenForMultiresourceToken",
        axum::routing::post(move |headers: http::HeaderMap, body: bytes::Bytes| {
            let captured = captured_in_service.clone();
            async move {
                let len = body
                    .get(1..5)
                    .and_then(|slice| slice.try_into().ok())
                    .map(u32::from_be_bytes)
                    .expect("5-byte gRPC frame header") as usize;
                assert_eq!(body[0], 0, "expected uncompressed gRPC request frame");
                assert_eq!(body.len(), 5 + len, "unexpected gRPC request frame length");
                let request = ExchangeUserTokenForMultiresourceTokenRequest::decode(&body[5..])
                    .expect("decode exchange request");
                let authorization = headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                captured.lock().unwrap().push(CapturedExchange {
                    authorization,
                    request,
                });

                let response = ExchangeUserTokenForMultiresourceTokenResponse {
                    token: Some(UserToken {
                        user_token: "authz-tok".to_string(),
                        expires_at: 1_700_000_000,
                        user_id: "u1".to_string(),
                        user_name: "User".to_string(),
                    }),
                };
                grpc_answer(&response)
            }
        }),
    );

    (format!("http://{}", serve_app(app).await), captured)
}

#[tokio::test]
async fn exchange_requests_allow_partial_resources() {
    let (auth_url, captured) = serve_multiresource_exchange().await;
    let auth = UcsAuthentication;

    let custom = auth
        .exchange_for_custom_resources(&auth_url, "authn-tok", &["urc-a", "urc-b"], "corr-1")
        .await
        .expect("custom resource exchange succeeds");
    assert_eq!(custom.token, "authz-tok");

    let repo_id = RepositoryId::default();
    let repo = auth
        .exchange_for_repository(&auth_url, "authn-tok", repo_id, "corr-2")
        .await
        .expect("repository exchange succeeds");
    assert_eq!(repo.token, "authz-tok");

    let requests = captured.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer authn-tok")
    );
    assert_eq!(requests[0].request.resource_id, ["urc-a", "urc-b"]);
    assert!(requests[0].request.allow_partial_resources);
    assert_eq!(
        requests[1].authorization.as_deref(),
        Some("Bearer authn-tok")
    );
    assert_eq!(requests[1].request.resource_id, [resource_id(repo_id)]);
    assert!(requests[1].request.allow_partial_resources);
}

/// A login session start whose connection is cut is not sent again, and the next start connects
/// anew.
#[tokio::test]
async fn a_cut_session_start_is_not_sent_again() {
    let cut = Arc::new(tokio::sync::Notify::new());
    let starts = Arc::new(AtomicUsize::new(0));
    let (cut_on_first, counted) = (cut.clone(), starts.clone());
    let app = axum::Router::new().route(
        "/epic_urc.UrcAuthApi/StartAuthSession",
        axum::routing::post(move || {
            let (cut, starts) = (cut_on_first.clone(), counted.clone());
            async move {
                if starts.fetch_add(1, Ordering::AcqRel) == 0 {
                    cut.notify_one();
                    std::future::pending::<()>().await;
                }
                grpc_answer(&StartAuthSessionResponse {
                    session_code: "code".to_string(),
                    login_url: "https://login.example.com".to_string(),
                })
            }
        }),
    );
    let backend = serve_app(app).await;
    let url = format!("http://{}", crate::grpc::cutting_proxy(backend, cut).await);

    let cut_start = UcsAuthentication
        .start_auth_session(&url, "state", "corr")
        .await;
    assert!(cut_start.is_err_and(|err| err.is_disconnected()));
    assert_eq!(starts.load(Ordering::Acquire), 1);

    let started = UcsAuthentication
        .start_auth_session(&url, "state", "corr")
        .await
        .expect("the next start connects anew");
    assert_eq!(started.session_code, "code");
    assert_eq!(starts.load(Ordering::Acquire), 2);
}

/// A call that fails with a hyper error removes the channel cached for its URL, so that the next
/// call dials a new connection. A call the service fails keeps it.
#[tokio::test]
async fn a_call_failed_by_hyper_drops_the_shared_channel() {
    let url = "http://127.0.0.1:1/a_call_failed_by_hyper_drops_the_shared_channel";
    let unsent = tonic::Status::from_error(Box::new(crate::grpc::unsent_request_error().await));
    let answered = once_on_shared_channel(url, |_| async { Err::<(), _>(unsent) })
        .await
        .expect("a channel to the URL");
    assert!(answered.is_err());
    assert!(!test_util::caches_channel(url));

    let answered = once_on_shared_channel(url, |_| async {
        Err::<(), _>(tonic::Status::unavailable("the service is unavailable"))
    })
    .await
    .expect("a channel to the URL");
    assert!(answered.is_err());
    assert!(test_util::caches_channel(url));
}

/// A call that fails on an older channel does not evict a newer channel another call has already
/// cached for the same URL.
#[tokio::test]
async fn a_stale_hyper_failure_keeps_a_newer_shared_channel() {
    let url = "http://127.0.0.1:1/a_stale_hyper_failure_keeps_a_newer_shared_channel";
    let unsent_a = tonic::Status::from_error(Box::new(crate::grpc::unsent_request_error().await));
    let unsent_b = tonic::Status::from_error(Box::new(crate::grpc::unsent_request_error().await));

    let answered = once_on_shared_channel(url, |_| async move {
        // Another call fails on the same generation, evicting it, and a third call caches a new one.
        let _ = once_on_shared_channel(url, |_| async move { Err::<(), _>(unsent_a) }).await;
        assert!(!test_util::caches_channel(url));
        let _ = once_on_shared_channel(url, |_| async { Ok::<(), tonic::Status>(()) }).await;
        assert!(test_util::caches_channel(url));
        Err::<(), _>(unsent_b)
    })
    .await
    .expect("a channel to the URL");
    assert!(answered.is_err());
    assert!(test_util::caches_channel(url));
}
