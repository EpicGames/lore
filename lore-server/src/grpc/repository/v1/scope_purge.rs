// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Hash;
use lore_proto::lore::repository::v1::ScopePurgeRequest;
use lore_proto::lore::repository::v1::ScopePurgeResponse;
use lore_revision::lore::RepositoryId;
use lore_revision::notification::NotificationSender;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::unless_cancelled;
use lore_revision::scope;
use lore_revision::scope::ScopeId;
use lore_revision::scope::ScopeVerb;
use opentelemetry::metrics::Counter;
use tokio::sync::oneshot;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::info;

use super::scope::record;
use super::scope::refuse_default;
use super::scope::refused_status;
use super::scope::requested_scope_id;
use super::scope::scope_context;
use super::scope::scope_status;
use super::scope::task_name;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::RepositoryAdministration;
use crate::grpc::check_request_cancelled;
use crate::grpc::forwarded_requests::CallerContext;
use crate::grpc::is_code_considered_server_error;
use crate::grpc::lock_service::handle_lock_error;
use crate::grpc::repository_administration;
use crate::grpc::run_detached;
use crate::lock::causal::CausalStore;

/// The outcome of a purge, shared by every request that awaits it.
#[lore_macro::test_pub]
type PurgeOutcome = Shared<BoxFuture<'static, Result<(), Status>>>;

/// The most purges one server runs at once. A purge outlives its request, so no limit on requests
/// bounds the tasks and store writes that purges of many scopes hold.
#[lore_macro::test_pub]
const PURGES_AT_ONCE: usize = 16;

/// The purges this server runs, at most [`PURGES_AT_ONCE`], each under the repository and scope it
/// purges, with the outcome every purge request of that scope awaits while it runs. A purge sent
/// again while one runs awaits the running one's outcome rather than scanning and clearing the
/// scope a second time. A purge removes its entry once its last write ends, before it sends its
/// notification ([`InFlight`]), so a request that comes after starts a purge of its own.
#[derive(Default)]
pub struct PurgesInFlight(parking_lot::Mutex<HashMap<(RepositoryId, ScopeId), PurgeOutcome>>);

/// The entry of one purge in [`PurgesInFlight`], which the purge holds until its last write ends
/// and which removes the entry when dropped, before the purge's task answers its outcome, so a
/// request that sees the outcome and purges again starts a purge of its own.
pub struct InFlight {
    purges: Arc<PurgesInFlight>,
    key: (RepositoryId, ScopeId),
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.purges.0.lock().remove(&self.key);
    }
}

/// The purge a request starts, as `start` in [`PurgesInFlight::join`] returns it: the join of the
/// purge's task.
type StartedPurge = BoxFuture<'static, Result<(), Status>>;

impl PurgesInFlight {
    /// The outcome of the purge of scope `key.1` of repository `key.0` running on this server, or,
    /// where none runs, of the purge `start` starts, given its entry: every request awaiting it
    /// joins the purge's task, through the join `start` returns. Where none runs and
    /// [`PURGES_AT_ONCE`] purges do, refuses with `resource_exhausted` and calls no `start`; a
    /// request that joins a running purge is never refused. The entry is inserted under the lock
    /// that counts the running purges, so two requests can't both take the last place. `start`
    /// runs once the lock is released, so a purge whose spawn drops its entry at once removes it
    /// without waiting on the lock. Costs one map lookup under a lock no await holds, and, for a
    /// purge that starts, one map insert under that lock and the removal its entry makes under it
    /// when dropped, one channel that carries its join to the requests awaiting it, that boxed
    /// join, one boxed future shared with those requests, and the `Arc` that `Shared` allocates for
    /// it; a refusal allocates its message once the lock is released.
    pub fn join<Purge>(
        self: &Arc<Self>,
        key: (RepositoryId, ScopeId),
        start: impl FnOnce(InFlight) -> Purge,
    ) -> Result<PurgeOutcome, Status>
    where
        Purge: Future<Output = Result<(), Status>> + Send + 'static,
    {
        let (started, outcome) = {
            let mut running = self.0.lock();
            if let Some(outcome) = running.get(&key) {
                return Ok(outcome.clone());
            }
            if running.len() >= PURGES_AT_ONCE {
                drop(running);
                return Err(Status::resource_exhausted(format!(
                    "{PURGES_AT_ONCE} scope purges are running on this server, the most it runs \
                     at once; try again once one has ended"
                )));
            }
            let (started, joined) = oneshot::channel::<StartedPurge>();
            let outcome = async move {
                match joined.await {
                    Ok(purge) => purge.await,
                    Err(_) => Err(Status::internal("The scope purge didn't start")),
                }
            }
            .boxed()
            .shared();
            running.insert(key, outcome.clone());
            (started, outcome)
        };
        let purge = start(InFlight {
            purges: self.clone(),
            key,
        });
        drop(started.send(purge.boxed()));
        Ok(outcome)
    }
}

