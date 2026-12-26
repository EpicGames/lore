// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use serde::Serialize;

use super::ID;
use super::INSTANCE;
use super::RepositoryAccess;
use super::RepositoryContext;
use super::RepositoryContextCreationArgs;
use super::RepositoryError;
use super::create_client_memory_stores;
use super::get_dot_lore_path;
use super::read_id_from_file;
use crate::event;
use crate::instance::InstanceId;
use crate::interface::LoreString;
use crate::lore::BranchId;
use crate::lore::RepositoryId;
use crate::lore_debug;
use crate::protocol;
use crate::repository;
use crate::runtime::execution_context;

/// Descriptive data for a repository.
#[repr(C)]
#[derive(Clone, PartialEq, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema)]
#[serde(rename_all = "camelCase")]
pub struct LoreRepositoryDataEventData {
    /// Remote URL of the repository.
    pub remote_url: LoreString,
    /// Repository identifier.
    pub id: RepositoryId,
    /// Instance identifier.
    pub instance_id: InstanceId,
    /// Repository name.
    pub name: LoreString,
    /// Repository description.
    pub description: LoreString,
    /// Identifier of the default branch.
    pub default_branch: BranchId,
    /// Name of the default branch.
    pub default_branch_name: LoreString,
    /// Name of the user who created the repository.
    pub creator: LoreString,
    /// Creation time of the repository, in milliseconds since the Unix
    /// epoch.
    pub created: u64,
}

pub async fn info(repository_url: Option<&str>, identity: &str) -> Result<(), RepositoryError> {
    // Use the url of the working repo if the user didn't provide one.
    let (repository_url, instance_id) = if let Some(repository_url) = repository_url {
        (repository_url.to_owned(), InstanceId::default())
    } else {
        let execution_context = execution_context();
        let repo_path = execution_context.globals().repository_path();

        let dot_lore_path = get_dot_lore_path(std::path::Path::new(repo_path))
            .forward::<RepositoryError>("finding the Lore directory")?;
        let repo_context =
            read_id_from_file(dot_lore_path.join(ID)).internal("Invalid repository path")?;
        let instance_id = InstanceId::read_from_file(dot_lore_path.join(INSTANCE))
            .internal("Invalid repository path")?;

        let config = crate::repository::load_repository_config(repo_path)?;
        // A repository may have no remote at all. Reading that as a malformed URL sends
        // the reader looking for a typo in something they never configured, so name it
        // for what it is: there is no remote here to ask about this repository.
        let remote_url = config.remote_url.unwrap_or_default();
        if remote_url.is_empty() {
            return Err(RepositoryError::from(crate::errors::NoRemote));
        }
        (format!("{remote_url}/{repo_context}"), instance_id)
    };

    // Parse the URL
    let (remote_url, name) = repository::parse_url(&repository_url, false)?;

    let connection = protocol::connect(remote_url.as_str(), identity, RepositoryId::default())
        .await
        .forward_with::<RepositoryError, _>(|| {
            format!("Failed to connect to remote repository {remote_url}")
        })?;

    let repository_service = connection
        .repository()
        .await
        .forward_with::<RepositoryError, _>(|| {
            format!("Failed to connect to remote repository {remote_url}")
        })?;

    let data = repository_service
        .query(None, Some(name.as_str()))
        .await
        .forward::<RepositoryError>("Failed to list repositories")?;

    let (immutable_store, mutable_store) = create_client_memory_stores().await?;

    lore_debug!("Repository query returned {:?}", data);

    let remote = protocol::connect(remote_url.as_str(), identity, data.id)
        .await
        .forward_with::<RepositoryError, _>(|| {
            format!("Failed to connect to remote repository {remote_url}")
        })?;

    let repository = Arc::new(RepositoryContext::new(RepositoryContextCreationArgs {
        paths: None,
        immutable_store,
        mutable_store,
        id: data.id,
        instance_id: crate::instance::InstanceId::default(),
        remote: Ok(remote),
        filter: Arc::default(),
        filesystem_provider: None,
    }));

    let metadata = repository::metadata(repository, data.metadata)
        .await
        .forward::<RepositoryError>("Failed to load repository metadata")?;

    event::LoreEvent::RepositoryData(LoreRepositoryDataEventData {
        remote_url: remote_url.into(),
        id: data.id,
        instance_id,
        name: metadata.name.into(),
        description: metadata.description.into(),
        default_branch: metadata.default_branch,
        default_branch_name: metadata.default_branch_name.into(),
        creator: metadata.creator.into(),
        created: metadata.created,
    })
    .send();

    Ok(())
}

/// [`info`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn info_stacked_in_debug<'a>(
    repository_url: Option<&'a str>,
    identity: &'a str,
) -> impl Future<Output = Result<(), RepositoryError>> + Send + 'a {
    info(repository_url, identity)
}

/// Load repository metadata from the working repository's local store, without
/// querying the remote for it.
///
/// Opens the working repository, resolves the metadata hash from the local
/// mutable store and deserializes the repository metadata fragment from the local
/// immutable store, then emits the same [`LoreEvent::RepositoryData`] event as the
/// remote [`info`] path. Because the repository metadata fragment is among the
/// first fragments written, this is a good probe that local fragments survive
/// aggressive eviction/compaction.
pub async fn info_local() -> Result<(), RepositoryError> {
    let repo_path = execution_context().globals().repository_path().to_string();
    let repository = repository::load_and_connect(&repo_path, RepositoryAccess::ReadOnly)
        .await
        .forward::<RepositoryError>("Failed to open repository")?;
    info_local_of(repository).await
}

/// [`info_local`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn info_local_stacked_in_debug()
-> impl Future<Output = Result<(), RepositoryError>> + Send + 'static {
    info_local()
}

/// [`info_local`] on `repository`, the working repository opened for reading.
pub async fn info_local_of(repository: Arc<RepositoryContext>) -> Result<(), RepositoryError> {
    let metadata_hash = repository::metadata_hash(repository.clone())
        .await
        .forward::<RepositoryError>("Failed to load repository metadata")?;

    let metadata = repository::metadata(repository.clone(), metadata_hash)
        .await
        .forward::<RepositoryError>("Failed to load repository metadata")?;

    let remote_url = repository
        .require_path()
        .ok()
        .and_then(|path| repository::repository_remote(path.to_string_lossy()).ok())
        .unwrap_or_default();

    event::LoreEvent::RepositoryData(LoreRepositoryDataEventData {
        remote_url: remote_url.into(),
        id: repository.id,
        instance_id: repository.instance_id,
        name: metadata.name.into(),
        description: metadata.description.into(),
        default_branch: metadata.default_branch,
        default_branch_name: metadata.default_branch_name.into(),
        creator: metadata.creator.into(),
        created: metadata.created,
    })
    .send();

    Ok(())
}

/// [`info_local_of`] for cross-crate use.
#[lore_macro::stacked_in_debug]
pub extern "C" fn info_local_of_stacked_in_debug(
    repository: Arc<RepositoryContext>,
) -> impl Future<Output = Result<(), RepositoryError>> + Send + 'static {
    info_local_of(repository)
}
