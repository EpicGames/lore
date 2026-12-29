// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;

use crate::errors::AddressNotFound;
use crate::errors::Cancelled;
use crate::errors::Disconnected;
use crate::errors::FileNotFound;
use crate::errors::InvalidArguments;
use crate::errors::InvalidPath;
use crate::errors::LinkNotFound;
use crate::errors::Maintenance;
use crate::errors::NoRemote;
use crate::errors::NodeNotFound;
use crate::errors::NotAuthenticated;
use crate::errors::NotAuthorized;
use crate::errors::NotConnected;
use crate::errors::NotFound;
use crate::errors::NotSupported;
use crate::errors::Oversized;
use crate::errors::PayloadNotFound;
use crate::errors::SlowDown;
use crate::errors::WriteRequired;
use crate::event;
use crate::lock::enforcement::LoreEnforcement;
use crate::lore::Hash;
use crate::metadata::Metadata;
use crate::metadata::MetadataType;
use crate::metadata::store_binary_payload;
use crate::repository;
use crate::repository::RepositoryContext;

/// The key holding the extensions whose files are unmergeable, a comma-separated list that
/// [`UnmergeableExtensions`](crate::unmergeable::UnmergeableExtensions) parses. Absent or empty,
/// no extension is unmergeable.
pub const UNMERGEABLE: &str = "unmergeable";

/// The key holding how the repository enforces locks on unmergeable files, `strict` or
/// `advisory`, as [`LoreEnforcement`] reads it.
/// Absent, it's `strict`.
pub const LOCK_ENFORCEMENT: &str = "lock-enforcement";

/// The key holding how the repository enforces the edit chains of unmergeable files, `strict` or
/// `advisory`, as [`LoreEnforcement`] reads it.
/// Absent, it's `strict`.
pub const CHAIN_ENFORCEMENT: &str = "chain-enforcement";

/// Keys that cannot be added, modified or removed via the metadata API.
pub const READ_ONLY_KEYS: &[&str] = &[
    repository::NAME,
    repository::DEFAULT_BRANCH,
    repository::DEFAULT_BRANCH_NAME,
    repository::CREATOR,
    repository::CREATED,
];

/// All built-in keys. These cannot be removed via clear, but `description`, [`UNMERGEABLE`],
/// [`LOCK_ENFORCEMENT`] and [`CHAIN_ENFORCEMENT`] can be overwritten via set.
pub const BUILT_IN_KEYS: &[&str] = &[
    repository::NAME,
    repository::DESCRIPTION,
    repository::DEFAULT_BRANCH,
    repository::DEFAULT_BRANCH_NAME,
    repository::CREATOR,
    repository::CREATED,
    UNMERGEABLE,
    LOCK_ENFORCEMENT,
    CHAIN_ENFORCEMENT,
];

#[error_set]
pub enum RepositoryMetadataError {
    Cancelled,
    InvalidArguments,
    Disconnected,
    NodeNotFound,
    LinkNotFound,
    NotFound,
    WriteRequired,
    Oversized,
    InvalidPath,
    AddressNotFound,
    PayloadNotFound,
    SlowDown,
    Maintenance,
    NotConnected,
    NoRemote,
    NotAuthenticated,
    NotAuthorized,
    NotSupported,
    FileNotFound,
}

fn is_read_only_key(key: &str) -> bool {
    READ_ONLY_KEYS.contains(&key)
}

fn is_built_in_key(key: &str) -> bool {
    BUILT_IN_KEYS.contains(&key)
}

fn validate_key(key: &str) -> Result<(), RepositoryMetadataError> {
    if key.is_empty() {
        return Err(InvalidArguments {
            reason: "metadata key cannot be empty".into(),
        }
        .into());
    }
    Ok(())
}

/// Fetch the current repository metadata hash pointer.
///
/// When `local` is false, queries the remote for the authoritative hash via the
/// `RepositoryMetadataGet` RPC and caches it locally. Falls back to the local cache if the
/// remote is unavailable. When `local` is true, reads directly from the local mutable store.
async fn fetch_metadata_hash(
    repo: Arc<RepositoryContext>,
    local: bool,
) -> Result<Hash, RepositoryMetadataError> {
    if !local
        && let Ok(remote) = repo.remote().await
        && let Ok(repository_service) = remote.repository().await
        && let Ok(hash) = repository_service.metadata_get(repo.id).await
    {
        let _ = repository::metadata_store_hash(repo.clone(), hash).await;
        return Ok(hash);
    }

    repository::metadata_hash(repo)
        .await
        .forward_any::<RepositoryMetadataError>("loading repository metadata hash")
}

