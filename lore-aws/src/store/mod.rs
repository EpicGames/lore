// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod causal_lock_store;
pub mod immutable_store;
pub mod lock_store;
pub mod mutable_store;
pub mod object_metadata;
#[cfg(not(feature = "test-util"))]
mod single_flight;
#[cfg(feature = "test-util")]
pub mod single_flight;

use lore_base::error::SlowDown;
use lore_storage::StoreError;
use tracing::debug;
use tracing::warn;

use crate::aws::error::AwsCallError;
use crate::aws::error::ServiceErrorCode;
use crate::aws::error::Transient;
use crate::aws::error::TransportError;
use crate::aws::error::transient;
use crate::aws_error::AwsError;

/// Whether a failed call is one a retry after a wait can clear, rather than a failure: a call
/// [`store_transient`] classifies as either kind, shed or unavailable.
///
/// The stores other than the lock stores report every such call as [`SlowDown`], which their
/// retry ladders reconsider, and any other failure as internal, which they do not; the lock stores
/// report a shed call as [`SlowDown`] and one [`store_transient`] finds unavailable as
/// `Unavailable`, which their ladders reconsider too.
/// None is reported as not-found: a failed read says nothing about whether the content exists.
pub(crate) fn is_store_overloaded<C: ServiceErrorCode>(error: &AwsError<AwsCallError<C>>) -> bool {
    store_transient(error).is_some()
}

/// What kind of transient failure a failed call is, or none where a retry can't clear it.
///
/// An [`AwsError::Aws`] is what [`transient`] makes of it. [`AwsError::UnprocessedKeys`], a batch
/// read whose table kept shedding part of it, is shed. Every other [`AwsError`] variant is a
/// failure, as is a service error naming a misconfiguration such as `AccessDenied`.
pub(crate) fn store_transient<C: ServiceErrorCode>(
    error: &AwsError<AwsCallError<C>>,
) -> Option<Transient> {
    match error {
        AwsError::Aws(call_error) => transient(call_error),
        AwsError::UnprocessedKeys { .. } => Some(Transient::Shed),
        AwsError::StalledCursor | AwsError::JoinError => None,
    }
}

/// Whether a write that failed with `error` may have applied unseen: where `error` answers a resend
/// after an attempt that got no answer, or is a failure to refresh the credentials for one, where
/// [`store_transient`] finds it unavailable, or where the table's reply couldn't be decoded, which
/// leaves the write's outcome unknown.
pub(crate) fn maybe_applied<C: ServiceErrorCode>(error: &AwsError<AwsCallError<C>>) -> bool {
    match error {
        AwsError::Aws(AwsCallError::Service(error)) if error.resent => true,
        AwsError::Aws(
            AwsCallError::Credentials { resent: true, .. }
            | AwsCallError::Transport(TransportError::Protocol(_)),
        ) => true,
        error => store_transient(error) == Some(Transient::Unavailable),
    }
}

/// The store error for a failed call: [`SlowDown`] where [`is_store_overloaded`] accepts it, so a
/// retry after a wait can clear it, internal otherwise.
///
/// Such a call is logged at debug, since it is ordinary under load and every call's latency
/// histogram already counts it by error code. Any other failure is logged at warn, under `context`.
#[track_caller]
pub(crate) fn store_failure<C>(
    error: AwsError<AwsCallError<C>>,
    context: &'static str,
) -> StoreError
where
    C: ServiceErrorCode + Send + Sync + 'static,
{
    if is_store_overloaded(&error) {
        debug!(%error, context, "A store call was shed, backing off");
        return StoreError::from(SlowDown);
    }

    warn!(%error, context, "AWS store call failed");
    StoreError::internal_with_context(error, context)
}

/// Run `operation` again while it fails with a back-off and the store retry ladder has a wait left.
///
/// One wait per store operation rather than per HTTP request: the client does not retry a service
/// that answered, so this is the only ladder a shed call meets.
pub(crate) async fn with_backoff<T, E, F, Fut>(
    is_retried: fn(&E) -> bool,
    mut operation: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, E>>,
{
    let mut backoff = lore_storage::store_retry();

    loop {
        match operation().await {
            Err(error) if is_retried(&error) && backoff.wait().await => {}
            outcome => return outcome,
        }
    }
}
