// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use async_trait::async_trait;
use lore_proto::lock;
use lore_proto::lock::forwarded_lock_service_client::ForwardedLockServiceClient as ProtoForwardedLockServiceClient;
use tonic::Request;
use tonic::transport::Channel;

use crate::grpc::forwarded_requests::ForwardedRequestResult;
use crate::grpc::forwarded_requests::classify_forwarded_result;

#[async_trait]
pub trait ForwardedLockServiceClient: Send + Sync {
    async fn query(
        &mut self,
        request: Request<lock::QueryRequest>,
    ) -> ForwardedRequestResult<lock::QueryResponse>;

    async fn lock(
        &mut self,
        request: Request<lock::LockRequest>,
    ) -> ForwardedRequestResult<lock::LockResponse>;

    async fn status(
        &mut self,
        request: Request<lock::StatusRequest>,
    ) -> ForwardedRequestResult<lock::StatusResponse>;

    async fn unlock(
        &mut self,
        request: Request<lock::ForwardedUnlockRequest>,
    ) -> ForwardedRequestResult<lock::UnlockResponse>;
}

pub struct GrpcForwardedLockServiceClient {
    client: ProtoForwardedLockServiceClient<Channel>,
}

impl GrpcForwardedLockServiceClient {
    pub fn new(channel: Channel) -> Self {
        // The origin re-encodes the response under its own
        // `lock_service.general.max_encoding_message_size`, which is what bounds
        // what its client receives. tonic's 4 MiB decode default would otherwise
        // refuse a query result the origin is configured to serve.
        let client =
            ProtoForwardedLockServiceClient::new(channel).max_decoding_message_size(usize::MAX);
        Self { client }
    }
}

#[lore_macro::async_trait_impl]
impl ForwardedLockServiceClient for GrpcForwardedLockServiceClient {
    async fn query(
        &mut self,
        request: Request<lock::QueryRequest>,
    ) -> ForwardedRequestResult<lock::QueryResponse> {
        classify_forwarded_result(self.client.query(request).await)
    }

    async fn lock(
        &mut self,
        request: Request<lock::LockRequest>,
    ) -> ForwardedRequestResult<lock::LockResponse> {
        classify_forwarded_result(self.client.lock(request).await)
    }

    async fn status(
        &mut self,
        request: Request<lock::StatusRequest>,
    ) -> ForwardedRequestResult<lock::StatusResponse> {
        classify_forwarded_result(self.client.status(request).await)
    }

    async fn unlock(
        &mut self,
        request: Request<lock::ForwardedUnlockRequest>,
    ) -> ForwardedRequestResult<lock::UnlockResponse> {
        classify_forwarded_result(self.client.unlock(request).await)
    }
}
