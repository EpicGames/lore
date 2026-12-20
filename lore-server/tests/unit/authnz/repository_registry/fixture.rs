// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The registry stub of `repository_registry`'s tests, which the gRPC tests use too, in a module of
//! its own so a unit test binary that doesn't hold `authnz`'s tests declares it alone.

use std::sync::Arc;
use std::sync::Mutex;

use lore_proto::lore::user::v1::RepositoryListRequest;
use lore_proto::lore::user::v1::RepositoryListResponse;
use lore_proto::lore::user::v1::RepositoryRegisterRequest;
use lore_proto::lore::user::v1::RepositoryRegisterResponse;
use lore_proto::lore::user::v1::RepositoryRenameRequest;
use lore_proto::lore::user::v1::RepositoryRenameResponse;
use lore_proto::lore::user::v1::RepositoryUnregisterRequest;
use lore_proto::lore::user::v1::RepositoryUnregisterResponse;
use lore_proto::lore::user::v1::repository_registry_service_server::RepositoryRegistryService;
use lore_proto::lore::user::v1::repository_registry_service_server::RepositoryRegistryServiceServer;
use lore_server::authnz::repository_registry::*;
use lore_server::settings::AuthServiceClientSettings;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::Status;

pub(crate) const AUTH_URL: &str = "https://auth.example.com";

/// Records `RepositoryRegister`, `RepositoryUnregister` and
/// `RepositoryRename` requests with their `authorization` header, answering
/// each with `status`, `OK` when `None`.
#[derive(Default)]
pub(crate) struct Registry {
    status: Option<Status>,
    pub(crate) registers: Mutex<Vec<(RepositoryRegisterRequest, Option<String>)>>,
    pub(crate) unregisters: Mutex<Vec<(RepositoryUnregisterRequest, Option<String>)>>,
    pub(crate) renames: Mutex<Vec<(RepositoryRenameRequest, Option<String>)>>,
}

fn authorization<T>(request: &tonic::Request<T>) -> Option<String> {
    request
        .metadata()
        .get("authorization")
        .map(|value| value.to_str().unwrap().to_string())
}

impl Registry {
    fn answer<T: Default>(&self) -> Result<tonic::Response<T>, Status> {
        match &self.status {
            None => Ok(tonic::Response::new(T::default())),
            Some(status) => Err(status.clone()),
        }
    }
}

#[tonic::async_trait]
impl RepositoryRegistryService for Registry {
    type RepositoryListStream = tokio_stream::Empty<Result<RepositoryListResponse, Status>>;

    async fn repository_list(
        &self,
        _request: tonic::Request<RepositoryListRequest>,
    ) -> Result<tonic::Response<Self::RepositoryListStream>, Status> {
        Err(Status::unimplemented("not under test"))
    }

    async fn repository_register(
        &self,
        request: tonic::Request<RepositoryRegisterRequest>,
    ) -> Result<tonic::Response<RepositoryRegisterResponse>, Status> {
        let authorization = authorization(&request);
        self.registers
            .lock()
            .unwrap()
            .push((request.into_inner(), authorization));
        self.answer()
    }

    async fn repository_unregister(
        &self,
        request: tonic::Request<RepositoryUnregisterRequest>,
    ) -> Result<tonic::Response<RepositoryUnregisterResponse>, Status> {
        let authorization = authorization(&request);
        self.unregisters
            .lock()
            .unwrap()
            .push((request.into_inner(), authorization));
        self.answer()
    }

    async fn repository_rename(
        &self,
        request: tonic::Request<RepositoryRenameRequest>,
    ) -> Result<tonic::Response<RepositoryRenameResponse>, Status> {
        let authorization = authorization(&request);
        self.renames
            .lock()
            .unwrap()
            .push((request.into_inner(), authorization));
        self.answer()
    }
}

pub(crate) async fn serve(status: Option<Status>) -> (RepositoryRegistry, Arc<Registry>) {
    let stub = Arc::new(Registry {
        status,
        ..Registry::default()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service = stub.clone();
    lore_base::lore_spawn!(async move {
        tonic::transport::Server::builder()
            .add_service(RepositoryRegistryServiceServer::from_arc(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
    });
    let registry = repository_registry(
        Some(AUTH_URL),
        Some(&format!("http://{address}")),
        &AuthServiceClientSettings::DEFAULT,
    )
    .expect("a registry for well-formed URLs");
    (registry, stub)
}
