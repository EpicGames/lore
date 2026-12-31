// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_error_set::prelude::*;
use lore_transport::ProtocolError;

use crate::branch;
use crate::errors::AddressNotFound;
use crate::errors::BranchNotFound;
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
use crate::immutable;
use crate::lore::Address;
use crate::lore::BranchId;
use crate::lore::Hash;
use crate::metadata::Metadata;
use crate::metadata::MetadataType;
use crate::metadata::store_binary_payload;
use crate::repository::RepositoryContext;

/// Keys that cannot be modified or removed via the branch metadata API.
pub const READ_ONLY_KEYS: &[&str] = &[
    branch::ID,
    branch::NAME,
    branch::CATEGORY,
    branch::CREATOR,
    branch::CREATED,
    branch::RESTORED,
    branch::ARCHIVED,
    branch::RESTORING,
    branch::RELEASED,
    branch::STACK,
    branch::PARENT_DEPRECATED,
    branch::BRANCH_POINT_DEPRECATED,
    branch::SCOPE,
];

/// The read-only keys no metadata write may add either: those archives and restores write, which
/// decide what a later archive or restore of the branch does, and the branch's scope, which only
/// its creation and, in an instance's local metadata, its first push write.
pub const NEVER_ADDED_KEYS: &[&str] = &[
    branch::RESTORED,
    branch::ARCHIVED,
    branch::RESTORING,
    branch::RELEASED,
    branch::SCOPE,
];

/// All built-in keys. These cannot be removed via clear, but `protect` can be overwritten
/// via set.
pub const BUILT_IN_KEYS: &[&str] = &[
    branch::ID,
    branch::NAME,
    branch::CATEGORY,
    branch::CREATOR,
    branch::CREATED,
    branch::RESTORED,
    branch::ARCHIVED,
    branch::RESTORING,
    branch::RELEASED,
    branch::PROTECT,
    branch::STACK,
    branch::PARENT_DEPRECATED,
    branch::BRANCH_POINT_DEPRECATED,
    branch::SCOPE,
];

#[error_set]
pub enum BranchMetadataError {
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

fn validate_key(key: &str) -> Result<(), BranchMetadataError> {
    if key.is_empty() {
        return Err(InvalidArguments {
            reason: "metadata key cannot be empty".into(),
        }
        .into());
    }
    Ok(())
}

/// Fetch the current branch metadata hash pointer.
///
/// When `local` is false, queries the remote for the authoritative hash via the
/// `BranchMetadataGet` RPC and caches it locally (`branch::cache_remote_metadata`). Falls back to
/// the local cache if the remote is unavailable. When `local` is true, reads directly from the
/// local mutable store.
async fn fetch_metadata_hash(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
    local: bool,
) -> Result<Hash, BranchMetadataError> {
    if !local && let Ok(hash) = remote_metadata_hash(repo.clone(), branch).await {
        return Ok(hash);
    }

    branch::metadata_hash(repo, branch)
        .await
        .forward_any::<BranchMetadataError>("loading branch metadata hash")
}

/// The metadata hash of `branch` as the remote's `BranchMetadataGet` answers it, cached in the
/// local store (`branch::cache_remote_metadata`), with no fallback to the local store: a failure
/// to reach the remote or to read from it fails with that failure's error, and a remote that holds
/// no such branch fails as `BranchNotFound`.
pub(crate) async fn remote_metadata_hash(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
) -> Result<Hash, branch::BranchError> {
    let hash = uncached_remote_metadata_hash(&repo, branch).await?;
    let _ = branch::cache_remote_metadata(repo, branch, hash).await;
    Ok(hash)
}

/// [`remote_metadata_hash`], leaving the local store as it is.
pub(crate) async fn uncached_remote_metadata_hash(
    repo: &RepositoryContext,
    branch: BranchId,
) -> Result<Hash, branch::BranchError> {
    let remote = repo
        .remote()
        .await
        .forward::<branch::BranchError>("connecting to the remote")?;
    let revision_service = remote
        .revision(repo.id)
        .await
        .forward::<branch::BranchError>("connecting to the remote revision service")?;
    match revision_service.branch_metadata_get(branch).await {
        Ok(hash) => Ok(hash),
        Err(ProtocolError::NotFound(_)) => Err(BranchNotFound {
            branch: branch.to_string(),
        }
        .into()),
        Err(err) => Err(err.forward::<branch::BranchError>("reading the remote branch metadata")),
    }
}

/// The first of `addresses` the remote lacks, from one existence query on the storage session of
/// `repository`, and `None` where the remote holds them all. No addresses answer `None` before any
/// remote check, so a context without a remote fails with [`NoRemote`] only given addresses.
///
/// The session is the one `immutable::resolve_session` gives, over
/// `RepositoryContext::session_pool`.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
pub fn first_missing_remote<'a>(
    repository: &'a Arc<RepositoryContext>,
    addresses: &'a [Address],
) -> impl Future<Output = Result<Option<Address>, BranchMetadataError>> + 'a {
    async move {
        if addresses.is_empty() {
            return Ok(None);
        }
        let storage = immutable::resolve_session(repository)
            .ok_or_else(|| BranchMetadataError::from(NoRemote))?;
        let missing = immutable::missing_remote(&storage, addresses)
            .await
            .forward::<BranchMetadataError>("querying the remote for the addresses it lacks")?;
        Ok(missing.first().copied())
    }
}

