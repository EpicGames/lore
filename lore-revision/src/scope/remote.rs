// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The scope requests an instance sends to its remote. The remote writes every scope, and an
//! instance stores none.

use std::str::FromStr;
use std::sync::Arc;

use lore_error_set::prelude::*;
use lore_transport::Repository;
use lore_transport::ScopeLookup;
use lore_transport::ScopeQuery;
use serde::Serialize;

use super::Scope;
use super::ScopeError;
use super::ScopeId;
use super::check_name;
use super::default_scope_id;
use crate::errors::InvalidArguments;
use crate::event::LoreEvent;
use crate::interface::LoreString;
use crate::repository::RepositoryContext;
use crate::runtime::execution_context;
use crate::util::serde::u8_as_bool;

/// Event data reported for a scope.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreScopeEventData {
    /// Scope ID.
    pub id: ScopeId,
    /// Scope name, empty for an archived scope.
    pub name: LoreString,
    /// Identifier of the user who created the scope, empty for the default scope, for a purged
    /// scope and in a dry run.
    pub creator: LoreString,
    /// Creation time of the scope, in milliseconds since the Unix epoch, zero for the default
    /// scope, for a purged scope and in a dry run.
    pub created: u64,
    /// Set when the scope has been archived.
    #[serde(with = "u8_as_bool")]
    pub archived: u8,
}

impl From<Scope> for LoreScopeEventData {
    fn from(scope: Scope) -> Self {
        Self {
            id: scope.id,
            name: scope.name.into(),
            creator: scope.creator.into(),
            created: scope.created,
            archived: u8::from(scope.archived),
        }
    }
}

/// Event data reported for the live latest count of a scope.
#[repr(C)]
#[derive(
    Clone, PartialEq, Debug, Serialize, bitcode::Encode, bitcode::Decode, lore_macro::WireSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct LoreScopeLiveLatestEventData {
    /// Scope ID.
    pub id: ScopeId,
    /// How many latest entries, tombstones and pending marks the remote's lock store holds for the
    /// scope.
    pub count: u64,
}

/// The repository service of the remote of `repository`.
async fn service(repository: &RepositoryContext) -> Result<Arc<dyn Repository>, ScopeError> {
    repository
        .remote()
        .await
        .forward::<ScopeError>("connecting to the remote")?
        .repository()
        .await
        .forward::<ScopeError>("connecting to the remote repository service")
}

/// The scope ID `text` names. Text that isn't the hexadecimal form of a non-zero 16-byte ID fails
/// with [`InvalidArguments`].
fn parse_id(text: &str) -> Result<ScopeId, ScopeError> {
    match ScopeId::from_str(text) {
        Ok(id) if !id.is_zero() => Ok(id),
        _ => Err(ScopeError::from(InvalidArguments {
            reason: format!("{text:?} is not a scope ID"),
        })),
    }
}

/// The ID of the scope of `repository` that `text` names for a rename, an archive or a create, as
/// [`parse_id`] reads it. The default scope, which takes none of them, fails with
/// [`InvalidArguments`].
fn lifecycle_id(repository: &RepositoryContext, text: &str) -> Result<ScopeId, ScopeError> {
    not_default(repository, parse_id(text)?)
}

/// `id`, where it isn't the default scope of `repository`. The default scope, which takes no
/// lifecycle write, fails with [`InvalidArguments`].
fn not_default(repository: &RepositoryContext, id: ScopeId) -> Result<ScopeId, ScopeError> {
    if id == default_scope_id(repository.id) {
        return Err(ScopeError::from(InvalidArguments {
            reason: "the default scope can't be renamed, archived, purged or created with its ID"
                .to_string(),
        }));
    }
    Ok(id)
}

/// Whether the command is a dry run, which checks a scope write's arguments and sends
/// [`LoreEvent`]s built from them, writing nothing.
fn dry_run() -> bool {
    execution_context().globals().dry_run()
}

/// The scope a write of scope `id` under `name` leaves, as a dry run and a purge report it.
fn requested(id: ScopeId, name: &str, archived: bool) -> LoreScopeEventData {
    LoreScopeEventData {
        id,
        name: name.into(),
        creator: LoreString::default(),
        created: 0,
        archived: u8::from(archived),
    }
}

/// Creates a scope named `name` in the repository of `repository`, under the ID `id` names, or a
/// new ID where `id` is empty, and sends [`LoreEvent::ScopeCreate`] with the scope the remote
/// answers. The remote restores an archived scope `id` names under `name`, as it restores an
/// archived branch a create names. A name a scope can't take, an ID that isn't valid and the
/// default scope's ID fail with [`InvalidArguments`] before any request.
pub async fn create(
    repository: Arc<RepositoryContext>,
    name: &str,
    id: &str,
) -> Result<(), ScopeError> {
    check_name(name)?;
    let id = if id.is_empty() {
        ScopeId::from(uuid::Uuid::now_v7())
    } else {
        lifecycle_id(&repository, id)?
    };
    if dry_run() {
        LoreEvent::ScopeCreate(requested(id, name, false)).send();
        return Ok(());
    }
    let scope = service(&repository)
        .await?
        .scope_create(repository.id, id, name)
        .await
        .forward::<ScopeError>("creating the scope")?;
    LoreEvent::ScopeCreate(scope.into()).send();
    Ok(())
}

