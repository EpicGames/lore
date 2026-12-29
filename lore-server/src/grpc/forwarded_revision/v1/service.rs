// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use lore_proto::lore::revision::v1::BranchCreateRequest;
use lore_proto::lore::revision::v1::BranchCreateResponse;
use lore_proto::lore::revision::v1::BranchDeleteRequest;
use lore_proto::lore::revision::v1::BranchDeleteResponse;
use lore_proto::lore::revision::v1::BranchGetRequest;
use lore_proto::lore::revision::v1::BranchGetResponse;
use lore_proto::lore::revision::v1::BranchListRequest;
use lore_proto::lore::revision::v1::forwarded_revision_service_server::ForwardedRevisionService;
use lore_revision::notification::NotificationSender;
use lore_telemetry::InstrumentProvider;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use super::branch_create;
use super::branch_delete;
use super::branch_get;
use super::branch_list;
use crate::grpc::revision::v1::branch_list::BranchListReads;
use crate::grpc::revision::v1::branch_list::BranchListStream;
use crate::grpc::timeout_grpc;
use crate::hooks::HookDispatcher;
use crate::lock::causal::CausalStore;

#[derive(Clone)]
struct ForwardedRevisionServiceInstrumentProvider;

impl InstrumentProvider for ForwardedRevisionServiceInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "lore.forwarded_revision.v1.service"
    }
}

/// Mirrors particular RPCs of `LoreRevisionV1Service`
#[derive(Clone)]
pub struct LoreForwardedRevisionV1Service {
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    notification: Arc<dyn NotificationSender>,
    hook_dispatcher: Arc<HookDispatcher>,
    instrument_provider: ForwardedRevisionServiceInstrumentProvider,
    rpc_timeout: Duration,
    branch_list_concurrency: NonZeroUsize,
    branch_list_reads: Arc<BranchListReads>,
    /// The causal lock store, whose locks refuse a branch's archive.
    causal: Option<CausalStore>,
}

impl LoreForwardedRevisionV1Service {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        immutable_store: Arc<dyn lore_storage::ImmutableStore>,
        mutable_store: Arc<dyn lore_storage::MutableStore>,
        notification: Arc<dyn NotificationSender>,
        hook_dispatcher: Arc<HookDispatcher>,
        rpc_timeout: Duration,
        branch_list_concurrency: NonZeroUsize,
        branch_list_reads: Arc<BranchListReads>,
        causal: Option<CausalStore>,
    ) -> Self {
        let instrument_provider = ForwardedRevisionServiceInstrumentProvider;
        Self {
            immutable_store,
            mutable_store,
            notification,
            hook_dispatcher,
            rpc_timeout,
            branch_list_concurrency,
            branch_list_reads,
            causal,
            instrument_provider,
        }
    }
}

#[lore_macro::async_trait_impl]
impl ForwardedRevisionService for LoreForwardedRevisionV1Service {
    async fn branch_create(
        &self,
        request: Request<BranchCreateRequest>,
    ) -> Result<Response<BranchCreateResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            branch_create::handler(
                request,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                self.notification.clone(),
                &self.hook_dispatcher,
                &self.instrument_provider,
            ),
        )
        .await
    }

    async fn branch_delete(
        &self,
        request: Request<BranchDeleteRequest>,
    ) -> Result<Response<BranchDeleteResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            branch_delete::handler(
                request,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
                self.notification.clone(),
                self.causal.as_ref(),
                &self.hook_dispatcher,
                &self.instrument_provider,
            ),
        )
        .await
    }

    async fn branch_get(
        &self,
        request: Request<BranchGetRequest>,
    ) -> Result<Response<BranchGetResponse>, Status> {
        timeout_grpc(
            self.rpc_timeout,
            branch_get::handler(
                request,
                self.immutable_store.clone(),
                self.mutable_store.clone(),
            ),
        )
        .await
    }

    type BranchListStream = BranchListStream;

    async fn branch_list(
        &self,
        request: Request<BranchListRequest>,
    ) -> Result<Response<Self::BranchListStream>, Status> {
        branch_list::handler(
            request,
            self.immutable_store.clone(),
            self.mutable_store.clone(),
            self.branch_list_concurrency,
            &self.branch_list_reads,
        )
        .await
    }
}
