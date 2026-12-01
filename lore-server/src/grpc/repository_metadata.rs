// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The repository administration a change of the unmergeable key takes, beside the `write` every
//! repository metadata write takes, and the extension list of unmergeable files a request reads
//! from the stored metadata.

use std::sync::Arc;

use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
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
/// with `invalid_argument`, where it leaves the key held more than once or holding a value that
/// isn't text. Fully permitted is a repository `owner` or `admin`, or `write` on a request
/// without a token. The caller holds `write`, which every metadata write takes first.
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
    if unmergeable_entries(proposed).nth(1).is_some() {
        return Err(Status::invalid_argument(format!(
            "the repository metadata key `{UNMERGEABLE}` is held more than once"
        )));
    }
    UnmergeableExtensions::from_metadata(proposed)
        .map_err(|err| Status::invalid_argument(err.to_string()))?;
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

/// Whether `proposed` differs from `current` in [`UNMERGEABLE`]: an entry of it added, removed, or
/// holding another value or type tag. Every entry of the key compares, in stored order, in one
/// pass, so a write that moves other keys around the key doesn't change it.
#[lore_macro::test_pub]
fn changes_unmergeable(current: &Metadata, proposed: &Metadata) -> bool {
    !unmergeable_entries(current).eq(unmergeable_entries(proposed))
}

/// The entries of `metadata` under [`UNMERGEABLE`], in stored order.
fn unmergeable_entries(metadata: &Metadata) -> impl Iterator<Item = (&[u8], &[u8], u32)> {
    metadata
        .entries()
        .filter(|(key, _, _)| *key == UNMERGEABLE.as_bytes())
}
