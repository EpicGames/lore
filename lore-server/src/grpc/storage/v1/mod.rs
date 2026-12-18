// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
pub mod copy;
pub mod get;
pub mod get_metadata;
pub mod get_resolved;
pub mod mutable_compare_and_swap;
pub mod mutable_load;
pub mod mutable_store;
pub mod put;
pub mod put_resolved;
pub mod query;
pub mod service;
pub mod verify;

/// The usage window of a `lore.storage.v1` streaming call for `repository` by `user_id`. The user
/// agent comes from `request`'s `user-agent` header. The window is `None` when no `StorageUsage`
/// hook is registered. The request loop and each item it starts share the window, so it stays open
/// until the call's last response is produced.
pub(crate) fn open_usage_window<T>(
    request: &tonic::Request<T>,
    hook_dispatcher: &std::sync::Arc<crate::hooks::HookDispatcher>,
    repository: lore_base::types::RepositoryId,
    user_id: &str,
    correlation_id: &str,
) -> Option<std::sync::Arc<crate::protocol::storage::usage::OpenUsageWindow>> {
    use crate::protocol::storage::usage::UsageWindow;
    use crate::protocol::storage::usage::UsageWindowIdentity;

    UsageWindow::open(hook_dispatcher, || UsageWindowIdentity {
        repository,
        user: user_id.to_owned(),
        user_agent: crate::grpc::hook_user_agent(
            request,
            hook_dispatcher,
            crate::hooks::HookPoint::StorageUsage,
        )
        .map(std::sync::Arc::from),
        correlation_id: correlation_id.to_owned(),
        protocol: crate::hooks::context::STORAGE_PROTOCOL_GRPC,
    })
    .map(std::sync::Arc::new)
}

/// Backpressure limit for streaming storage handlers — matches the QUIC public stream handler's 500 per stream × 8 streams = 4000 per connection so gRPC (single stream per connection) gets equivalent per-connection parallelism.
pub(crate) const STREAM_PROCESS_LIMIT: usize = 4000;

/// Shared by the streaming handlers because each reports an item's outcome from two places —
/// an in-band `ItemStatus` and a terminal `Status` — which must land in one histogram series.
pub(crate) fn record_latency(
    histogram: &opentelemetry::metrics::Histogram<f64>,
    start: std::time::Instant,
    code: tonic::Code,
    metric_context: opentelemetry::KeyValue,
) {
    histogram.record(
        start.elapsed().as_millis() as f64,
        &[
            opentelemetry::KeyValue::new(
                opentelemetry_semantic_conventions::attribute::RPC_GRPC_STATUS_CODE,
                crate::grpc::rpc_code_to_str(&code),
            ),
            metric_context,
        ],
    );
}

/// Lets the streaming handlers share one observability path: a per-item failure and a
/// stream-fatal one are logged and counted identically, even though only the latter ends the
/// stream.
pub(crate) trait ItemOutcome {
    /// The item's failure rebuilt as a `Status`, or `None` when the item succeeded.
    fn item_error(&self) -> Option<tonic::Status>;
}

impl ItemOutcome for lore_proto::lore::storage::v1::GetResponse {
    fn item_error(&self) -> Option<tonic::Status> {
        self.status
            .as_ref()
            .filter(|status| !status.is_ok())
            .map(Into::into)
    }
}

impl ItemOutcome for lore_proto::lore::storage::v1::PutResponse {
    fn item_error(&self) -> Option<tonic::Status> {
        self.status
            .as_ref()
            .filter(|status| !status.is_ok())
            .map(Into::into)
    }
}

impl ItemOutcome for lore_proto::lore::storage::v1::CopyResponse {
    fn item_error(&self) -> Option<tonic::Status> {
        self.status
            .as_ref()
            .filter(|status| !status.is_ok())
            .map(Into::into)
    }
}

/// Collapses the two failure shapes — `Ok` carrying an in-band `error`, and `Err` carrying a
/// stream-fatal `Status` — since both are server-visible failures that belong in the same log
/// stream and metric series.
pub(crate) fn log_and_code<T: ItemOutcome>(outcome: &Result<T, tonic::Status>) -> tonic::Code {
    match outcome {
        Ok(response) => match response.item_error() {
            Some(status) => {
                crate::grpc::log_server_error(&status);
                status.code()
            }
            None => tonic::Code::Ok,
        },
        Err(status) => {
            crate::grpc::log_server_error(status);
            status.code()
        }
    }
}
