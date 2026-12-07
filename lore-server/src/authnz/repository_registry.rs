// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::fmt;

use lore_base::types::RepositoryId;
use lore_proto::lore::error::v1::ErrorReason;
use lore_proto::lore::user::v1::RepositoryRegisterRequest;
use lore_proto::lore::user::v1::RepositoryRenameRequest;
use lore_proto::lore::user::v1::RepositoryUnregisterRequest;
use lore_proto::rebac::CreateResourceRequest;
use lore_proto::rebac::DeleteResourceRequest;
use tonic::Code;
use tonic::Status;
use tonic::transport::Channel;
use tonic_types::StatusExt;
use tracing::info;

use super::auth::auth_service_channel;
use super::auth::repository_registry_client;
use super::common::create_request_with_authorization;
use super::rebac::RebacApiClient;
use super::rebac::RebacClientHelper;
use crate::grpc::ServerResultExt;
use crate::grpc::warn_error_to_status;
use crate::settings::AuthServiceClientSettings;

/// Which service the server registers the repositories it creates, renames
/// and deletes with, so that the directory answering the repository catalog
/// learns of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistrySelection {
    Unregistered,
    /// `RebacApi.CreateResource` / `DeleteResource` at this `auth_url`.
    AuthService(String),
    /// `lore.user.v1.RepositoryRegistryService.RepositoryRegister` /
    /// `RepositoryUnregister` / `RepositoryRename` at this `user_url`.
    UserService(String),
}

/// `user_url` if set, else `auth_url` if set, else no registration: the rule
/// the client picks its user directory by and the catalog its mode.
pub fn select_repository_registry(
    auth_url: Option<&str>,
    user_url: Option<&str>,
) -> RegistrySelection {
    // An empty `user_url` counts as unset, as it does for the client and the
    // catalog.
    match (user_url.filter(|url| !url.is_empty()), auth_url) {
        (Some(user_url), _) => RegistrySelection::UserService(user_url.to_string()),
        (None, Some(auth_url)) => RegistrySelection::AuthService(auth_url.to_string()),
        (None, None) => RegistrySelection::Unregistered,
    }
}

/// Creates the registry [`select_repository_registry`] picks for this
/// configuration, with its channel made but not yet dialed.
pub fn repository_registry(
    auth_url: Option<&str>,
    user_url: Option<&str>,
    client: &AuthServiceClientSettings,
) -> Result<RepositoryRegistry, Status> {
    let selection = select_repository_registry(auth_url, user_url);
    info!("Repository registry: {selection}");
    Ok(match selection {
        RegistrySelection::Unregistered => RepositoryRegistry::Unregistered,
        RegistrySelection::AuthService(url) => {
            RepositoryRegistry::AuthService(auth_service_channel(&url, "rebac service", client)?)
        }
        RegistrySelection::UserService(url) => RepositoryRegistry::UserService(
            auth_service_channel(&url, "repository registry", client)?,
        ),
    })
}

#[derive(Clone, Debug)]
pub enum RepositoryRegistry {
    Unregistered,
    /// A channel to `RebacApi` at `auth_url`.
    AuthService(Channel),
    /// A channel to `lore.user.v1.RepositoryRegistryService` at `user_url`.
    UserService(Channel),
}

impl RepositoryRegistry {
    /// Registers a repository the server is about to create. Called before
    /// the repository is stored, so a refusal leaves no repository behind.
    pub async fn add(
        &self,
        authorization: Option<String>,
        repository_id: RepositoryId,
        name: &str,
    ) -> Result<(), Status> {
        match self {
            Self::Unregistered => Ok(()),
            Self::AuthService(channel) => {
                let client = Box::new(RebacClientHelper::new(channel.clone()));
                repository_create_auth_resource(client, authorization, repository_id, name).await
            }
            Self::UserService(channel) => {
                info!("Repository register {repository_id} with name {name}");
                let mut client = repository_registry_client(channel.clone());
                let request = create_request_with_authorization(
                    RepositoryRegisterRequest {
                        id: repository_id.into(),
                        name: name.to_string(),
                    },
                    authorization,
                )?;
                match client.repository_register(request).await {
                    // A repeated register under the same name answers `OK`, so
                    // `ALREADY_EXISTS` is the repository registered under another name.
                    Err(err) if err.code() == Code::AlreadyExists => {
                        info!(auth_error = ?err, requested_repo_id = %repository_id, "Repository registered under another name");
                        Err(Status::already_exists(format!(
                            "Repository {repository_id} is registered under another name than {name}"
                        )))
                    }
                    result => add_outcome(
                        result.map(drop),
                        repository_id,
                        name,
                        "name",
                        "repository registry RepositoryRegister",
                    ),
                }
            }
        }
    }

