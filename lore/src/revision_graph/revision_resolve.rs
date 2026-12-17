// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_revision_graph_revision_resolve`: resolve a revision identifier at each location a call
//! consults, the remote first.
//!
//! Each location that holds the revision reports one revision record, with the revision's
//! number and the branch its metadata names, and each location ends with its location complete
//! event. [`resolve_cached_at`] resolves an identifier at the remote, storing what it reads there
//! in the local store, and [`resolve_at`] in the local store. [`latest_at`] reads a branch's latest
//! revision at one location, and [`revision_record_at`] the number and branch of a revision a hash
//! names.

use std::sync::Arc;

use futures::FutureExt;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::Partition;
use lore_error_set::prelude::*;
use lore_macro::LoreArgs;
use lore_revision::branch;
use lore_revision::find;
use lore_revision::find::LineRevision;
use lore_revision::find::NumberWalk;
use lore_revision::find::StateMiss;
use lore_revision::immutable::read_options_from_repository;
use lore_revision::interface::LoreBranchLocation;
use lore_revision::metadata::Metadata;
use lore_revision::protocol::RemoteEndpoint;
use lore_revision::repository::RepositoryContext;
use lore_storage::options::ReadOptions;
use lore_transport::Revision;
use lore_transport::RevisionListIdentifier;
use lore_transport::RevisionListResponse;

use crate::call_delegation::dispatch_call;
use crate::interface::LoreEventCallback;
use crate::interface::LoreGlobalArgs;
use crate::revision_graph::LoreRevisionIdentifier;
use crate::revision_graph::RevisionForm;
use crate::revision_graph::RevisionGraphError;
use crate::revision_graph::call::revision_graph_call;
use crate::revision_graph::locations::CallOutcome;
use crate::revision_graph::locations::LocationAnswer;
use crate::revision_graph::locations::LocationMiss;
use crate::revision_graph::locations::local_read_context;
use crate::revision_graph::locations::locations;
use crate::revision_graph::locations::remote_cached_context;
use crate::revision_graph::locations::revision_service;
use crate::revision_graph::record::emit_location_complete;
use crate::revision_graph::record::emit_revision;
use crate::storage::handle::LoreStore;
use crate::storage::store::PerCallFlags;
use crate::storage::store::StoreInternal;

/// Arguments for `lore_revision_graph_revision_resolve`.
#[repr(C)]
#[derive(
    Clone,
    Debug,
    Default,
    PartialEq,
    LoreArgs,
    bitcode::Encode,
    bitcode::Decode,
    lore_macro::WireSchema,
)]
#[handler(revision_resolve_impl)]
pub struct LoreRevisionGraphRevisionResolveArgs {
    /// Caller-chosen id echoed back in every event this surface defines for the call. Separate
    /// from `globals.correlation_id`.
    pub id: u64,
    /// Open storage handle the call reaches the repository through
    pub store: LoreStore,
    /// Repository the revision is resolved in
    pub repository: Partition,
    /// The revision to resolve
    pub revision: LoreRevisionIdentifier,
}

/// A revision one location resolves.
#[lore_macro::test_pub]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// The revision's hash.
    pub hash: Hash,
    /// The revision's number.
    pub number: u64,
    /// The branch the revision's metadata names, zero where the location doesn't record one.
    pub branch: BranchId,
}

impl Resolved {
    /// The revision `start` names, on `branch`.
    fn of(start: &LineRevision, branch: BranchId) -> Self {
        Self {
            hash: start.revision,
            number: start.number,
            branch,
        }
    }
}

/// Resolve a revision at each location the call consults.
pub fn revision_resolve(
    globals: LoreGlobalArgs,
    args: LoreRevisionGraphRevisionResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    dispatch_call(globals, args, callback, revision_resolve_impl)
}

fn revision_resolve_impl(
    globals: LoreGlobalArgs,
    args: LoreRevisionGraphRevisionResolveArgs,
    callback: LoreEventCallback,
) -> impl Future<Output = i32> {
    let per_call = PerCallFlags::from_globals(&globals);
    revision_graph_call(
        globals,
        callback,
        args.store,
        args,
        revision_resolve,
        async move |store, args| {
            let form = args.revision.form()?;
            let locations = locations(&store, per_call)?;
            let mut outcome = CallOutcome::default();
            if let Some(remote) = locations.remote() {
                let answer = resolve_remote(&store, args.repository, remote, form).await;
                report(args.id, LoreBranchLocation::Remote, &answer);
                outcome.add(answer);
            }
            if locations.local() {
                let answer = resolve_at(&local_read_context(&store, args.repository), form).await;
                report(args.id, LoreBranchLocation::Local, &answer);
                outcome.add(answer);
            }
            outcome.finish(|miss| miss.error(form))
        },
    )
}

