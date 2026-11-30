// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::time::Duration;

use lore_base::lore_spawn_net;
use lore_proto::auth::CheckUserPermissionRequest;
use lore_proto::auth::CheckUserPermissionResponse;
use lore_proto::auth::LookupUserPermissionsRequest;
use lore_proto::auth::LookupUserPermissionsResponse;
use lore_proto::auth::urc_auth_api_client::UrcAuthApiClient;
use lore_proto::lore::user::v1::repository_registry_service_client::RepositoryRegistryServiceClient;
use lore_telemetry::InstrumentProvider;
use lore_telemetry::LabelArray;
use lore_telemetry::METRICS_OPERATION_LATENCY_METRIC_NAME;
use lore_telemetry::timed;
use lore_telemetry::timer::TimedResult;
use lore_transport::auth::ucs_auth::grpc_endpoint;
use lore_transport::grpc::CorrelationInterceptor;
use lore_transport::tls::grpc_client_tls_config;
use opentelemetry::KeyValue;
use smallvec::SmallVec;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::codegen::InterceptedService;
use tonic::transport::Channel;

use crate::grpc::ServerResultExt;
use crate::settings::AuthServiceClientSettings;

type LoreAuthApiResult<T> = Result<Response<T>, Status>;

pub struct LoreAuthClientHelper {
    client: UrcAuthApiClient<InterceptedService<tonic::transport::Channel, CorrelationInterceptor>>,
}

/// Builds the endpoint to dial for `url`, whose scheme is the configured one
/// (`ucs-auth://`, `oidc://`) rather than one tonic can dial. `service` names
/// the service in the errors.
#[lore_macro::test_pub]
fn auth_endpoint(
    url: &str,
    service: &str,
    settings: &AuthServiceClientSettings,
) -> Result<tonic::transport::Endpoint, Status> {
    let url = grpc_endpoint(url);
    let mut endpoint = tonic::transport::Endpoint::from_shared(url.clone())
        .warn_map_err(|_| {
            Status::internal(format!("Failed to create {service} endpoint for {url}"))
        })?
        .connect_timeout(Duration::from_secs(settings.connect_timeout_seconds.get()))
        .tcp_keepalive(Some(Duration::from_secs(
            settings.tcp_keepalive_seconds.get(),
        )))
        .http2_keep_alive_interval(Duration::from_secs(
            settings.http2_keepalive_interval_seconds.get(),
        ))
        .keep_alive_timeout(Duration::from_secs(
            settings.http2_keepalive_timeout_seconds.get(),
        ))
        .keep_alive_while_idle(settings.http2_keepalive_while_idle);
    if url.starts_with("https://") {
        endpoint = endpoint
            .tls_config(grpc_client_tls_config())
            .warn_map_err(|_| Status::internal(format!("Failed to configure TLS for {service}")))?;
    }
    Ok(endpoint)
}

/// Spawns a channel's tasks on the net runtime, so they don't bind to the
/// runtime of whichever call first dials.
#[derive(Clone, Copy)]
struct NetExecutor;

impl<F> hyper::rt::Executor<F> for NetExecutor
where
    F: Future<Output = ()> + Send + 'static,
{
    fn execute(&self, future: F) {
        lore_spawn_net!(future);
    }
}

/// A channel to the service at `url` that dials on its first call and again
/// whenever its connection drops, so building one makes no connection. Every
/// call made through it, and through its clones, shares the connection.
/// `service` names the service in the errors.
pub fn auth_service_channel(
    url: &str,
    service: &str,
    settings: &AuthServiceClientSettings,
) -> Result<Channel, Status> {
    Ok(auth_endpoint(url, service, settings)?
        .executor(NetExecutor)
        .connect_lazy())
}

impl LoreAuthClientHelper {
    pub fn new(channel: Channel) -> Self {
        let client = UrcAuthApiClient::with_interceptor(channel, CorrelationInterceptor);
        Self { client }
    }

    pub async fn lookup_user_permissions(
        &mut self,
        request: Request<LookupUserPermissionsRequest>,
    ) -> LoreAuthApiResult<LookupUserPermissionsResponse> {
        timed!(
            self.latency_histogram_ms(METRICS_OPERATION_LATENCY_METRIC_NAME),
            &self.get_labels_for_operation_context("lookup_user_permissions"),
            self.client.lookup_user_permissions(request).await
        )
        .result
    }

    pub async fn check_user_permission(
        &mut self,
        request: Request<CheckUserPermissionRequest>,
    ) -> LoreAuthApiResult<CheckUserPermissionResponse> {
        timed!(
            self.latency_histogram_ms(METRICS_OPERATION_LATENCY_METRIC_NAME),
            &self.get_labels_for_operation_context("check_user_permission"),
            self.client.check_user_permission(request).await
        )
        .result
    }
}

/// A `lore.user.v1.RepositoryRegistryService` client on `channel`.
pub fn repository_registry_client(
    channel: Channel,
) -> RepositoryRegistryServiceClient<InterceptedService<Channel, CorrelationInterceptor>> {
    RepositoryRegistryServiceClient::with_interceptor(channel, CorrelationInterceptor)
}

impl InstrumentProvider for LoreAuthClientHelper {
    fn namespace(&self) -> &'static str {
        "urc.authnz.urc_auth"
    }
}
