// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use lore_proto::lore::repository::v1::RepositoryCreateRequest;
use lore_proto::lore::repository::v1::RepositoryCreateResponse;
use lore_proto::lore::repository::v1::RepositoryDeleteRequest;
use lore_proto::lore::repository::v1::RepositoryDeleteResponse;
use lore_proto::lore::repository::v1::RepositoryGetRequest;
use lore_proto::lore::repository::v1::RepositoryGetResponse;
use lore_proto::lore::repository::v1::RepositoryListRequest;
use lore_proto::lore::repository::v1::RepositoryListResponse;
use lore_proto::lore::repository::v1::RepositoryMetadataGetRequest;
use lore_proto::lore::repository::v1::RepositoryMetadataGetResponse;
use lore_proto::lore::repository::v1::RepositoryMetadataSetRequest;
use lore_proto::lore::repository::v1::RepositoryMetadataSetResponse;
use lore_proto::lore::repository::v1::RepositoryRenameRequest;
use lore_proto::lore::repository::v1::RepositoryRenameResponse;
use lore_proto::lore::repository::v1::ScopeArchiveRequest;
use lore_proto::lore::repository::v1::ScopeArchiveResponse;
use lore_proto::lore::repository::v1::ScopeCreateRequest;
use lore_proto::lore::repository::v1::ScopeCreateResponse;
use lore_proto::lore::repository::v1::ScopeGetRequest;
use lore_proto::lore::repository::v1::ScopeGetResponse;
use lore_proto::lore::repository::v1::ScopePurgeRequest;
use lore_proto::lore::repository::v1::ScopePurgeResponse;
use lore_proto::lore::repository::v1::ScopeRenameRequest;
use lore_proto::lore::repository::v1::ScopeRenameResponse;
use lore_proto::lore::repository::v1::repository_service_server::RepositoryService;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::notification::NotificationSender;
use lore_telemetry::InstrumentProvider;
use opentelemetry::metrics::Counter;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::codegen::tokio_stream::Stream;

use super::repository_create;
use super::repository_delete;
use super::repository_get;
use super::repository_list;
use super::repository_metadata_get;
use super::repository_metadata_set;
use super::repository_rename;
use super::scope;
use super::scope_archive;
use super::scope_create;
use super::scope_get;
use super::scope_purge;
use super::scope_rename;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_catalog::RepositoryCatalog;
use crate::authnz::repository_registry::RepositoryRegistry;
use crate::grpc::forwarded_requests::ForwardedRequests;
use crate::grpc::timeout_grpc;
use crate::hooks::HookDispatcher;
use crate::lock::causal::CausalStore;

type RepositoryListStream =
    Pin<Box<dyn Stream<Item = Result<RepositoryListResponse, Status>> + Send + 'static>>;

/// Zero-sized `InstrumentProvider` carrying the v1 service's metric
/// namespace. Standalone so the constructor can mint instruments before
/// `LoreRepositoryV1Service` exists.
#[derive(Clone)]
struct RepositoryServiceInstrumentProvider;

impl InstrumentProvider for RepositoryServiceInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "lore.repository.v1.repository_service"
    }
}

/// Dispatch struct for `lore.repository.v1.RepositoryService`. Methods
/// delegate to the per-RPC handlers in sibling files; the struct itself
/// only holds the dependencies the handlers need.
#[derive(Clone)]
pub struct LoreRepositoryV1Service {
    registry: RepositoryRegistry,
    authorizer: Arc<dyn RepositoryAuthorizer>,
    repository_catalog: Arc<dyn RepositoryCatalog>,
    notification_sender: Arc<dyn NotificationSender>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    hook_dispatcher: Arc<HookDispatcher>,
    forwarded_requests: Option<Arc<dyn ForwardedRequests>>,
    rpc_timeout: Duration,
    instrument_provider: RepositoryServiceInstrumentProvider,
    /// The counter of the scope lifecycle writes, [`scope::lifecycle_counter`].
    lifecycle: Counter<u64>,
    /// The causal lock store, where the server's lock-store mode builds one.
    causal_lock_store: Option<CausalStore>,
    /// The scope purges running on this server, which a purge sent again awaits.
    purges: Arc<scope_purge::PurgesInFlight>,
}