/// Resolves `form` with [`resolve_cached_at`] at the remote that `remote`, the storage handle's
/// endpoint, reaches, through its [`remote_cached_context`] and the remote's revision service
/// reached over the context's connection.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn resolve_remote<'a>(
    store: &'a StoreInternal,
    repository: Partition,
    remote: &'a Arc<RemoteEndpoint>,
    form: RevisionForm,
) -> impl Future<Output = LocationAnswer<Resolved>> + 'a {
    async move {
        let cached = remote_cached_context(store, repository, remote).await?;
        let service = revision_service(&cached).await?;
        resolve_cached_at(&cached, &service, form).await
    }
}

/// Resolves `form` at the remote as [`resolve_cached_start`] does, with the branch the revision's
/// metadata names, read from the local store where it holds the metadata.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// Those of [`resolve_cached_start`], and a failed or corrupt read of the metadata.
#[allow(clippy::manual_async_fn)]
fn resolve_cached_at<'a>(
    cached: &'a Arc<RepositoryContext>,
    service: &'a Arc<dyn Revision>,
    form: RevisionForm,
) -> impl Future<Output = LocationAnswer<Resolved>> + 'a {
    async move {
        let start = match resolve_cached_start(cached, service, form).await? {
            Ok(start) => start,
            Err(miss) => return Ok(Err(miss)),
        };
        let branch = revision_branch(cached.clone(), start.metadata).await?;
        Ok(Ok(Resolved::of(&start, branch)))
    }
}

/// Resolves `form` at the remote, given the remote's revision service `service`, through `cached`,
/// the remote's caching context ([`remote_cached_context`]), which stores in the local store what
/// the resolve reads from the remote. Answers the revision as its state records it.
///
/// A hash names its revision where the remote holds its state, which is read from the remote
/// alone and stored again where the local store holds it. The latest revision of a branch is the
/// one the remote's record of the branch names, and its state is read from the local store where
/// it holds it. A revision number names the revision the remote's revision list holds with it
/// ([`find::listed_revision`]), whose page is stored, each state where it is its revision's own
/// ([`find::cache_revision_list_states`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed or corrupt read, a failed request, a remote list item labelled the number without a
/// state of its own with that number, and a latest revision that is not a revision state.
#[allow(clippy::manual_async_fn)]
pub(crate) fn resolve_cached_start<'a>(
    cached: &'a Arc<RepositoryContext>,
    service: &'a Arc<dyn Revision>,
    form: RevisionForm,
) -> impl Future<Output = LocationAnswer<LineRevision>> + 'a {
    async move {
        match form {
            RevisionForm::Hash(hash) => {
                let options = read_options_from_repository(cached).no_local();
                Ok(state_start(cached, hash, options)
                    .await?
                    .ok()
                    .ok_or(LocationMiss::RevisionNotFound))
            }
            RevisionForm::Latest(branch) => latest_start(cached, Some(service), branch).await,
            RevisionForm::Number(branch, number) => {
                let Some(page) = listed_page(service, branch, number).await? else {
                    return Ok(Err(unlisted_miss(cached, service, branch).await?));
                };
                let listed = find::listed_revision(&page.items, number)
                    .forward_any::<RevisionGraphError>("reading the listed revision")?;
                Box::pin(find::cache_revision_list_states(
                    cached.clone(),
                    &page.items,
                ))
                .await;
                Ok(listed.ok_or(LocationMiss::RevisionNotFound))
            }
        }
    }
}

/// Sends the revision record of `answer`, the answer of `location`, where the location resolved
/// the revision, then the location's complete event.
fn report(id: u64, location: LoreBranchLocation, answer: &LocationAnswer<Resolved>) {
    let records = match answer {
        Ok(Ok(resolved)) => emit_revision(
            id,
            location,
            resolved.hash,
            resolved.number,
            resolved.branch,
        ),
        _ => 0,
    };
    emit_location_complete(id, location, records, answer);
}

