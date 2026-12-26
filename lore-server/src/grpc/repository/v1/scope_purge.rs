// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use futures::StreamExt;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_proto::lore::repository::v1::ScopePurgeRequest;
use lore_proto::lore::repository::v1::ScopePurgeResponse;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope;
use lore_revision::scope::ScopeId;
use lore_revision::scope::ScopeVerb;
use lore_telemetry::InstrumentProvider;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::info;

use super::scope::count;
use super::scope::refuse_default;
use super::scope::refused_status;
use super::scope::requested_scope_id;
use super::scope::scope_context;
use super::scope::scope_status;
use super::scope::task_name;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::FilterCancelledExt;
use crate::grpc::RepositoryAdministration;
use crate::grpc::check_request_cancelled;
use crate::grpc::forwarded_requests::CallerContext;
use crate::grpc::lock_service::handle_lock_error;
use crate::grpc::repository_administration;
use crate::grpc::run_detached;
use crate::lock::causal::CausalStore;

/// The number of entry keys a purge clears from the causal lock store in one call.
#[lore_macro::test_pub]
const CLEAR_BATCH: usize = 256;

/// `lore.repository.v1.RepositoryService.ScopePurge` handler.
///
/// Purges the scope of the repository the request metadata names, as [`purge`] does. Refuses the
/// default scope with `FAILED_PRECONDITION` before any authorization, and needs repository
/// administration's full permission ([`require_purge_permission`]). A scope without metadata
/// answers `NOT_FOUND`, as a purge sent again after it succeeded finds it. A request cancelled
/// before the purge's first write answers `CANCELLED` and writes nothing. Of two purges of one
/// scope at once, the one that finds the scope removed by the other stops before its next batch of
/// entries or at its removal: with `NOT_FOUND`, or with `FAILED_PRECONDITION` where a create made
/// the scope again under its ID, which it leaves as it is. A scope removed by another purge, made
/// again and archived while the purge scans the live branches is marked and purged, and a live
/// branch in it that the scan didn't see is left in a removed scope.
#[tracing::instrument(name = "ScopePurge::v1::handle", skip_all)]
pub async fn handler(
    request: Request<ScopePurgeRequest>,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    causal_lock_store: Option<&CausalStore>,
    instrument_provider: &(impl InstrumentProvider + Clone + Send + 'static),
) -> Result<Response<ScopePurgeResponse>, Status> {
    let caller = CallerContext::from_original_request(&request)?;
    let (_, extensions, req) = request.into_parts();
    let id = requested_scope_id(&req.id)?;
    let (repository, execution) =
        scope_context(&caller, immutable_store, mutable_store, module_path!());

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        require_purge_permission(authorizer, &extensions, repository.id, id, &caller.user_id)
            .await?;
        check_request_cancelled()?;
        purge(repository, id, causal_lock_store, instrument_provider).await?;
        Ok(Response::new(ScopePurgeResponse {}))
    })
    .await
}

/// Refuses the default scope ([`refuse_default`]), then refuses with `permission_denied` a caller
/// whom [`repository_administration`] doesn't fully permit: a scope's creator who may only write
/// to the repository may not purge it.
async fn require_purge_permission(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &tonic::Extensions,
    repository: RepositoryId,
    id: ScopeId,
    user_id: &str,
) -> Result<(), Status> {
    refuse_default(repository, id)?;
    if repository_administration(authorizer, extensions, repository).await?
        == RepositoryAdministration::Permitted
    {
        return Ok(());
    }
    info!(user_id, "Scope purge refused");
    Err(Status::permission_denied(
        "Not permitted to purge this scope",
    ))
}

