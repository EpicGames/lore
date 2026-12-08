// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The repository administration a change of the unmergeable key takes, beside the `write` every
//! repository metadata write takes, the read-only keys no metadata write adds, changes or
//! removes, and the extension list of unmergeable files a request reads from the stored metadata.

use std::sync::Arc;

use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::repository::READ_ONLY_KEYS;
use lore_revision::metadata::repository::UNMERGEABLE;
use lore_revision::repository::RepositoryContext;
use lore_revision::unmergeable::UnmergeableExtensions;
use tonic::Extensions;
use tonic::Status;
use tracing::info;
use tracing::warn;

use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::RepositoryAdministration;
use crate::grpc::get_user_id;
use crate::grpc::no_repository_access_status;
use crate::grpc::read_repository_metadata;
use crate::grpc::repository_administration;

/// Refuses the write of `proposed` over `current` in `repository` where it changes
/// [`UNMERGEABLE`] and the caller of `extensions` isn't fully permitted by
/// [`repository_administration`], as the server refuses any write it doesn't permit, and then,
/// with `invalid_argument`, where it leaves the key holding a value that isn't text. Fully
/// permitted is a repository `owner` or `admin`, or `write` on a request without a token. The
/// caller holds `write`, which every metadata write takes first, and `proposed` holds each key
/// once ([`read_proposed_metadata`](crate::grpc::read_proposed_metadata)).
pub async fn authorize_unmergeable(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
    repository: RepositoryId,
    current: &Metadata,
    proposed: &Metadata,
) -> Result<(), Status> {
    if !changes_unmergeable(current, proposed) {
        return Ok(());
    }
    if repository_administration(authorizer, extensions, repository).await?
        != RepositoryAdministration::Permitted
    {
        info!(
            %repository,
            user_id = get_user_id(extensions),
            "Change of the unmergeable key refused"
        );
        return Err(no_repository_access_status());
    }
    UnmergeableExtensions::from_metadata(proposed)
        .map_err(|err| Status::invalid_argument(err.to_string()))?;
    Ok(())
}

/// Refuses, with `invalid_argument`, `proposed` over `current` where it adds, changes or removes
/// a key of [`READ_ONLY_KEYS`]: only a repository's creation, and its rename for the name, set
/// them. An empty `current`, as over a zero metadata pointer, lacks every key, so a `proposed` that
/// holds any is refused. Each key's first entry is compared as stored, value and type tag, whether
/// or not the tag is a known `MetadataType`.
pub fn validate_read_only_fields(current: &Metadata, proposed: &Metadata) -> Result<(), Status> {
    for key in READ_ONLY_KEYS {
        let (stored, written) = (first_entry(current, key), first_entry(proposed, key));
        if stored == written {
            continue;
        }
        let verb = match (stored, written) {
            (None, _) => "add",
            (_, None) => "remove",
            _ => "modify",
        };
        return Err(Status::invalid_argument(format!(
            "cannot {verb} read-only key '{key}'"
        )));
    }
    Ok(())
}

/// The extension list of the unmergeable files of `repository`, from one read of its stored
/// metadata. A stored value of [`UNMERGEABLE`] that isn't text reads as an empty list, so no file
/// is unmergeable by it, and is logged as a warning naming the repository.
pub async fn unmergeable_extensions(
    repository: Arc<RepositoryContext>,
) -> Result<UnmergeableExtensions, Status> {
    let id = repository.id;
    let metadata = read_repository_metadata(repository).await?;
    Ok(
        UnmergeableExtensions::from_metadata(&metadata).unwrap_or_else(|error| {
            warn!(
                repository = %id,
                %error,
                "The unmergeable key holds no text, read as an empty extension list"
            );
            UnmergeableExtensions::default()
        }),
    )
}

/// Whether `proposed` differs from `current` in the first entry of [`UNMERGEABLE`], the entry
/// [`UnmergeableExtensions::from_metadata`] reads: the key added, removed, or holding another
/// value or type tag, wherever the other keys stand.
#[lore_macro::test_pub]
fn changes_unmergeable(current: &Metadata, proposed: &Metadata) -> bool {
    first_entry(current, UNMERGEABLE) != first_entry(proposed, UNMERGEABLE)
}

/// The value and the type tag of the first entry of `metadata` under `key`.
fn first_entry<'a>(metadata: &'a Metadata, key: &str) -> Option<(&'a [u8], u32)> {
    metadata
        .entries()
        .find(|(entry, _, _)| *entry == key.as_bytes())
        .map(|(_, value, tag)| (value, tag))
}