    /// Unregisters a repository the server is deleting. Called before the
    /// repository's records are removed.
    pub async fn remove(
        &self,
        authorization: Option<String>,
        repository_id: RepositoryId,
    ) -> Result<(), Status> {
        match self {
            Self::Unregistered => Ok(()),
            Self::AuthService(channel) => {
                info!("Repository delete auth resource for {repository_id}");
                let mut client = RebacClientHelper::new(channel.clone());
                let request = create_request_with_authorization(
                    DeleteResourceRequest {
                        resource_id: format!("urc-{repository_id}"),
                    },
                    authorization,
                )?;
                remove_outcome(
                    client.delete_resource(request).await.map(drop),
                    "auth delete_resource",
                )
            }
            Self::UserService(channel) => {
                info!("Repository unregister {repository_id}");
                let mut client = repository_registry_client(channel.clone());
                let request = create_request_with_authorization(
                    RepositoryUnregisterRequest {
                        id: repository_id.into(),
                    },
                    authorization,
                )?;
                remove_outcome(
                    client.repository_unregister(request).await.map(drop),
                    "repository registry RepositoryUnregister",
                )
            }
        }
    }

    /// Records the new name of a repository the server is renaming. Called
    /// before the server changes the name, so a refusal leaves the name
    /// unchanged. With `AuthService`, answers `UNIMPLEMENTED` without a call:
    /// `RebacApi` has no rename operation.
    pub async fn rename(
        &self,
        authorization: Option<String>,
        repository_id: RepositoryId,
        name: &str,
    ) -> Result<(), Status> {
        match self {
            Self::Unregistered => Ok(()),
            Self::AuthService(_) => Err(Status::unimplemented(
                "The repository registry RebacApi cannot rename repositories",
            )),
            Self::UserService(channel) => {
                info!(requested_repo_id = %repository_id, requested_name = name, "Repository rename");
                let mut client = repository_registry_client(channel.clone());
                let request = create_request_with_authorization(
                    RepositoryRenameRequest {
                        id: repository_id.into(),
                        name: name.to_string(),
                    },
                    authorization,
                )?;
                rename_outcome(
                    client.repository_rename(request).await.map(drop),
                    repository_id,
                    name,
                )
            }
        }
    }
}

impl fmt::Display for RegistrySelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unregistered => f.write_str("none"),
            Self::AuthService(url) => write!(f, "RebacApi({url})"),
            Self::UserService(url) => write!(f, "RepositoryRegistryService({url})"),
        }
    }
}

#[lore_macro::test_pub]
async fn repository_create_auth_resource(
    mut client: Box<dyn RebacApiClient + Send + Sync>,
    authorization: Option<String>,
    repository_id: RepositoryId,
    name: &str,
) -> Result<(), Status> {
    info!(
        "Repository create auth resource for {} with name {}",
        repository_id, name
    );

    let request = create_request_with_authorization(
        CreateResourceRequest {
            resource_id: format!("urc-{repository_id}"),
            resource_name: String::from(name),
        },
        authorization,
    )?;

    add_outcome(
        client.create_resource(request).await.map(drop),
        repository_id,
        name,
        "resource_name",
        "auth create_resource",
    )
}

const LORE_ERROR_DOMAIN: &str = "lore.error.v1";
const LORE_ERROR_FIELD_KEY: &str = "field";

/// `RebacApi` answers a rejected name with the same `ErrorInfo`, naming its own
/// request field, though its proto, which is frozen, does not document it.
fn is_invalid_name(err: &Status, name_field: &str) -> bool {
    err.code() == Code::InvalidArgument
        && err.get_error_details().error_info().is_some_and(|info| {
            info.domain == LORE_ERROR_DOMAIN
                && ErrorReason::from_str_name(&info.reason).is_some()
                && info
                    .metadata
                    .get(LORE_ERROR_FIELD_KEY)
                    .is_some_and(|field| field == name_field)
        })
}