impl LoreRepositoryV1Service {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry: RepositoryRegistry,
        authorizer: Arc<dyn RepositoryAuthorizer>,
        repository_catalog: Arc<dyn RepositoryCatalog>,
        notification_sender: Arc<dyn NotificationSender>,
        immutable_store: Arc<dyn lore_storage::ImmutableStore>,
        mutable_store: Arc<dyn lore_storage::MutableStore>,
        hook_dispatcher: Arc<HookDispatcher>,
        forwarded_requests: Option<Arc<dyn ForwardedRequests>>,
        rpc_timeout: Duration,
        causal_lock_store: Option<CausalStore>,
    ) -> Self {
        Self {
            registry,
            authorizer,
            repository_catalog,
            notification_sender,
            immutable_store,
            mutable_store,
            hook_dispatcher,
            forwarded_requests,
            rpc_timeout,
            instrument_provider: RepositoryServiceInstrumentProvider,
            lifecycle: scope::lifecycle_counter(&CausalLockInstrumentProvider),
            causal_lock_store,
            purges: Arc::default(),
        }
    }
}

#[lore_macro::async_trait_impl]
impl RepositoryService for LoreRepositoryV1Service {
    async fn repository_create(
        &self,
        request: Request<RepositoryCreateRequest>,
    ) -> Result<Response<RepositoryCreateResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            repository_create::handler(
                request,
                &self.registry,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &self.forwarded_requests,
                &self.hook_dispatcher,
                &self.instrument_provider,
            ),
        )
        .await
    }

    async fn repository_delete(
        &self,
        request: Request<RepositoryDeleteRequest>,
    ) -> Result<Response<RepositoryDeleteResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            repository_delete::handler(
                request,
                &self.registry,
                &self.authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &self.instrument_provider,
            ),
        )
        .await
    }

    async fn repository_rename(
        &self,
        request: Request<RepositoryRenameRequest>,
    ) -> Result<Response<RepositoryRenameResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            repository_rename::handler(
                request,
                &self.registry,
                &self.authorizer,
                &self.notification_sender,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &self.instrument_provider,
            ),
        )
        .await
    }

    async fn repository_get(
        &self,
        request: Request<RepositoryGetRequest>,
    ) -> Result<Response<RepositoryGetResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            repository_get::handler(
                request,
                self.authorizer.clone(),
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                &self.forwarded_requests,
            ),
        )
        .await
    }

    type RepositoryListStream = RepositoryListStream;

    async fn repository_list(
        &self,
        request: Request<RepositoryListRequest>,
    ) -> Result<Response<Self::RepositoryListStream>, Status> {
        repository_list::handler(
            request,
            self.repository_catalog.clone(),
            self.rpc_timeout,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
        )
        .await
    }

    async fn repository_metadata_get(
        &self,
        request: Request<RepositoryMetadataGetRequest>,
    ) -> Result<Response<RepositoryMetadataGetResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            repository_metadata_get::handler(
                request,
                self.authorizer.clone(),
                self.immutable_store.clone(),
                self.mutable_store.clone(),
            ),
        )
        .await
    }

    async fn repository_metadata_set(
        &self,
        request: Request<RepositoryMetadataSetRequest>,
    ) -> Result<Response<RepositoryMetadataSetResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            repository_metadata_set::handler(
                request,
                self.authorizer.clone(),
                self.immutable_store.clone(),
                self.mutable_store.clone(),
            ),
        )
        .await
    }

    async fn scope_create(
        &self,
        request: Request<ScopeCreateRequest>,
    ) -> Result<Response<ScopeCreateResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            scope_create::handler(
                request,
                &self.authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                self.notification_sender.clone(),
                &self.lifecycle,
            ),
        )
        .await
    }

    async fn scope_get(
        &self,
        request: Request<ScopeGetRequest>,
    ) -> Result<Response<ScopeGetResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            scope_get::handler(
                request,
                &self.authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                self.causal_lock_store.as_ref(),
            ),
        )
        .await
    }

    async fn scope_rename(
        &self,
        request: Request<ScopeRenameRequest>,
    ) -> Result<Response<ScopeRenameResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            scope_rename::handler(
                request,
                &self.authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                self.notification_sender.clone(),
                &self.lifecycle,
            ),
        )
        .await
    }

    async fn scope_archive(
        &self,
        request: Request<ScopeArchiveRequest>,
    ) -> Result<Response<ScopeArchiveResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            scope_archive::handler(
                request,
                &self.authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                self.notification_sender.clone(),
                &self.lifecycle,
            ),
        )
        .await
    }

    async fn scope_purge(
        &self,
        request: Request<ScopePurgeRequest>,
    ) -> Result<Response<ScopePurgeResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            scope_purge::handler(
                request,
                &self.authorizer,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                self.causal_lock_store.as_ref(),
                self.notification_sender.clone(),
                &self.lifecycle,
                &self.purges,
            ),
        )
        .await
    }
}