#[cfg(feature = "test-util")]
pub mod test_util {
    use futures::future::Shared;
    use lore_revision::lore::RepositoryId;
    use lore_revision::scope::ScopeId;

    impl super::PurgesInFlight {
        /// How many requests await the purge of scope `key.1` of repository `key.0` running on
        /// this server, 0 where none runs.
        pub fn awaiting(&self, key: (RepositoryId, ScopeId)) -> usize {
            self.0
                .lock()
                .get(&key)
                .and_then(Shared::strong_count)
                .map_or(0, |count| count - 1)
        }
    }
}

/// The number of entry keys a purge clears from the causal lock store in one call.
#[lore_macro::test_pub]
const CLEAR_BATCH: usize = 256;

/// `lore.repository.v1.RepositoryService.ScopePurge` handler.
///
/// Purges the scope of the repository the request metadata names, as [`purge`] does. Refuses the
/// default scope with `FAILED_PRECONDITION` before any authorization, and needs repository
/// administration's full permission ([`require_purge_permission`]). A request cancelled before
/// the purge starts answers `CANCELLED` and writes nothing. Once started, the purge runs to its end
/// in a task of its own ([`run_detached`]), whether or not the request still waits for it: a
/// request that ends first, at its deadline or because its client left, answers as cancelled, which
/// the handler's deadline reports as `DEADLINE_EXCEEDED`, without the purge's outcome. A lookup of
/// the scope then answers `NOT_FOUND` once the purge removed it. A purge of a scope that `purges`
/// holds as running on this server awaits that purge's outcome ([`PurgesInFlight::join`]). A purge
/// of another scope while [`PURGES_AT_ONCE`] run on this server answers `RESOURCE_EXHAUSTED` at
/// once and writes nothing; each running purge holds its place until its last write ends, whether
/// or not its request still waits.
///
/// A scope without metadata answers `NOT_FOUND`, as a purge sent again after it succeeded finds it.
/// Of two purges of one scope at once on different servers, the one that finds the scope removed by
/// the other stops before its next batch of entries or at its removal: with `NOT_FOUND`, or with
/// `FAILED_PRECONDITION` where a create made the scope again under its ID, which it leaves as it
/// is. A scope removed by another purge, made again and archived while the purge scans the live
/// branches is marked and purged, and a live branch in it that the scan didn't see is left in a
/// removed scope.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    name = "ScopePurge::v1::handle",
    skip_all,
    fields(scope = tracing::field::Empty)
)]
pub async fn handler(
    request: Request<ScopePurgeRequest>,
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    causal_lock_store: Option<&CausalStore>,
    notification_sender: Arc<dyn NotificationSender>,
    lifecycle: &Counter<u64>,
    purges: &Arc<PurgesInFlight>,
) -> Result<Response<ScopePurgeResponse>, Status> {
    let caller = CallerContext::from_original_request(&request)?;
    let (_, extensions, req) = request.into_parts();
    let id = requested_scope_id(&req.id)?;
    tracing::Span::current().record("scope", tracing::field::display(id));
    let (repository, execution) =
        scope_context(&caller, immutable_store, mutable_store, module_path!());

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        require_purge_permission(authorizer, &extensions, repository.id, id, &caller.user_id)
            .await?;
        check_request_cancelled()?;
        let purged = purges.join((repository.id, id), |in_flight| {
            let detached = run_detached(
                task_name(ScopeVerb::Purge),
                purge(
                    repository,
                    id,
                    causal_lock_store.cloned(),
                    lifecycle.clone(),
                    notification_sender,
                    in_flight,
                ),
            );
            async move { detached.await? }
        })?;
        unless_cancelled(purged)
            .await
            .map_err(|cancelled| Status::cancelled(cancelled.to_string()))??;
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

/// Purges scope `id` of `repository` in three steps, and records it on `lifecycle` and with
/// `notification_sender` ([`record_outcome`]). It archives the scope where it is live
/// ([`scope::archive`]), marks and clears the archived scope ([`clear_archived`]), then removes the
/// metadata it marked ([`scope::remove`]). It runs in a task that outlives the request
/// ([`handler`]), so no step stops part way when the request ends. A scope without metadata fails
/// with `not_found` at the archive.
///
/// A purge that completes is recorded as [`ScopeVerb::Purge`]. One that archived a live scope and
/// then was refused or failed is recorded as [`ScopeVerb::Archive`] and leaves the scope archived.
/// One that failed after it marked the scope as being purged, or that a server stop ended there,
/// leaves it marked, with some of its entries cleared, which refuses a restore of the scope and a
/// branch create that keeps the scope or inherits it from an archived branch; purging it again
/// finishes it. One that archived nothing and failed records nothing. One whose scope another purge
/// removed stops before its next batch of entries, as [`clear_entries`] describes, or at its
/// removal, which removes only the metadata it marked and can still release the name of a new
/// scope where another purge's removal and a create of the ID under the same name land between its
/// read of the scope's metadata key and its swap. The mark acts on the archived scope the ID names
/// when it marks, as [`clear_archived`] describes. A purge keeps the locks held in the scope: they
/// end as any lock does, by release, conclusion or expiry. It holds `in_flight`, its entry among
/// the purges running on this server, until its last write ends, and drops it before it records
/// its outcome: a request sent while the notification is under way, as for a scope created again
/// under its ID, starts a purge of its own, and the requests already awaiting this one keep
/// awaiting its outcome.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn purge(
    repository: Arc<RepositoryContext>,
    id: ScopeId,
    causal_lock_store: Option<CausalStore>,
    lifecycle: Counter<u64>,
    notification_sender: Arc<dyn NotificationSender>,
    in_flight: InFlight,
) -> impl Future<Output = Result<(), Status>> + Send + 'static {
    async move {
        let repository_id = repository.id;
        let (was_live, purged) = match scope::archive_stacked_in_debug(repository.clone(), id)
            .await
            .map_err(scope_status)
            .and_then(|archived| archived.map_err(refused_status))
        {
            Ok(archived) => (
                archived.was_live,
                clear_and_remove(repository, id, causal_lock_store.as_ref()).await,
            ),
            Err(status) => (false, Err(status)),
        };
        drop(in_flight);
        record_outcome(
            &lifecycle,
            &notification_sender,
            repository_id,
            id,
            was_live,
            &purged,
        )
        .await;
        purged
    }
}

