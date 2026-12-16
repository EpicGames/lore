// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore_base::error::NotFound;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_base::types::Scope;
use lore_base::types::ScopeId;
use lore_proto::lore::model::v1 as model_v1;
use lore_proto::lore::repository::v1 as repository_v1;
use lore_proto::lore::repository::v1::repository_service_client::RepositoryServiceClient;
use tokio_stream::StreamExt;
use tonic::Status;
use tonic::service::Interceptor;
use tonic::service::interceptor::InterceptedService;

use super::AuthnInterceptor;
use super::AuthzInterceptor;
use super::Channel;
use super::GRPCAuthRef;
use super::grpc_retry;
use super::handle_error;
use super::handle_error_as;
use crate::error::ProtocolError;
use crate::error::RepositoryRenameError;
use crate::error::ScopeRequestError;
use crate::error::repository_rename_error;
use crate::error::scope_request_error;
use crate::types::MetadataSetResult;
use crate::types::RepositoryData;
use crate::types::ScopeLookup;
use crate::types::ScopeQuery;

/// The repository service, sending the token its interceptor injects: by default the login
/// token, or the access token when one is supplied without an identity token, or a partition's
/// authorization token from [`RepositoryService::for_partition`].
#[derive(Clone)]
pub struct RepositoryService<I = AuthnInterceptor> {
    client: RepositoryServiceClient<InterceptedService<Channel, I>>,
}

impl RepositoryService {
    pub fn new(channel: Channel, auth: GRPCAuthRef) -> Self {
        let client = RepositoryServiceClient::with_interceptor(channel, AuthnInterceptor { auth });

        Self { client }
    }
}

impl RepositoryService<AuthzInterceptor> {
    /// Calls about `repository` carrying its authorization token, for a server that
    /// authorizes them from the token's claims alone.
    pub fn for_partition(channel: Channel, repository: RepositoryId, auth: GRPCAuthRef) -> Self {
        let client = RepositoryServiceClient::with_interceptor(
            channel,
            AuthzInterceptor { repository, auth },
        );

        Self { client }
    }
}