/// Purges scope `id` of `repository` in three steps, and counts it in `instrument_provider`. It
/// archives the scope where it is live ([`scope::archive`]), marks and clears the archived scope
/// under the request's cancellation ([`clear_archived`]), then removes the metadata it marked
/// ([`remove`]). The archive and the removal each run to their end in a task of their own
/// ([`run_detached`]), so neither stops between its writes. A scope without metadata fails with
/// `not_found` at the archive.
///
/// A purge that completes counts as [`ScopeVerb::Purge`]. One that archived a live scope and then
/// stopped, refused, failed or cancelled, counts as [`ScopeVerb::Archive`] and leaves the scope
/// archived. One that stopped after it marked the scope as being purged leaves it marked, which
/// refuses a restore of the scope but not a branch create that keeps or inherits it, with some of
/// its entries cleared; purging it again finishes it. One that archived nothing and stopped counts
/// nothing. One whose scope another purge removed stops before its next batch of entries, as
/// [`clear_entries`] describes, or at its removal, which removes only the metadata it marked. The
/// mark acts on the archived scope the ID names when it marks, as [`clear_archived`] describes.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn purge<'a>(
    repository: Arc<RepositoryContext>,
    id: ScopeId,
    causal_lock_store: Option<&'a CausalStore>,
    instrument_provider: &'a (impl InstrumentProvider + Clone + Send + 'static),
) -> impl Future<Output = Result<(), Status>> + 'a {
    async move {
        let was_live = run_detached(
            task_name(ScopeVerb::Archive),
            scope::archive_stacked_in_debug(repository.clone(), id),
        )
        .await?
        .map_err(scope_status)?
        .map_err(refused_status)?
        .was_live;
        let marked = match clear_archived(repository.clone(), id, causal_lock_store).await {
            Ok(marked) => marked,
            Err(err) => {
                let failed = Err(err);
                count_outcome(instrument_provider, was_live, &failed);
                return failed;
            }
        };
        run_detached(
            task_name(ScopeVerb::Purge),
            remove(
                repository,
                id,
                marked,
                was_live,
                instrument_provider.clone(),
            ),
        )
        .await?
    }
}

/// Clears the archived scope `id` of `repository` for its removal, and answers the hash of the
/// metadata it marked: refuses with `failed_precondition` while a live branch is in it
/// ([`scope::live_branch_in`]), then marks it as being purged ([`scope::mark_purging`]), which
/// refuses a restore of the scope from then on, though not a branch create that keeps or inherits
/// it, then clears every entry `causal_lock_store`'s scope index holds for it while the scope keeps
/// the metadata it marked ([`clear_entries`]). A mark that finds the scope restored since the
/// archive refuses with `failed_precondition`, with nothing cleared. With no causal lock store, the
/// scope is marked and nothing is cleared. The mark acts on the archived scope the ID names when it
/// marks: a scope that another purge removed, that a create made again and that an archive
/// archived during the scan is marked and purged, and a live branch in it that the scan didn't see
/// is left in a removed scope. A step that fails ends the clear, so a
/// scan whose listing of the live branches gives up part way clears nothing. A cancelled request
/// ends it with `CANCELLED` before its next read of a live branch's metadata or its next batch of
/// entries.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn clear_archived(
    repository: Arc<RepositoryContext>,
    id: ScopeId,
    causal_lock_store: Option<&CausalStore>,
) -> impl Future<Output = Result<Hash, Status>> {
    async move {
        if let Some(branch) = scope::live_branch_in_stacked_in_debug(repository.clone(), id)
            .await
            .filter_cancelled()?
            .map_err(scope_status)?
        {
            info!(%branch, "Scope purge refused by a live branch in the scope");
            return Err(Status::failed_precondition(format!(
                "Branch {branch} is in the scope, so the scope can't be purged"
            )));
        }
        let marked = scope::mark_purging_stacked_in_debug(repository.clone(), id)
            .await
            .map_err(scope_status)?
            .map_err(refused_status)?;
        if let Some(store) = causal_lock_store {
            clear_entries(store, repository, id, marked).await?;
        }
        Ok(marked)
    }
}