/// The scope `id` of the repository of `repository`, live or archived. A scope the remote doesn't
/// hold fails with `NotFound`.
pub async fn get(repository: &RepositoryContext, id: ScopeId) -> Result<Scope, ScopeError> {
    lookup(repository, ScopeQuery::Id(id)).await
}

/// The scope of the repository of `repository` that `scope` names ([`query`]). A scope the remote
/// doesn't hold fails with `NotFound`.
pub async fn resolve(repository: &RepositoryContext, scope: &str) -> Result<Scope, ScopeError> {
    lookup(repository, query(scope)).await
}

/// The query of the scope `scope` names: by its ID, which names an archived scope too, or
/// otherwise by its name, which names a live scope only. A scope name can't take the form of an ID
/// ([`check_name`]), so the two never meet.
fn query(scope: &str) -> ScopeQuery<'_> {
    match parse_id(scope) {
        Ok(id) => ScopeQuery::Id(id),
        Err(_) => ScopeQuery::Name(scope),
    }
}

/// The scope `query` names in the repository of `repository`.
async fn lookup(
    repository: &RepositoryContext,
    query: ScopeQuery<'_>,
) -> Result<Scope, ScopeError> {
    service(repository)
        .await?
        .scope_get(repository.id, query)
        .await
        .forward::<ScopeError>("looking up the scope")
}

/// The scope `query` names in the repository of `repository`, with its live latest count where
/// the remote reports one.
async fn lookup_counted(
    repository: &RepositoryContext,
    query: ScopeQuery<'_>,
) -> Result<ScopeLookup, ScopeError> {
    service(repository)
        .await?
        .scope_get_counted(repository.id, query)
        .await
        .forward::<ScopeError>("looking up the scope")
}

/// Sends [`LoreEvent::ScopeInfo`] with the scope `scope` names ([`query`]), then
/// [`LoreEvent::ScopeLiveLatest`] with its live latest count where the remote reports one. A scope
/// the remote doesn't hold fails with `NotFound`.
pub async fn info(repository: Arc<RepositoryContext>, scope: &str) -> Result<(), ScopeError> {
    let ScopeLookup {
        scope,
        live_latest_count,
    } = lookup_counted(&repository, query(scope)).await?;
    let id = scope.id;
    LoreEvent::ScopeInfo(scope.into()).send();
    if let Some(count) = live_latest_count {
        LoreEvent::ScopeLiveLatest(LoreScopeLiveLatestEventData { id, count }).send();
    }
    Ok(())
}

/// Renames the live scope `id` to `name`, and sends [`LoreEvent::ScopeRename`] with the renamed
/// scope. An ID or a name that isn't valid, and the default scope's ID, fail with
/// [`InvalidArguments`] before any request.
pub async fn rename(
    repository: Arc<RepositoryContext>,
    id: &str,
    name: &str,
) -> Result<(), ScopeError> {
    let id = lifecycle_id(&repository, id)?;
    check_name(name)?;
    if dry_run() {
        LoreEvent::ScopeRename(requested(id, name, false)).send();
        return Ok(());
    }
    let scope = service(&repository)
        .await?
        .scope_rename(repository.id, id, name)
        .await
        .forward::<ScopeError>("renaming the scope")?;
    LoreEvent::ScopeRename(scope.into()).send();
    Ok(())
}

/// Archives scope `id`, and sends [`LoreEvent::ScopeArchive`] with the archived scope. An ID that
/// isn't valid, and the default scope's ID, fail with [`InvalidArguments`] before any request.
pub async fn archive(repository: Arc<RepositoryContext>, id: &str) -> Result<(), ScopeError> {
    let id = lifecycle_id(&repository, id)?;
    if dry_run() {
        LoreEvent::ScopeArchive(requested(id, "", true)).send();
        return Ok(());
    }
    let scope = service(&repository)
        .await?
        .scope_archive(repository.id, id)
        .await
        .forward::<ScopeError>("archiving the scope")?;
    LoreEvent::ScopeArchive(scope.into()).send();
    Ok(())
}

/// Purges the scope `scope` names, by its ID, or by the name of a live scope, which a lookup
/// resolves to its ID first, and sends [`LoreEvent::ScopePurge`] with the purged scope's ID. The
/// remote removes the scope's record, its name and every entry its lock store holds in its scope
/// index for it, and refuses a scope a live branch is in. The default scope fails with
/// [`InvalidArguments`] before any write.
pub async fn purge(repository: Arc<RepositoryContext>, scope: &str) -> Result<(), ScopeError> {
    let id = match parse_id(scope) {
        Ok(id) => id,
        Err(_) => lookup(&repository, ScopeQuery::Name(scope)).await?.id,
    };
    let id = not_default(&repository, id)?;
    if !dry_run() {
        service(&repository)
            .await?
            .scope_purge(repository.id, id)
            .await
            .forward::<ScopeError>("purging the scope")?;
    }
    LoreEvent::ScopePurge(requested(id, "", true)).send();
    Ok(())
}