/// Marks and clears the archived scope `id` of `repository` ([`clear_archived`]), then removes the
/// metadata it marked ([`scope::remove`]).
async fn clear_and_remove(
    repository: Arc<RepositoryContext>,
    id: ScopeId,
    causal_lock_store: Option<&CausalStore>,
) -> Result<(), Status> {
    let marked = clear_archived(repository.clone(), id, causal_lock_store).await?;
    scope::remove_stacked_in_debug(repository, id, marked)
        .await
        .map_err(scope_status)?
        .map_err(refused_status)
}

/// Clears the archived scope `id` of `repository` for its removal, and answers the hash of the
/// metadata it marked: refuses with `failed_precondition` while a live branch is in it
/// ([`scope::live_branch_in`]), then marks it as being purged ([`scope::mark_purging`]), which
/// refuses a restore of the scope from then on, and a branch create that checks the scope after
/// the mark and keeps it or inherits it from an archived branch, then clears every entry
/// `causal_lock_store`'s scope index holds for it while the scope keeps the metadata it marked
/// ([`clear_entries`]). A mark that finds the scope restored since the archive refuses with
/// `failed_precondition`, with nothing cleared. With no causal lock store, the scope is marked and
/// nothing is cleared. The mark acts on the archived scope the ID names when it marks: a scope that
/// another purge removed, that a create made again and that an archive archived during the scan is
/// marked and purged, and a live branch in it that the scan didn't see is left in a removed scope.
/// A step that fails ends the clear, so a scan whose listing of the live branches gives up part way
/// clears nothing.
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
            .map_err(scope_status)?
        {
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

/// Logs at INFO that the purge of scope `id` ended with `status`, a refusal, without removing the
/// scope. A server error ([`is_code_considered_server_error`]) logs nothing more: its mapping to a
/// status logged it at WARN, in the request's span, which names the scope.
fn log_unfinished(id: ScopeId, status: &Status) {
    if is_code_considered_server_error(&status.code()) {
        return;
    }
    tracing::info!(
        scope = %id,
        code = ?status.code(),
        reason = status.message(),
        "Scope purge ended without removing the scope"
    );
}

/// Records the purge of scope `id` of `repository` that ended with `outcome` ([`record`]): as
/// [`ScopeVerb::Purge`] where it completed, as [`ScopeVerb::Archive`] where it was refused or
/// failed after archiving the live scope, `was_live`, and not at all where it failed having
/// archived nothing. A purge that didn't complete is logged with its status, which a request that
/// stopped waiting for the purge doesn't answer.
///
/// Not an `async fn`: the count and the log are made at the call, and the future holds only the
/// send, not `lifecycle`.
fn record_outcome<'a>(
    lifecycle: &Counter<u64>,
    notification_sender: &'a Arc<dyn NotificationSender>,
    repository: RepositoryId,
    id: ScopeId,
    was_live: bool,
    outcome: &Result<(), Status>,
) -> impl Future<Output = ()> + Send + 'a {
    let verb = match outcome {
        Ok(()) => Some(ScopeVerb::Purge),
        Err(status) => {
            log_unfinished(id, status);
            was_live.then_some(ScopeVerb::Archive)
        }
    };
    let sent = verb.map(|verb| record(lifecycle, notification_sender, repository, id, verb));
    async move {
        if let Some(sent) = sent {
            sent.await;
        }
    }
}