/// Counts in `instrument_provider` a purge that ended with `outcome`: as [`ScopeVerb::Purge`] where
/// it completed, as [`ScopeVerb::Archive`] where it stopped after archiving the live scope,
/// `was_live`, and not at all where it stopped having archived nothing.
fn count_outcome(
    instrument_provider: &impl InstrumentProvider,
    was_live: bool,
    outcome: &Result<(), Status>,
) {
    match outcome {
        Ok(()) => count(instrument_provider, ScopeVerb::Purge),
        Err(_) if was_live => count(instrument_provider, ScopeVerb::Archive),
        Err(_) => {}
    }
}

/// Removes the metadata of the cleared scope `id` of `repository` while its metadata key holds
/// `marked`, the hash the purge's mark answered ([`scope::remove`]), and counts the purge in
/// `instrument_provider` as [`count_outcome`] does. A scope without metadata, which another purge
/// of it removed, fails with `not_found`, and a key that holds another hash, which a create of the
/// ID since leaves, with `failed_precondition`, with nothing removed. The removal can still release
/// the name of a new scope where another purge's removal and a create of the ID under the same name
/// land between its read of the scope's metadata key and its swap.
async fn remove(
    repository: Arc<RepositoryContext>,
    id: ScopeId,
    marked: Hash,
    was_live: bool,
    instrument_provider: impl InstrumentProvider,
) -> Result<(), Status> {
    let removed = scope::remove_stacked_in_debug(repository, id, marked)
        .await
        .map_err(scope_status)
        .and_then(|removed| removed.map_err(refused_status));
    count_outcome(&instrument_provider, was_live, &removed);
    removed
}

/// Clears from `store` every entry key its scope index lists for `scope` of `repository`, which
/// the purge marked as `marked`: latest entries, tombstones and pending marks, keeping any lock.
/// The keys are cleared as they stream, [`CLEAR_BATCH`] to a call, each call once [`clear_batch`]
/// finds the request not cancelled and the scope still marked, so a clear whose scope another
/// purge removed, or a create made again under its ID, stops before its next call and clears
/// nothing of the new scope from then on. An entry of a new scope is still lost where the removal,
/// the create and the entry's write all land while one call runs: the store's keys name the
/// scope's ID and no generation of it.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn clear_entries(
    store: &CausalStore,
    repository: Arc<RepositoryContext>,
    scope: ScopeId,
    marked: Hash,
) -> impl Future<Output = Result<(), Status>> {
    async move {
        let mut keys = store
            .scope_entries(repository.id, scope)
            .await
            .map_err(handle_lock_error)?;
        let mut batch = Vec::with_capacity(CLEAR_BATCH);
        loop {
            let Some(key) = keys.next().await else {
                break;
            };
            batch.push(key.map_err(handle_lock_error)?);
            if batch.len() == CLEAR_BATCH {
                clear_batch(store, &repository, scope, marked, &batch).await?;
                batch.clear();
            }
        }
        if !batch.is_empty() {
            clear_batch(store, &repository, scope, marked, &batch).await?;
        }
        Ok(())
    }
}

/// Clears the entry keys `batch` of `scope` of `repository` from `store`, once the request is
/// found not cancelled, failing with `CANCELLED` where it is, and the scope's metadata key found
/// still holding `marked`, the hash the purge's mark answered ([`scope::check_marked`]). A scope
/// without metadata, which another purge of it removed, fails with `not_found`, and a key that
/// holds another hash, which a create of the ID since leaves, with `failed_precondition`, with
/// nothing cleared, so the clear stops before a batch once the scope it marked is gone.
async fn clear_batch(
    store: &CausalStore,
    repository: &Arc<RepositoryContext>,
    scope: ScopeId,
    marked: Hash,
    batch: &[Hash],
) -> Result<(), Status> {
    check_request_cancelled()?;
    scope::check_marked(repository.clone(), scope, marked)
        .await
        .map_err(scope_status)?
        .map_err(refused_status)?;
    store
        .clear_latest(repository.id, scope, batch)
        .await
        .map_err(handle_lock_error)
}