impl<I: Interceptor + Clone + Send + Sync + 'static> RepositoryService<I> {
    #[allow(clippy::too_many_arguments)]
    pub async fn create(
        &self,
        id: RepositoryId,
        name: &str,
        description: &str,
        default_branch_id: Context,
        default_branch_name: &str,
        creator: &str,
        _created: u64,
    ) -> Result<RepositoryData, ProtocolError> {
        let mut retry = grpc_retry();
        let response = loop {
            let request = repository_v1::RepositoryCreateRequest {
                id: id.into(),
                name: name.to_string(),
                description: description.to_string(),
                default_branch_id: default_branch_id.into(),
                default_branch_name: default_branch_name.to_string(),
                creator: Some(creator.to_string()),
            };

            let mut client = self.client.clone();

            match client.repository_create(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        let repository = response.repository.ok_or_else(|| {
            ProtocolError::internal("RepositoryCreate response missing repository")
        })?;
        Ok(RepositoryData {
            id: repository.id.into(),
            name: repository.name,
            metadata: repository.metadata.into(),
        })
    }

    pub async fn delete(&self, id: RepositoryId) -> Result<(), ProtocolError> {
        let mut retry = grpc_retry();
        let _response = loop {
            let request = repository_v1::RepositoryDeleteRequest { id: id.into() };

            let mut client = self.client.clone();

            match client.repository_delete(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        Ok(())
    }

    /// Renames the repository `id` to `name`, mapping the remote's answer as
    /// [`repository_rename_error`] does.
    pub async fn rename(&self, id: RepositoryId, name: &str) -> Result<(), RepositoryRenameError> {
        let mut retry = grpc_retry();
        loop {
            let request = repository_v1::RepositoryRenameRequest {
                id: id.into(),
                name: name.to_string(),
            };

            let mut client = self.client.clone();

            match client.repository_rename(request).await {
                Ok(_response) => return Ok(()),
                Err(status) => {
                    handle_error_as(&mut retry, status, |status| {
                        repository_rename_error(status, id)
                    })
                    .await?;
                }
            }
        }
    }

    pub async fn query(
        &self,
        id: Option<RepositoryId>,
        name: Option<&str>,
    ) -> Result<RepositoryData, ProtocolError> {
        if id.is_none() && name.is_none() {
            return Err(ProtocolError::internal(
                "query: No query parameters specified",
            ));
        }

        let mut retry = grpc_retry();
        let response = loop {
            let query = if let Some(id) = id {
                repository_v1::repository_get_request::Query::Id(id.into())
            } else {
                repository_v1::repository_get_request::Query::Name(
                    name.unwrap_or_default().to_string(),
                )
            };
            let request = repository_v1::RepositoryGetRequest { query: Some(query) };

            let mut client = self.client.clone();

            match client.repository_get(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        if let Some(repository) = response.repository {
            Ok(RepositoryData {
                id: repository.id.into(),
                name: repository.name,
                metadata: repository.metadata.into(),
            })
        } else {
            Err(ProtocolError::from(NotFound))
        }
    }

    pub async fn list(&self) -> Result<Vec<RepositoryData>, ProtocolError> {
        let mut retry = grpc_retry();
        let repositories = loop {
            let request = repository_v1::RepositoryListRequest { creator: None };

            let mut client = self.client.clone();

            match client.repository_list(request).await {
                Ok(response) => {
                    let mut stream = response.into_inner();
                    let mut entries: Vec<RepositoryData> = Vec::new();
                    let mut stream_err: Option<tonic::Status> = None;
                    while let Some(item) = stream.next().await {
                        match item {
                            Ok(message) => {
                                if let Some(repository) = message.repository {
                                    entries.push(RepositoryData {
                                        id: repository.id.into(),
                                        name: repository.name,
                                        metadata: repository.metadata.into(),
                                    });
                                }
                            }
                            Err(status) => {
                                stream_err = Some(status);
                                break;
                            }
                        }
                    }
                    if let Some(status) = stream_err {
                        handle_error(&mut retry, status).await?;
                        continue;
                    }
                    break entries;
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        Ok(repositories)
    }

    pub async fn metadata_get(&self, id: RepositoryId) -> Result<Hash, ProtocolError> {
        let mut retry = grpc_retry();
        let response = loop {
            let request = repository_v1::RepositoryMetadataGetRequest { id: id.into() };

            let mut client = self.client.clone();

            match client.repository_metadata_get(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        Ok(response.metadata.into())
    }

    pub async fn metadata_set(
        &self,
        id: RepositoryId,
        expected: Hash,
        new: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        let mut retry = grpc_retry();
        let response = loop {
            let request = repository_v1::RepositoryMetadataSetRequest {
                id: id.into(),
                expected: expected.into(),
                updated: new.into(),
            };

            let mut client = self.client.clone();

            match client.repository_metadata_set(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        // v1 signals CAS miss in-band: response.metadata == request.updated on hit, otherwise it is the unchanged current pointer
        let current_hash: Hash = response.metadata.into();
        let success = current_hash == new;

        Ok(MetadataSetResult {
            success,
            current_hash,
        })
    }

    /// Creates scope `id` named `name` in the repository the requests name, or restores the
    /// archived scope `id` under `name`, and answers it.
    pub async fn scope_create(&self, id: ScopeId, name: &str) -> Result<Scope, ScopeRequestError> {
        const VERB: &str = "scope create";
        let response = self
            .scope_call(VERB, |mut client| {
                let request = repository_v1::ScopeCreateRequest {
                    id: id.into(),
                    name: name.to_string(),
                };
                async move { client.scope_create(request).await }
            })
            .await?;
        scope_from_v1(response.scope, VERB)
    }

    /// The scope `query` names in the repository the requests name.
    pub async fn scope_get(&self, query: ScopeQuery<'_>) -> Result<Scope, ScopeRequestError> {
        let response = self
            .scope_lookup(|| repository_v1::ScopeGetRequest {
                query: Some(query_v1(query)),
                live_latest_count: false,
            })
            .await?;
        scope_from_v1(response.scope, SCOPE_LOOKUP)
    }

    /// The scope `query` names in the repository the requests name, with its live latest count
    /// where the remote has a causal lock store.
    pub async fn scope_get_counted(
        &self,
        query: ScopeQuery<'_>,
    ) -> Result<ScopeLookup, ScopeRequestError> {
        let response = self
            .scope_lookup(|| repository_v1::ScopeGetRequest {
                query: Some(query_v1(query)),
                live_latest_count: true,
            })
            .await?;
        Ok(ScopeLookup {
            scope: scope_from_v1(response.scope, SCOPE_LOOKUP)?,
            live_latest_count: response.live_latest_count,
        })
    }

    /// Sends the scope lookup `request` builds for each attempt, as [`Self::scope_call`] sends it.
    fn scope_lookup(
        &self,
        request: impl Fn() -> repository_v1::ScopeGetRequest,
    ) -> impl Future<Output = Result<repository_v1::ScopeGetResponse, ScopeRequestError>> {
        self.scope_call(SCOPE_LOOKUP, move |mut client| {
            let request = request();
            async move { client.scope_get(request).await }
        })
    }

    /// Renames the live scope `id` to `name`, and answers it.
    pub async fn scope_rename(&self, id: ScopeId, name: &str) -> Result<Scope, ScopeRequestError> {
        const VERB: &str = "scope rename";
        let response = self
            .scope_call(VERB, |mut client| {
                let request = repository_v1::ScopeRenameRequest {
                    id: id.into(),
                    name: name.to_string(),
                };
                async move { client.scope_rename(request).await }
            })
            .await?;
        scope_from_v1(response.scope, VERB)
    }

    /// Archives scope `id`, and answers it archived.
    pub async fn scope_archive(&self, id: ScopeId) -> Result<Scope, ScopeRequestError> {
        const VERB: &str = "scope archive";
        let response = self
            .scope_call(VERB, |mut client| {
                let request = repository_v1::ScopeArchiveRequest { id: id.into() };
                async move { client.scope_archive(request).await }
            })
            .await?;
        scope_from_v1(response.scope, VERB)
    }

    /// Purges scope `id`.
    pub async fn scope_purge(&self, id: ScopeId) -> Result<(), ScopeRequestError> {
        self.scope_call("scope purge", |mut client| {
            let request = repository_v1::ScopePurgeRequest { id: id.into() };
            async move { client.scope_purge(request).await }
        })
        .await
        .map(|_: repository_v1::ScopePurgeResponse| ())
    }

    /// The response to the unary scope request `verb` that `send` makes on a copy of the client,
    /// sent again while the remote asks for a slow down.
    async fn scope_call<R, Request, Sent>(
        &self,
        verb: &str,
        send: Request,
    ) -> Result<R, ScopeRequestError>
    where
        Request: Fn(RepositoryServiceClient<InterceptedService<Channel, I>>) -> Sent,
        Sent: Future<Output = Result<tonic::Response<R>, Status>>,
    {
        let mut retry = grpc_retry();
        loop {
            match send(self.client.clone()).await {
                Ok(response) => return Ok(response.into_inner()),
                Err(status) => slow_down_or_fail(&mut retry, status, verb).await?,
            }
        }
    }
}

/// Waits out the remote's request for a slow down that `status` carries, while `retry` allows
/// another attempt, and otherwise fails with the error of the scope request `verb`
/// ([`scope_request_error`]).
async fn slow_down_or_fail(
    retry: &mut crate::util::Retry,
    status: Status,
    verb: &str,
) -> Result<(), ScopeRequestError> {
    if status.code() == tonic::Code::ResourceExhausted && retry.wait().await {
        return Ok(());
    }
    Err(scope_request_error(status, verb))
}

/// The verb of a scope lookup in its errors.
const SCOPE_LOOKUP: &str = "scope lookup";

/// `query` as a scope lookup request carries it.
fn query_v1(query: ScopeQuery<'_>) -> repository_v1::scope_get_request::Query {
    match query {
        ScopeQuery::Id(id) => repository_v1::scope_get_request::Query::Id(id.into()),
        ScopeQuery::Name(name) => repository_v1::scope_get_request::Query::Name(name.to_string()),
    }
}

/// The scope a response to the scope request `verb` carries, which a response without one fails.
fn scope_from_v1(scope: Option<model_v1::Scope>, verb: &str) -> Result<Scope, ScopeRequestError> {
    let scope = scope.ok_or_else(|| {
        ScopeRequestError::internal(format!("the {verb} response carries no scope"))
    })?;
    Ok(Scope {
        id: ScopeId::from(&scope.id[..]),
        name: scope.name,
        creator: scope.creator,
        created: scope.created,
        archived: scope.archived,
    })
}