/// What a registration's answer means for the create. A repository already
/// registered continues the create, so a retried create succeeds.
#[lore_macro::test_pub]
fn add_outcome(
    result: Result<(), Status>,
    repository_id: RepositoryId,
    name: &str,
    name_field: &str,
    rpc: &str,
) -> Result<(), Status> {
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.code() == Code::AlreadyExists => {
            info!(auth_error = ?err, requested_repo_id = %repository_id, "Repository already registered, continuing");
            Ok(())
        }
        Err(err) if err.code() == Code::PermissionDenied => {
            info!(?err, "Repository registration failed - permission denied");
            Err(Status::permission_denied(
                "Failed to create repository, permission denied",
            ))
        }
        Err(err) if err.code() == Code::Unauthenticated => {
            info!(?err, "Repository registration failed - unauthenticated");
            Err(Status::unauthenticated(
                "Failed to create repository, reauthenticate",
            ))
        }
        Err(err) if err.code() == Code::NotFound => {
            // there is an issue with misbehaving clients who create external Auth resources but don't check
            // for a success response before calling RepositoryCreate (which in turn depends on those external
            // resources). Doing so results in Auth Service returning a NotFound error that should effectively be bubbled up
            // to the client
            info!(auth_error = ?err, "Repository registration failed because of Auth 'NotFound'");
            Err(Status::failed_precondition(
                "A required Auth entity was not found",
            ))
            // todo(plockhart): Once auth service supports Richer Error Model, change to look for an error code
        }
        Err(err) if is_invalid_name(&err, name_field) => {
            info!(auth_error = ?err, requested_name = name, "Repository registration failed - invalid name");
            Err(Status::invalid_argument(format!(
                "Invalid repository name: {}",
                err.message()
            )))
        }
        Err(err) => Err(warn_error_to_status(&err, |err| {
            Status::internal(format!("Failed to call {rpc}: {err}"))
        })),
    }
}

#[lore_macro::test_pub]
fn remove_outcome(result: Result<(), Status>, rpc: &str) -> Result<(), Status> {
    result.warn_map_err(|err| match err.code() {
        Code::PermissionDenied => Status::permission_denied("Delete resource denied"),
        Code::Unauthenticated => {
            Status::unauthenticated("Delete resource failed - unauthenticated")
        }
        _ => Status::internal(format!("Failed to call {rpc}: {err}")),
    })
}

/// What the registry's answer to `RepositoryRename` means for the rename.
/// `PERMISSION_DENIED`, `UNAUTHENTICATED`, `NOT_FOUND` and an
/// `INVALID_ARGUMENT` naming `name` map to the codes they map to for a create.
#[lore_macro::test_pub]
fn rename_outcome(
    result: Result<(), Status>,
    repository_id: RepositoryId,
    name: &str,
) -> Result<(), Status> {
    match result {
        Ok(()) => Ok(()),
        Err(err) if err.code() == Code::AlreadyExists => {
            info!(registry_error = ?err, requested_repo_id = %repository_id, requested_name = name, "Repository rename refused - name not allowed");
            Err(Status::already_exists(format!(
                "The repository registry does not allow the name {name} for repository {repository_id}"
            )))
        }
        Err(err) if err.code() == Code::PermissionDenied => {
            info!(registry_error = ?err, "Repository rename failed - permission denied");
            Err(Status::permission_denied(
                "Failed to rename repository, permission denied",
            ))
        }
        Err(err) if err.code() == Code::Unauthenticated => {
            info!(registry_error = ?err, "Repository rename failed - unauthenticated");
            Err(Status::unauthenticated(
                "Failed to rename repository, reauthenticate",
            ))
        }
        Err(err) if err.code() == Code::NotFound => {
            info!(registry_error = ?err, requested_repo_id = %repository_id, "Repository rename failed - unknown to the registry");
            Err(Status::failed_precondition(format!(
                "The repository registry does not know repository {repository_id}"
            )))
        }
        Err(err) if err.code() == Code::Unimplemented => {
            info!(registry_error = ?err, "Repository rename failed - registry has no rename");
            Err(Status::unimplemented(
                "The repository registry cannot rename repositories",
            ))
        }
        Err(err) if is_invalid_name(&err, "name") => {
            info!(registry_error = ?err, requested_name = name, "Repository rename failed - invalid name");
            Err(Status::invalid_argument(format!(
                "Invalid repository name: {}",
                err.message()
            )))
        }
        Err(err) => Err(warn_error_to_status(&err, |err| {
            Status::internal(format!(
                "Failed to call repository registry RepositoryRename: {err}"
            ))
        })),
    }
}
