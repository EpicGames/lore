// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The repository administration a change of the `unmergeable`, `lock-enforcement` or
//! `chain-enforcement` key takes, beside the `write` every repository metadata write takes, the
//! read-only keys no metadata write adds, changes or removes, and the lock policy a request reads
//! from the stored metadata.

use std::sync::Arc;

use lore_revision::lock::enforcement::LoreEnforcement;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::Metadata;
use lore_revision::metadata::MetadataError;
use lore_revision::metadata::repository::CHAIN_ENFORCEMENT;
use lore_revision::metadata::repository::LOCK_ENFORCEMENT;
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

/// The repository metadata keys whose change takes repository administration, each with the check
/// of the value a write leaves it holding: the extension list of unmergeable files, and the
/// enforcement of each axis of the lock policy.
const ADMINISTERED_KEYS: [(&str, ValueCheck); 3] = [
    (UNMERGEABLE, validate_unmergeable),
    (LOCK_ENFORCEMENT, validate_enforcement),
    (CHAIN_ENFORCEMENT, validate_enforcement),
];

/// The check of the value a metadata write leaves a key of [`ADMINISTERED_KEYS`] holding, given
/// the key.
type ValueCheck = fn(&Metadata, &str) -> Result<(), MetadataError>;

/// Refuses the write of `proposed` over `current` in `repository` where it changes
/// [`UNMERGEABLE`], [`LOCK_ENFORCEMENT`] or [`CHAIN_ENFORCEMENT`] and the caller of `extensions`
/// isn't fully permitted by [`repository_administration`], as the server refuses any write it
/// doesn't permit, and then, with `invalid_argument`, where it leaves a key it changes holding a
/// value that key's check refuses. Fully permitted is a repository `owner` or `admin`, or `write`
/// on a request without a token. The caller holds `write`, which every metadata write takes
/// first, and `proposed` holds each key once
/// ([`read_proposed_metadata`](crate::grpc::read_proposed_metadata)). A write that changes none of
/// the keys costs one scan of each blob ([`changed_keys`]) and no call to the authorizer.
pub async fn authorize_administered_keys(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
    repository: RepositoryId,
    current: &Metadata,
    proposed: &Metadata,
) -> Result<(), Status> {
    let changed = changed_keys(current, proposed);
    let Some(first) = changed.iter().position(|&changed| changed) else {
        return Ok(());
    };
    if repository_administration(authorizer, extensions, repository).await?
        != RepositoryAdministration::Permitted
    {
        info!(
            %repository,
            user_id = get_user_id(extensions),
            key = ADMINISTERED_KEYS[first].0,
            "Change of a repository metadata key that takes administration refused"
        );
        return Err(no_repository_access_status());
    }
    for ((key, validate), _) in ADMINISTERED_KEYS
        .iter()
        .zip(changed)
        .filter(|(_, changed)| *changed)
    {
        validate(proposed, key).map_err(|err| Status::invalid_argument(err.to_string()))?;
    }
    Ok(())
}

/// Refuses an [`UNMERGEABLE`] value that isn't text, as [`UnmergeableExtensions::from_metadata`]
/// does.
fn validate_unmergeable(metadata: &Metadata, _key: &str) -> Result<(), MetadataError> {
    UnmergeableExtensions::from_metadata(metadata).map(drop)
}

/// Refuses a value of the enforcement key `key` that [`LoreEnforcement::from_metadata`] refuses.
fn validate_enforcement(metadata: &Metadata, key: &str) -> Result<(), MetadataError> {
    LoreEnforcement::from_metadata(metadata, key).map(drop)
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

/// What a request reads of a repository's lock policy: the extension list of its unmergeable
/// files and the enforcement of each axis.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LockPolicy {
    /// The extension list of the repository's unmergeable files.
    pub extensions: UnmergeableExtensions,
    /// How the repository enforces locks on unmergeable files ([`LOCK_ENFORCEMENT`]).
    pub lock: LoreEnforcement,
    /// How the repository enforces the edit chains of unmergeable files ([`CHAIN_ENFORCEMENT`]).
    pub chain: LoreEnforcement,
}

/// The lock policy of `repository`, from one read of its stored metadata and one scan of its
/// entries for the three keys ([`Metadata::find_typed_each`]). A stored value of [`UNMERGEABLE`] that isn't
/// text reads as an empty list, so no file is unmergeable by it, and an enforcement value that is
/// neither `strict` nor `advisory` reads as strict, each logged as a warning naming the
/// repository. Reading the enforcement keys allocates only for a value it refuses.
pub async fn lock_policy(repository: Arc<RepositoryContext>) -> Result<LockPolicy, Status> {
    let id = repository.id;
    let metadata = read_repository_metadata(repository).await?;
    let [unmergeable, lock, chain] =
        metadata.find_typed_each(&[UNMERGEABLE, LOCK_ENFORCEMENT, CHAIN_ENFORCEMENT]);
    let extensions = UnmergeableExtensions::from_entry(unmergeable).unwrap_or_else(|error| {
        warn!(
            repository = %id,
            %error,
            "The unmergeable key holds no text, read as an empty extension list"
        );
        UnmergeableExtensions::default()
    });
    let refused = |error: MetadataError| {
        warn!(
            repository = %id,
            %error,
            "An enforcement key holds an unknown value, read as strict"
        );
    };
    Ok(LockPolicy {
        extensions,
        lock: LoreEnforcement::from_entry_or_strict(LOCK_ENFORCEMENT, lock, refused),
        chain: LoreEnforcement::from_entry_or_strict(CHAIN_ENFORCEMENT, chain, refused),
    })
}

/// For each key of [`ADMINISTERED_KEYS`], in its order, whether `proposed` differs from `current`
/// in the key's first entry, the entry [`Metadata::find_typed`] reads: the key added, removed, or
/// holding another value or type tag, wherever the other keys stand. One scan of each blob
/// ([`Metadata::first_entries`]), with no allocation.
#[lore_macro::test_pub]
fn changed_keys(current: &Metadata, proposed: &Metadata) -> [bool; ADMINISTERED_KEYS.len()] {
    let keys = ADMINISTERED_KEYS.map(|(key, _)| key);
    let (stored, written) = (current.first_entries(&keys), proposed.first_entries(&keys));
    std::array::from_fn(|at| stored[at] != written[at])
}

/// The value and the type tag of the first entry of `metadata` under `key`.
fn first_entry<'a>(metadata: &'a Metadata, key: &str) -> Option<(&'a [u8], u32)> {
    let [entry] = metadata.first_entries(&[key]);
    entry
}