/// Commit an updated metadata hash pointer to the remote via compare-and-swap.
///
/// Before calling the CAS RPC, uploads the metadata blob and the fragments of its binary values
/// that the remote lacks ([`crate::metadata::upload_metadata_fragments`]). Then calls
/// `RepositoryMetadataSet`, which validates read-only field protection and binary blob existence
/// before performing the CAS.
/// On success, updates the local cache.
async fn commit_metadata_hash(
    repo: Arc<RepositoryContext>,
    metadata: &Metadata,
    expected: Hash,
    new: Hash,
) -> Result<(), RepositoryMetadataError> {
    let remote = repo
        .remote()
        .await
        .forward::<RepositoryMetadataError>("remote connection required")?;

    // The upload and the swap below change the remote, which no dry run may.
    if crate::lore::execution_context().globals().dry_run() {
        return Ok(());
    }

    let correlation_id = crate::lore::execution_context()
        .globals()
        .correlation_id
        .to_string();
    let storage = remote
        .session(repo.id, &correlation_id)
        .await
        .forward::<RepositoryMetadataError>("connecting to storage service")?;

    crate::metadata::upload_metadata_fragments::<RepositoryMetadataError>(
        &repo,
        storage,
        remote.environment.max_query_batch(),
        metadata,
        new,
    )
    .await?;

    let repository_service = remote
        .repository()
        .await
        .forward::<RepositoryMetadataError>("connecting to repository service")?;
    let result = repository_service
        .metadata_set(repo.id, expected, new)
        .await
        .forward::<RepositoryMetadataError>("repository metadata CAS")?;

    if !result.success {
        return Err(RepositoryMetadataError::internal(
            "repository metadata was modified concurrently",
        ));
    }

    let _ = repository::metadata_store_hash(repo, new).await;
    Ok(())
}

/// The repository's metadata, read as [`fetch_metadata_hash`] finds it, or `None` where the
/// repository holds none.
pub(crate) async fn load(
    repo: Arc<RepositoryContext>,
    local: bool,
) -> Result<Option<Metadata>, RepositoryMetadataError> {
    let hash = fetch_metadata_hash(repo.clone(), local).await?;
    if hash.is_zero() {
        return Ok(None);
    }
    Metadata::deserialize(repo, hash)
        .await
        .forward::<RepositoryMetadataError>("deserializing repository metadata")
        .map(Some)
}

/// Retrieve repository metadata. If `key` is provided, emits only that key's value. If `key`
/// is `None`, emits all metadata entries.
///
/// When `local` is true, reads from the local mutable store cache without contacting the remote.
pub(crate) async fn get(
    repo: Arc<RepositoryContext>,
    key: Option<&str>,
    local: bool,
) -> Result<(), RepositoryMetadataError> {
    let Some(metadata) = load(repo, local).await? else {
        return Ok(());
    };

    if let Some(key) = key {
        event::metadata::send_keyed(&metadata, key);
    } else {
        event::metadata::send(&metadata);
    }

    Ok(())
}

/// Boxed version of [`get`] for cross-crate use.
pub fn get_boxed(
    repo: Arc<RepositoryContext>,
    key: Option<&str>,
    local: bool,
) -> crate::BoxFuture<'_, Result<(), RepositoryMetadataError>> {
    Box::pin(get(repo, key, local))
}

