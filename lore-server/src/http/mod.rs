// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod health_check;
pub mod presign_token;
pub mod presigned;
pub mod range;
pub mod repositories;
pub mod security_headers;
pub mod server;
pub mod tracing;

use ::tracing::debug;
use ::tracing::warn;
use axum::http::StatusCode;
use lore_base::error::is_absent;
use lore_revision::immutable::ImmutableError;
use lore_transport::grpc::CORRELATION_ID_HEADER;
pub use server::LoreHttpServer;

use crate::authnz::repository_authorizer::AuthorizationOutcome;

pub(crate) fn log_http_error(error: &impl std::fmt::Debug, status: StatusCode) {
    if status.is_server_error() {
        warn!(?error, "http server error");
    } else {
        debug!(?error, "http user error");
    }
}

/// The HTTP status for a repository authorization check that failed with
/// `status`, which is never a denial: `503` for `RESOURCE_EXHAUSTED`, a
/// failure the client should retry, and `500` for any other.
pub(crate) fn failed_authorization_status(status: &tonic::Status) -> StatusCode {
    match AuthorizationOutcome::of(status) {
        AuthorizationOutcome::Retryable => StatusCode::SERVICE_UNAVAILABLE,
        AuthorizationOutcome::Denied | AuthorizationOutcome::Failed => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

/// The HTTP status and body for content that failed to read with `error`:
/// `404` where it doesn't exist, `503` where the store is overloaded, a failure
/// the client should retry, and `500` for any other.
pub(crate) fn failed_read_response(error: &ImmutableError) -> (StatusCode, String) {
    if is_absent(error) {
        (StatusCode::NOT_FOUND, "address not found".to_string())
    } else if error.is_slow_down() {
        (StatusCode::SERVICE_UNAVAILABLE, error.to_string())
    } else {
        internal_error_response()
    }
}

/// The HTTP status and body for a failure whose cause only the server's log
/// names.
pub(crate) fn internal_error_response() -> (StatusCode, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. See server log for more info.".to_string(),
    )
}

/// Extracts correlation IDs from `http::Request` headers
pub fn extract_correlation_id<B>(req: &http::Request<B>) -> Option<String> {
    match req.headers().get(CORRELATION_ID_HEADER) {
        Some(val) => val.to_str().map(|s| s.to_string()).ok(),
        None => None,
    }
}