/// Commit an updated metadata hash pointer to the remote via compare-and-swap.
///
/// Before calling the CAS RPC, uploads the metadata blob and the fragments of its binary values
/// that the remote lacks ([`crate::metadata::upload_metadata_fragments`]). Then calls
/// `BranchMetadataSet`, which validates read-only field protection and binary blob existence before
/// performing the CAS.
/// On success, updates the local cache (`branch::cache_remote_metadata`).
async fn commit_metadata_hash(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
    metadata: &Metadata,
    expected: Hash,
    new: Hash,
) -> Result<(), BranchMetadataError> {
    let remote = repo
        .remote()
        .await
        .forward::<BranchMetadataError>("remote connection required")?;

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
        .forward::<BranchMetadataError>("connecting to storage service")?;

    crate::metadata::upload_metadata_fragments::<BranchMetadataError>(
        &repo,
        storage,
        remote.environment.max_query_batch(),
        metadata,
        new,
    )
    .await?;

    let revision_service = remote
        .revision(repo.id)
        .await
        .forward::<BranchMetadataError>("connecting to revision service")?;
    let result = revision_service
        .branch_metadata_set(branch, expected, new)
        .await
        .forward::<BranchMetadataError>("branch metadata CAS")?;

    if !result.success {
        return Err(BranchMetadataError::internal(
            "branch metadata was modified concurrently",
        ));
    }

    let _ = branch::cache_remote_metadata(repo, branch, new).await;
    Ok(())
}

/// Retrieve branch metadata. If `key` is provided, emits only that key's value. If `key`
/// is `None`, emits all metadata entries.
///
/// When `local` is true, reads from the local mutable store cache without contacting the remote.
pub(crate) async fn get(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
    key: Option<&str>,
    local: bool,
) -> Result<(), BranchMetadataError> {
    let hash = fetch_metadata_hash(repo.clone(), branch, local).await?;
    if hash.is_zero() {
        return Ok(());
    }

    let metadata = Metadata::deserialize(repo, hash)
        .await
        .forward::<BranchMetadataError>("deserializing branch metadata")?;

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
    branch: BranchId,
    key: Option<&str>,
    local: bool,
) -> crate::BoxFuture<'_, Result<(), BranchMetadataError>> {
    Box::pin(get(repo, branch, key, local))
}

/// Set one or more metadata key-value pairs on the branch metadata. Always contacts the remote.
///
/// `keys`, `values`, and `formats` must be parallel slices of equal length. For binary values,
/// the value is treated as a file path whose contents are stored in the immutable store.
pub(crate) async fn set(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
    keys: &[&[u8]],
    values: &[&[u8]],
    formats: &[MetadataType],
) -> Result<(), BranchMetadataError> {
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

    for key_bytes in keys.iter() {
        let key = std::str::from_utf8(key_bytes).internal("invalid key encoding")?;
        validate_key(key)?;
        if is_read_only_key(key) {
            return Err(InvalidArguments {
                reason: format!("cannot set read-only key '{key}'"),
            }
            .into());
        }
    }

    let old_hash = fetch_metadata_hash(repo.clone(), branch, false).await?;
    let mut metadata = if old_hash.is_zero() {
        Metadata::new()
    } else {
        Metadata::deserialize(repo.clone(), old_hash)
            .await
            .forward::<BranchMetadataError>("deserializing branch metadata")?
    };

    for i in 0..keys.len() {
        let key = keys[i];
        let value = values[i];
        let format = formats[i];

        if format == MetadataType::Binary {
            let address = store_binary_payload::<BranchMetadataError>(&repo, value).await?;

            metadata
                .set_address(
                    std::str::from_utf8(key).internal("invalid key encoding")?,
                    address,
                )
                .forward::<BranchMetadataError>("setting binary metadata")?;
        } else {
            metadata
                .set(key, value, format)
                .forward::<BranchMetadataError>("setting metadata")?;
        }
    }

    let new_hash = metadata
        .serialize(repo.clone())
        .await
        .forward::<BranchMetadataError>("serializing branch metadata")?;

    commit_metadata_hash(repo, branch, &metadata, old_hash, new_hash).await?;

    event::metadata::send(&metadata);

    Ok(())
}

/// Boxed version of [`set`] for cross-crate use.
pub fn set_boxed<'a>(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
    keys: &'a [&'a [u8]],
    values: &'a [&'a [u8]],
    formats: &'a [MetadataType],
) -> crate::BoxFuture<'a, Result<(), BranchMetadataError>> {
    Box::pin(set(repo, branch, keys, values, formats))
}

/// Remove metadata keys from the branch metadata. Always contacts the remote.
///
/// If `keys` is non-empty, removes only those keys (rejecting built-in keys). If `keys` is
/// empty, removes all non-built-in keys.
pub(crate) async fn clear(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
    keys: &[&str],
) -> Result<(), BranchMetadataError> {
    for key in keys.iter() {
        if is_built_in_key(key) {
            return Err(InvalidArguments {
                reason: format!("cannot clear built-in key '{key}'"),
            }
            .into());
        }
    }

    let old_hash = fetch_metadata_hash(repo.clone(), branch, false).await?;
    if old_hash.is_zero() {
        return Ok(());
    }

    let mut metadata = Metadata::deserialize(repo.clone(), old_hash)
        .await
        .forward::<BranchMetadataError>("deserializing branch metadata")?;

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
        .forward::<BranchMetadataError>("serializing branch metadata")?;

    commit_metadata_hash(repo, branch, &metadata, old_hash, new_hash).await?;

    Ok(())
}

/// Boxed version of [`clear`] for cross-crate use.
pub fn clear_boxed<'a>(
    repo: Arc<RepositoryContext>,
    branch: BranchId,
    keys: &'a [&'a str],
) -> crate::BoxFuture<'a, Result<(), BranchMetadataError>> {
    Box::pin(clear(repo, branch, keys))
}
