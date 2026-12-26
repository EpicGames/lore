// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_proto::lore::storage::v1 as storage_v1;
use lore_proto::lore::storage::v1::storage_service_server::StorageService as StorageServiceV1;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;

use super::copy;
use super::copy::CopyResponseStream;
use super::get;
use super::get::GetResponseStream;
use super::get_metadata;
use super::get_resolved;
use super::get_resolved::GetResolvedResponseStream;
use super::mutable_compare_and_swap;
use super::mutable_load;
use super::mutable_store;
use super::put;
use super::put::PutResponseStream;
use super::put_resolved;
use super::put_resolved::PutResolvedResponseStream;
use super::query;
use super::verify;
use crate::grpc::storage_service::LoreStorageService;

#[lore_macro::async_trait_impl]
impl StorageServiceV1 for LoreStorageService {
    type GetStream = GetResponseStream;

    async fn get(
        &self,
        request: Request<Streaming<lore_proto::lore::model::v1::Address>>,
    ) -> Result<Response<Self::GetStream>, Status> {
        get::handler(
            request,
            self.immutable_store().clone(),
            self.hook_dispatcher(),
            self,
        )
        .await
    }

    type GetMetadataStream = GetResponseStream;

    async fn get_metadata(
        &self,
        request: Request<Streaming<lore_proto::lore::model::v1::Address>>,
    ) -> Result<Response<Self::GetMetadataStream>, Status> {
        get_metadata::handler(request, self.immutable_store().clone(), self).await
    }

    type GetResolvedStream = GetResolvedResponseStream;

    async fn get_resolved(
        &self,
        request: Request<Streaming<storage_v1::GetResolvedRequest>>,
    ) -> Result<Response<Self::GetResolvedStream>, Status> {
        get_resolved::handler(
            request,
            self.mutable_store().clone(),
            self.immutable_store().clone(),
            self.hook_dispatcher(),
            self,
        )
        .await
    }

    type PutResolvedStream = PutResolvedResponseStream;

    async fn put_resolved(
        &self,
        request: Request<Streaming<storage_v1::PutResolvedRequest>>,
    ) -> Result<Response<Self::PutResolvedStream>, Status> {
        put_resolved::handler(
            request,
            self.repository_authorizer(),
            self.mutable_store().clone(),
            self.immutable_store().clone(),
            self.hook_dispatcher(),
            self,
        )
        .await
    }

    type PutStream = PutResponseStream;

    async fn put(
        &self,
        request: Request<Streaming<storage_v1::PutRequest>>,
    ) -> Result<Response<Self::PutStream>, Status> {
        put::handler(
            request,
            self.repository_authorizer(),
            self.immutable_store().clone(),
            self.hook_dispatcher(),
            self,
        )
        .await
    }

    async fn query(
        &self,
        request: Request<storage_v1::QueryRequest>,
    ) -> Result<Response<storage_v1::QueryResponse>, Status> {
        query::handler(request, self.immutable_store().clone()).await
    }

    type CopyStream = CopyResponseStream;

    async fn copy(
        &self,
        request: Request<Streaming<storage_v1::CopyRequest>>,
    ) -> Result<Response<Self::CopyStream>, Status> {
        copy::handler(
            request,
            self.immutable_store().clone(),
            self.repository_authorizer().clone(),
            self.hook_dispatcher(),
            self,
        )
        .await
    }

    async fn verify(
        &self,
        request: Request<storage_v1::VerifyRequest>,
    ) -> Result<Response<storage_v1::VerifyResponse>, Status> {
        verify::handler(
            request,
            self.repository_authorizer(),
            self.local_immutable_store().clone(),
            self.immutable_store().clone(),
        )
        .await
    }

    async fn mutable_load(
        &self,
        request: Request<storage_v1::MutableLoadRequest>,
    ) -> Result<Response<storage_v1::MutableLoadResponse>, Status> {
        mutable_load::handler(request, self.mutable_store().clone()).await
    }

    async fn mutable_store(
        &self,
        request: Request<storage_v1::MutableStoreRequest>,
    ) -> Result<Response<storage_v1::MutableStoreResponse>, Status> {
        mutable_store::handler(
            request,
            self.repository_authorizer(),
            self.mutable_store().clone(),
        )
        .await
    }

    async fn mutable_compare_and_swap(
        &self,
        request: Request<storage_v1::MutableCompareAndSwapRequest>,
    ) -> Result<Response<storage_v1::MutableCompareAndSwapResponse>, Status> {
        mutable_compare_and_swap::handler(
            request,
            self.repository_authorizer(),
            self.mutable_store().clone(),
        )
        .await
    }
}