/// Resolves `form` in the local store, which `ctx` reads strictly ([`local_read_context`]).
///
/// The latest revision of a branch is the one [`latest_record`] reads. A revision number names the
/// revision a walk of the line from the local latest finds ([`find::revision_by_number_local`]); a
/// walk that reaches a state the store lacks finds none. A hash names its revision. A revision's
/// number and branch are read as [`state_record`] reads them, except for a revision a number
/// names, whose metadata hash the walk read from its state.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed or corrupt read, a latest revision or a walked parent that is not a revision state,
/// and a cancel of the call during a walk, which fails as cancelled.
#[allow(clippy::manual_async_fn)]
pub(crate) fn resolve_at(
    ctx: &Arc<RepositoryContext>,
    form: RevisionForm,
) -> impl Future<Output = LocationAnswer<Resolved>> + '_ {
    async move {
        let (hash, record) = match form {
            RevisionForm::Hash(hash) => (hash, revision_record_at(ctx, hash).await?),
            RevisionForm::Latest(branch) => return latest_record(ctx, branch).await,
            RevisionForm::Number(branch, number) => {
                let (hash, metadata) = match numbered_at(ctx, None, branch, number).await? {
                    Ok(numbered) => numbered,
                    Err(miss) => return Ok(Err(miss)),
                };
                let branch = revision_branch(ctx.clone(), metadata).await?;
                (hash, Some((number, branch)))
            }
        };
        Ok(record
            .map(|(number, branch)| Resolved {
                hash,
                number,
                branch,
            })
            .ok_or(LocationMiss::RevisionNotFound))
    }
}

/// The latest revision of `branch` at one location, as [`latest_start`] reads it, with its number
/// and the branch its metadata names ([`revision_branch`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// Those of [`latest_start`], and a failed or corrupt read of the metadata.
#[allow(clippy::manual_async_fn)]
fn latest_record(
    ctx: &Arc<RepositoryContext>,
    branch: BranchId,
) -> impl Future<Output = LocationAnswer<Resolved>> + '_ {
    async move {
        let start = match latest_start(ctx, None, branch).await? {
            Ok(start) => start,
            Err(miss) => return Ok(Err(miss)),
        };
        let branch = revision_branch(ctx.clone(), start.metadata).await?;
        Ok(Ok(Resolved::of(&start, branch)))
    }
}

/// The latest revision of `branch` at one location, as [`latest_at`] reads it through `ctx` given
/// the remote's revision service `service`, if any, as its state records it, read as
/// [`state_start`] reads it with the options `ctx` gives its reads. A latest whose state the
/// location doesn't hold is [`LocationMiss::RevisionNotFound`].
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed read or request, and a latest revision that is not a revision state.
#[allow(clippy::manual_async_fn)]
fn latest_start<'a>(
    ctx: &'a Arc<RepositoryContext>,
    service: Option<&'a Arc<dyn Revision>>,
    branch: BranchId,
) -> impl Future<Output = LocationAnswer<LineRevision>> + 'a {
    async move {
        let hash = match latest_at(ctx, service, branch).await? {
            Ok(latest) => latest,
            Err(miss) => return Ok(Err(miss)),
        };
        match state_start(ctx, hash, read_options_from_repository(ctx)).await? {
            Ok(start) => Ok(Ok(start)),
            Err(StateMiss::Missing) => Ok(Err(LocationMiss::RevisionNotFound)),
            Err(StateMiss::NotAState) => Err(RevisionGraphError::internal(format!(
                "the latest revision {hash} is not a revision state"
            ))),
        }
    }
}

/// The number and branch of `revision`, a hash an identifier names, at the location `ctx` reads, as
/// [`state_record`] reads them. `None` where the location holds no state under the hash, a blob
/// of any size that is not a revision state included, since an identifier can name any blob.
///
/// # Errors
///
/// A failed or corrupt read.
#[inline]
pub(crate) fn revision_record_at(
    ctx: &Arc<RepositoryContext>,
    revision: Hash,
) -> impl Future<Output = Result<Option<(u64, BranchId)>, RevisionGraphError>> + '_ {
    state_record(ctx, revision).map(|read| read.map(Result::ok))
}