/// Set one or more metadata key-value pairs on the current repository. Always contacts the remote.
///
/// `keys`, `values`, and `formats` must be parallel slices of equal length. For binary values,
/// the value is treated as a file path whose contents are stored in the immutable store. A value
/// of [`LOCK_ENFORCEMENT`] or [`CHAIN_ENFORCEMENT`] other than the text `strict` or `advisory`, a
/// binary one included, is refused with [`InvalidArguments`] before anything is read or uploaded,
/// as the server refuses it ([`LoreEnforcement::from_value`]): at most two key comparisons per key.
pub(crate) async fn set(
    repo: Arc<RepositoryContext>,
    keys: &[&[u8]],
    values: &[&[u8]],
    formats: &[MetadataType],
) -> Result<(), RepositoryMetadataError> {
    if keys.len() != values.len() || keys.len() != formats.len() {
        return Err(InvalidArguments {
            reason: format!(
                "metadata requires matching keys, values, and formats (got {} keys, {} values, {} formats)",
                keys.len(),
                values.len(),
                formats.len()
            ),
        }
        .into());
    }

    for ((key_bytes, value), format) in keys.iter().zip(values).zip(formats) {
        let key = std::str::from_utf8(key_bytes).internal("invalid key encoding")?;
        validate_key(key)?;
        if is_read_only_key(key) {
            return Err(InvalidArguments {
                reason: format!("cannot set read-only key '{key}'"),
            }
            .into());
        }
        if key == LOCK_ENFORCEMENT || key == CHAIN_ENFORCEMENT {
            LoreEnforcement::from_value(key, value, *format)
                .forward::<RepositoryMetadataError>("checking an enforcement key")?;
        }
    }

    let old_hash = fetch_metadata_hash(repo.clone(), false).await?;
    let mut metadata = if old_hash.is_zero() {
        Metadata::new()
    } else {
        Metadata::deserialize(repo.clone(), old_hash)
            .await
            .forward::<RepositoryMetadataError>("deserializing repository metadata")?
    };

    for i in 0..keys.len() {
        let key = keys[i];
        let value = values[i];
        let format = formats[i];

        if format == MetadataType::Binary {
            let address = store_binary_payload::<RepositoryMetadataError>(&repo, value).await?;

            metadata
                .set_address(
                    std::str::from_utf8(key).internal("invalid key encoding")?,
                    address,
                )
                .forward::<RepositoryMetadataError>("setting binary metadata")?;
        } else {
            metadata
                .set(key, value, format)
                .forward::<RepositoryMetadataError>("setting metadata")?;
        }
    }

    let new_hash = metadata
        .serialize(repo.clone())
        .await
        .forward::<RepositoryMetadataError>("serializing repository metadata")?;

    commit_metadata_hash(repo, &metadata, old_hash, new_hash).await?;

    event::metadata::send(&metadata);

    Ok(())
}

/// Boxed version of [`set`] for cross-crate use.
pub fn set_boxed<'a>(
    repo: Arc<RepositoryContext>,
    keys: &'a [&'a [u8]],
    values: &'a [&'a [u8]],
    formats: &'a [MetadataType],
) -> crate::BoxFuture<'a, Result<(), RepositoryMetadataError>> {
    Box::pin(set(repo, keys, values, formats))
}

/// Remove metadata keys from the current repository. Always contacts the remote.
///
/// If `keys` is non-empty, removes only those keys (rejecting built-in keys). If `keys` is
/// empty, removes all non-built-in keys.
pub(crate) async fn clear(
    repo: Arc<RepositoryContext>,
    keys: &[&str],
) -> Result<(), RepositoryMetadataError> {
    for key in keys.iter() {
        if is_built_in_key(key) {
            return Err(InvalidArguments {
                reason: format!("cannot clear built-in key '{key}'"),
            }
            .into());
        }
    }

    let old_hash = fetch_metadata_hash(repo.clone(), false).await?;
    if old_hash.is_zero() {
        return Ok(());
    }

    let mut metadata = Metadata::deserialize(repo.clone(), old_hash)
        .await
        .forward::<RepositoryMetadataError>("deserializing repository metadata")?;

    if keys.is_empty() {
        let mut to_remove = vec![];
        metadata.walk(
            |key_slice: &[u8], _value_slice: &[u8], _value_type: MetadataType| {
                if let Ok(key) = std::str::from_utf8(key_slice)
                    && !is_built_in_key(key)
                {
                    to_remove.push(key.to_string());
                }
            },
        );
        for key in &to_remove {
            metadata.remove_key(key);
        }
    } else {
        for key in keys {
            metadata.remove_key(key);
        }
    }

    let new_hash = metadata
        .serialize(repo.clone())
        .await
        .forward::<RepositoryMetadataError>("serializing repository metadata")?;

    commit_metadata_hash(repo, &metadata, old_hash, new_hash).await?;

    Ok(())
}

/// Boxed version of [`clear`] for cross-crate use.
pub fn clear_boxed<'a>(
    repo: Arc<RepositoryContext>,
    keys: &'a [&'a str],
) -> crate::BoxFuture<'a, Result<(), RepositoryMetadataError>> {
    Box::pin(clear(repo, keys))
}