/// Clears from `store` every entry key its scope index lists for `scope` of `repository`, which
/// the purge marked as `marked`: latest entries, tombstones and pending marks, keeping any lock
/// ([`clear_listed`]). A store whose scope index lags its writes
/// ([`CausalStore::scope_index_lag`]) can leave out of that listing an entry written shortly
/// before it, so the clear then waits out the lag, lists the scope again and clears what that
/// listing finds, best effort, as the lag is a measured delay, not a bound: one more listing, and
/// the wait, per purge. The in-memory store's index lags
/// nothing, and the clear lists once. Both listings clear through one buffer of [`CLEAR_BATCH`]
/// keys.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[lore_macro::test_pub]
#[allow(clippy::manual_async_fn)]
fn clear_entries(
    store: &CausalStore,
    repository: Arc<RepositoryContext>,
    scope: ScopeId,
    marked: Hash,
) -> impl Future<Output = Result<(), Status>> {
    async move {
        let mut batch = Vec::with_capacity(CLEAR_BATCH);
        clear_listed(store, &repository, scope, marked, &mut batch).await?;
        let lag = store.scope_index_lag();
        if lag.is_zero() {
            return Ok(());
        }
        tokio::time::sleep(lag).await;
        clear_listed(store, &repository, scope, marked, &mut batch).await
    }
}

/// Clears from `store` the entry keys one listing of its scope index finds for `scope` of
/// `repository`. The keys are cleared as they stream, [`CLEAR_BATCH`] to a call, each call once
/// [`clear_batch`] finds the scope still marked as `marked`, so a clear whose scope another purge
/// removed, or a create made again under its ID, stops before its next call and clears nothing of
/// the new scope from then on. An entry of a new scope is still lost where the removal, the create
/// and the entry's write all land while one call runs: the store's keys name the scope's ID and no
/// generation of it. `batch` holds the keys of one call, and is empty on entry and on a return
/// without error.
async fn clear_listed(
    store: &CausalStore,
    repository: &Arc<RepositoryContext>,
    scope: ScopeId,
    marked: Hash,
    batch: &mut Vec<Hash>,
) -> Result<(), Status> {
    let mut keys = store
        .scope_entries(repository.id, scope)
        .await
        .map_err(|error| handle_lock_error(&error))?;
    loop {
        let Some(key) = keys.next().await else {
            break;
        };
        batch.push(key.map_err(|error| handle_lock_error(&error))?);
        if batch.len() == CLEAR_BATCH {
            clear_batch(store, repository, scope, marked, batch).await?;
            batch.clear();
        }
    }
    if !batch.is_empty() {
        clear_batch(store, repository, scope, marked, batch).await?;
        batch.clear();
    }
    Ok(())
}

/// Clears the entry keys `batch` of `scope` of `repository` from `store`, once the scope's metadata
/// key is found still holding `marked`, the hash the purge's mark answered
/// ([`scope::check_marked`]). A scope without metadata, which another purge of it removed, fails
/// with `not_found`, and a key that holds another hash, which a create of the ID since leaves, with
/// `failed_precondition`, with nothing cleared, so the clear stops before a batch once the scope it
/// marked is gone.
async fn clear_batch(
    store: &CausalStore,
    repository: &Arc<RepositoryContext>,
    scope: ScopeId,
    marked: Hash,
    batch: &[Hash],
) -> Result<(), Status> {
    scope::check_marked(repository.clone(), scope, marked)
        .await
        .map_err(scope_status)?
        .map_err(refused_status)?;
    store
        .clear_latest(repository.id, scope, batch)
        .await
        .map_err(|error| handle_lock_error(&error))
}