/// The number and branch of `revision` at the location `ctx` reads, with the state read as
/// [`state_start`] reads it with the options `ctx` gives its reads, or why the location holds no
/// state under it: the number its state records, and the branch its metadata names
/// ([`revision_branch`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed or corrupt read.
#[allow(clippy::manual_async_fn)]
fn state_record(
    ctx: &Arc<RepositoryContext>,
    revision: Hash,
) -> impl Future<Output = Result<Result<(u64, BranchId), StateMiss>, RevisionGraphError>> + '_ {
    async move {
        let start = match state_start(ctx, revision, read_options_from_repository(ctx)).await? {
            Ok(start) => start,
            Err(miss) => return Ok(Err(miss)),
        };
        let branch = revision_branch(ctx.clone(), start.metadata).await?;
        Ok(Ok((start.number, branch)))
    }
}

/// `revision` as its state records it, at the location `ctx` reads, with the state read with
/// `options`, or why the location holds no state under it ([`find::revision_state`]). A blob
/// larger than a revision state, whose read the state's size refuses with `Oversized`, is
/// [`StateMiss::NotAState`], as a blob without the state's magic is.
///
/// # Errors
///
/// A failed or corrupt read.
#[inline]
fn state_start(
    ctx: &Arc<RepositoryContext>,
    revision: Hash,
    options: ReadOptions,
) -> impl Future<Output = Result<Result<LineRevision, StateMiss>, RevisionGraphError>> + '_ {
    find::revision_state(ctx, revision, options).map(move |read| match read {
        Ok(Ok(state)) => Ok(Ok(LineRevision::of(revision, &state))),
        Ok(Err(miss)) => Ok(Err(miss)),
        Err(err) if err.is_oversized() => Ok(Err(StateMiss::NotAState)),
        Err(err) => Err(err).forward_any::<RevisionGraphError>("reading the revision's state"),
    })
}

/// The branch the revision metadata blob `metadata` names, read through `ctx`. Zero where the blob
/// names none, and where the location doesn't hold it, as the local store holds the state of a
/// revision cached from the remote's revision list without its metadata.
///
/// # Errors
///
/// A failed or corrupt read.
fn revision_branch(
    ctx: Arc<RepositoryContext>,
    metadata: Hash,
) -> impl Future<Output = Result<BranchId, RevisionGraphError>> {
    Metadata::deserialize(ctx, metadata).map(|read| match read {
        Ok(metadata) => Ok(metadata.get_branch().unwrap_or_default()),
        Err(err) if err.is_address_not_found() => Ok(BranchId::default()),
        Err(err) => Err(err).forward_any::<RevisionGraphError>("reading the revision's metadata"),
    })
}

/// The latest revision of `branch` at one location: at the remote, given its revision service
/// `service`, the latest its record of the branch names, and otherwise the local store's, read
/// through `ctx`. [`LocationMiss::RevisionNotFound`] for a branch the location holds without a
/// latest revision: in the local store, one with metadata and no latest.
/// [`LocationMiss::BranchNotFound`] for a branch the location doesn't hold: in the local store, one
/// with neither.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed read or request.
#[allow(clippy::manual_async_fn)]
pub(crate) fn latest_at<'a>(
    ctx: &'a Arc<RepositoryContext>,
    service: Option<&'a Arc<dyn Revision>>,
    branch: BranchId,
) -> impl Future<Output = LocationAnswer<Hash>> + 'a {
    async move {
        let Some(service) = service else {
            if let Some(latest) = branch::mutable_value(ctx.clone(), branch::LATEST, branch)
                .await
                .forward_any::<RevisionGraphError>("loading the latest revision")?
            {
                return Ok(Ok(latest));
            }
            let metadata = branch::mutable_value(ctx.clone(), branch::METADATA, branch)
                .await
                .forward_any::<RevisionGraphError>("loading the metadata key")?;
            return Ok(Err(match metadata {
                Some(_) => LocationMiss::RevisionNotFound,
                None => LocationMiss::BranchNotFound,
            }));
        };
        match service.branch_query(Some(branch), None).await {
            Ok(record) if record.latest.is_zero() => Ok(Err(LocationMiss::RevisionNotFound)),
            Ok(record) => Ok(Ok(record.latest)),
            Err(err) if err.is_not_found() => Ok(Err(LocationMiss::BranchNotFound)),
            Err(err) => Err(err).forward_any::<RevisionGraphError>("querying the remote's branch"),
        }
    }
}

