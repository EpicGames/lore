// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use async_trait::async_trait;
use lore_base::lore_debug;
use lore_base::types::RepositoryId;
use lore_proto::lore::user::v1::User;
use lore_proto::lore::user::v1::UserFindRequest;
use lore_proto::lore::user::v1::UserGetRequest;
use lore_proto::lore::user::v1::user_find_request::Query;
use lore_proto::lore::user::v1::user_service_client::UserServiceClient;
use tonic::metadata::Ascii;
use tonic::metadata::MetadataValue;

use super::ucs_auth::authorized;
use super::ucs_auth::bearer;
use super::ucs_auth::on_shared_channel;
use crate::error::ProtocolError;
use crate::grpc::CorrelationInterceptor;
use crate::traits::UserService;
use crate::types::ResolvedUser;

pub struct UserServiceV1;

type Client = UserServiceClient<
    tonic::codegen::InterceptedService<tonic::transport::Channel, CorrelationInterceptor>,
>;

fn client(channel: tonic::transport::Channel) -> Client {
    UserServiceClient::with_interceptor(channel, CorrelationInterceptor)
}

fn resolved(user: User) -> ResolvedUser {
    let user_name = if user.display_name.is_empty() {
        user.username
    } else {
        user.display_name
    };
    ResolvedUser {
        user_id: user.id,
        user_name,
    }
}

async fn find(
    mut client: Client,
    bearer: &MetadataValue<Ascii>,
    repository: RepositoryId,
    query: Query,
) -> Result<Vec<User>, tonic::Status> {
    let request = authorized(
        UserFindRequest {
            partition: repository.into(),
            query: Some(query),
        },
        bearer,
    );
    Ok(client.user_find(request).await?.into_inner().user)
}

#[async_trait]
impl UserService for UserServiceV1 {
    async fn get_user_info(
        &self,
        user_url: &str,
        authz_token: &str,
        repository: RepositoryId,
        user_ids: &[String],
        _correlation_id: &str,
    ) -> Result<Vec<ResolvedUser>, ProtocolError> {
        let bearer = bearer(authz_token)?;
        let users = on_shared_channel(user_url, |channel| async {
            let request = authorized(
                UserGetRequest {
                    partition: repository.into(),
                    id: user_ids.to_vec(),
                },
                &bearer,
            );
            Ok(client(channel).user_get(request).await?.into_inner().user)
        })
        .await?;
        Ok(users.into_iter().map(resolved).collect())
    }

    /// Several matches resolve to `None`, so a display-name collision never
    /// picks a person.
    async fn get_user_id(
        &self,
        user_url: &str,
        authz_token: &str,
        repository: RepositoryId,
        display_name: &str,
        _correlation_id: &str,
    ) -> Result<Option<ResolvedUser>, ProtocolError> {
        let bearer = bearer(authz_token)?;
        let queries: [fn(String) -> Query; 2] = [Query::Username, Query::DisplayName];
        for query in queries {
            let mut users = on_shared_channel(user_url, |channel| {
                find(
                    client(channel),
                    &bearer,
                    repository,
                    query(display_name.to_string()),
                )
            })
            .await?;
            match users.len() {
                0 => {}
                1 => return Ok(users.pop().map(resolved)),
                _ => {
                    let candidates: Vec<&str> = users.iter().map(|u| u.id.as_str()).collect();
                    lore_debug!(
                        "{display_name} matches several users ({}), resolving to none",
                        candidates.join(", ")
                    );
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }
}