/// The revision numbered `number` on `branch` at one location, and the hash of its metadata: at
/// the remote, given its revision service `service`, the one its revision list holds with that
/// number, as [`find::listed_revision`] reads it, and otherwise the one a walk of the line from the
/// local latest finds ([`find::revision_by_number_local`]), where a state the store lacks ends the
/// walk without one, since the local answer counts a block the store doesn't hold as absent. A list
/// that answers `NotFound` is a miss, as [`unlisted_miss`] tells it.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// # Errors
///
/// A failed or corrupt read, a failed request, a list item labelled the number without a state of
/// its own with that number, a walked parent that is not a revision state, and a cancel of the
/// call during the walk, which fails as cancelled.
#[allow(clippy::manual_async_fn)]
pub(crate) fn numbered_at<'a>(
    ctx: &'a Arc<RepositoryContext>,
    service: Option<&'a Arc<dyn Revision>>,
    branch: BranchId,
    number: u64,
) -> impl Future<Output = LocationAnswer<(Hash, Hash)>> + 'a {
    async move {
        let Some(remote_service) = service else {
            let latest = match latest_at(ctx, None, branch).await? {
                Ok(latest) => latest,
                Err(miss) => return Ok(Err(miss)),
            };
            let walk = find::revision_by_number_local(ctx, latest, number)
                .await
                .forward_any::<RevisionGraphError>("walking the local latest's line")?;
            return Ok(match walk {
                NumberWalk::Found { revision, metadata } => Ok((revision, metadata)),
                NumberWalk::Absent | NumberWalk::Missing(_) => Err(LocationMiss::RevisionNotFound),
            });
        };
        if let Some(listed) = listed_at(remote_service, branch, number).await? {
            return Ok(listed.ok_or(LocationMiss::RevisionNotFound));
        }
        Ok(Err(unlisted_miss(ctx, remote_service, branch).await?))
    }
}

/// Why the remote holds no revision of `branch` with a number its revision list answers
/// `NotFound` for, through `ctx` and the remote's revision service `service`: the miss of the
/// branch's [`latest_at`] where the remote doesn't hold the branch, and otherwise
/// [`LocationMiss::RevisionNotFound`]. Lore Server answers a list `NotFound` both for a branch it
/// doesn't hold and for a number it can't resolve.
///
/// # Errors
///
/// A failed request.
async fn unlisted_miss(
    ctx: &Arc<RepositoryContext>,
    service: &Arc<dyn Revision>,
    branch: BranchId,
) -> Result<LocationMiss, RevisionGraphError> {
    Ok(match latest_at(ctx, Some(service), branch).await? {
        Err(LocationMiss::BranchNotFound) => LocationMiss::BranchNotFound,
        _ => LocationMiss::RevisionNotFound,
    })
}

/// The revision the remote's revision list for `branch` numbers `number`, and the hash of its
/// metadata, through the remote's revision service `service`, as [`find::listed_revision`] reads
/// the page that holds it: `Some` of the page's answer, `None` within it for a page that lists no
/// revision with that number. `None` where the list answers `NotFound`, which Lore Server answers
/// both for a branch it doesn't hold and for a number it can't resolve.
///
/// # Errors
///
/// A failed request, and a list item labelled the number without a state of its own with that
/// number.
pub(crate) async fn listed_at(
    service: &Arc<dyn Revision>,
    branch: BranchId,
    number: u64,
) -> Result<Option<Option<(Hash, Hash)>>, RevisionGraphError> {
    match listed_page(service, branch, number).await? {
        Some(page) => find::listed_revision(&page.items, number)
            .map(|listed| Some(listed.map(|start| (start.revision, start.metadata))))
            .forward_any::<RevisionGraphError>("reading the listed revision"),
        None => Ok(None),
    }
}

/// The page of the remote's revision list for `branch` that the remote answers for revision number
/// `number`, through its revision service `service`. `None` where the list answers `NotFound`.
///
/// # Errors
///
/// A failed request.
async fn listed_page(
    service: &Arc<dyn Revision>,
    branch: BranchId,
    number: u64,
) -> Result<Option<RevisionListResponse>, RevisionGraphError> {
    match service
        .revision_list(RevisionListIdentifier { branch, number }.into())
        .await
    {
        Ok(page) => Ok(Some(page)),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) => Err(err).forward_any::<RevisionGraphError>("listing the remote's revisions"),
    }
}
