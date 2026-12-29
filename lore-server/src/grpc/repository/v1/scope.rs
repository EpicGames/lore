// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::types::Context;
use lore_proto::lore::model::v1 as model_v1;
use lore_revision::interface::ExecutionContext;
use lore_revision::lore::RepositoryId;
use lore_revision::notification::NotificationSender;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope;
use lore_revision::scope::Refused;
use lore_revision::scope::Scope;
use lore_revision::scope::ScopeError;
use lore_revision::scope::ScopeId;
use lore_revision::scope::ScopeVerb;
use lore_revision::state::no_link_traversal;
use lore_telemetry::InstrumentProvider;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use tonic::Status;
use tracing::info;

use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::RepositoryAdministration;
use crate::grpc::described;
use crate::grpc::forwarded_requests::CallerContext;
use crate::grpc::repository_administration;
use crate::grpc::run_detached;
use crate::grpc::warn_error_to_status;
use crate::util::setup_execution;

/// The name of the counter of the scope creates, renames, archives, restores and purges that
/// succeed, by `verb`, a repeated one that writes nothing included. A create that restores an
/// archived scope counts as a restore, and a repeat of it, which finds the scope live, as a create.
/// A purge that completes counts as a purge alone, the archive it starts with included, and one
/// that archived a live scope and then was refused or failed counts that archive. The name sits
/// under the provider's namespace, the causal lock store's in a server
/// ([`CausalLockInstrumentProvider`](lore_revision::lock::causal::metrics::CausalLockInstrumentProvider)),
/// as `lore.causal_lock.scope.lifecycle`.
const LIFECYCLE: &str = "scope.lifecycle";

/// The name of the task that makes the lifecycle write `verb`.
pub(super) fn task_name(verb: ScopeVerb) -> &'static str {
    match verb {
        ScopeVerb::Create => "scope create",
        ScopeVerb::Rename => "scope rename",
        ScopeVerb::Archive => "scope archive",
        ScopeVerb::Restore => "scope restore",
        ScopeVerb::Purge => "scope purge",
    }
}

/// The counter of [`LIFECYCLE`] under `instrument_provider`'s namespace, the causal lock store's
/// in a server, which builds it once, with its repository service.
pub fn lifecycle_counter(instrument_provider: &impl InstrumentProvider) -> Counter<u64> {
    instrument_provider.counter(LIFECYCLE)
}

/// Records the lifecycle write `verb` of scope `id` of `repository` that succeeded: counts it on
/// `lifecycle`, the counter of [`LIFECYCLE`], and sends its `scope_changed` notification with
/// `notification_sender`, as a branch create sends its notification. It runs in the lifecycle
/// write's detached task ([`run_detached`]), so the response follows the notification.
///
/// Not an `async fn`: the count is made at the call, and the future holds only the send, not
/// `lifecycle`.
pub(super) fn record<'a>(
    lifecycle: &Counter<u64>,
    notification_sender: &'a Arc<dyn NotificationSender>,
    repository: RepositoryId,
    id: ScopeId,
    verb: ScopeVerb,
) -> impl Future<Output = ()> + Send + 'a {
    lifecycle.add(1, &[KeyValue::new("verb", verb.as_str())]);
    notification_sender.scope_changed(repository, id, verb)
}

/// The server context of the repository `caller` names and the execution context of its call.
pub(super) fn scope_context(
    caller: &CallerContext,
    immutable_store: Arc<dyn lore_storage::ImmutableStore>,
    mutable_store: Arc<dyn lore_storage::MutableStore>,
    module: &'static str,
) -> (Arc<RepositoryContext>, Arc<ExecutionContext>) {
    let execution = setup_execution(
        module,
        caller.correlation_id.clone(),
        caller.user_id.clone(),
    );
    let repository = Arc::new(RepositoryContext::new_server_context(
        immutable_store,
        mutable_store,
        caller.repository_id,
        no_link_traversal(),
    ));
    (repository, execution)
}

/// The scope id `bytes` hold, refusing an id that isn't 16 non-zero bytes.
pub(crate) fn requested_scope_id(bytes: &[u8]) -> Result<ScopeId, Status> {
    let id = Context::from(bytes);
    if bytes.len() != size_of::<Context>() || id.is_zero() {
        return Err(Status::invalid_argument(
            "Scope id must be 16 bytes and not zero",
        ));
    }
    Ok(id)
}

/// The v1 `Scope` record of `scope`.
pub(super) fn build_scope(scope: Scope) -> model_v1::Scope {
    model_v1::Scope {
        id: scope.id.into(),
        name: scope.name,
        creator: scope.creator,
        created: scope.created,
        archived: scope.archived,
    }
}

/// The status a failed scope read or write answers. A store that asks for a slow down answers
/// `RESOURCE_EXHAUSTED`.
pub(super) fn scope_status(err: ScopeError) -> Status {
    if err.is_slow_down() {
        Status::resource_exhausted(err.to_string())
    } else if err.is_not_found() {
        Status::not_found(described(&err))
    } else if err.is_already_exists() {
        Status::already_exists(described(&err))
    } else if err.is_invalid_arguments() {
        Status::invalid_argument(err.to_string())
    } else {
        warn_error_to_status(&err, |err| Status::internal(err.to_string()))
    }
}

/// The status a lifecycle write that found the scope in a state it doesn't apply to answers.
pub(super) fn refused_status(refused: Refused) -> Status {
    Status::failed_precondition(match refused {
        Refused::Default => "The default scope can't be renamed, archived or purged",
        Refused::Archived => "The scope is archived, create it with its id to restore it first",
        Refused::Live => "The scope was restored during its purge. Purge it again to remove it",
        Refused::Purging => "The scope is being purged. Purge it again to finish the purge",
        Refused::Recreated => "The scope was removed and created again during its purge",
    })
}

/// Refuses with `failed_precondition` scope `id` where it is the default scope of `repository`,
/// which takes no lifecycle write. A lifecycle verb refuses it before any authorization, since the
/// refusal holds for every caller and tells none of them anything about stored state.
pub(super) fn refuse_default(repository: RepositoryId, id: ScopeId) -> Result<(), Status> {
    if id == scope::default_scope_id(repository) {
        return Err(refused_status(Refused::Default));
    }
    Ok(())
}

/// Refuses the default scope ([`refuse_default`]), then refuses with `permission_denied` a caller
/// who may not administer the repository and didn't create scope `id`, as
/// [`repository_administration`] answers against the scope's recorded creator. The creator is
/// read only when the decision rests on it, and a scope without metadata is then refused with
/// `not_found`.
pub(super) async fn require_scope_administration(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &tonic::Extensions,
    repository: Arc<RepositoryContext>,
    id: ScopeId,
    user_id: &str,
) -> Result<(), Status> {
    refuse_default(repository.id, id)?;
    let administration = repository_administration(authorizer, extensions, repository.id).await?;
    let creator = if administration == RepositoryAdministration::CreatorOnly {
        scope::get(repository, id)
            .await
            .map_err(scope_status)?
            .ok_or_else(|| Status::not_found(format!("Scope {id} not found")))?
            .creator
    } else {
        String::new()
    };
    if administration.permits(&creator, user_id) {
        return Ok(());
    }
    info!(user_id, "Scope administration refused");
    Err(Status::permission_denied(
        "Not permitted to change this scope",
    ))
}

/// Makes the lifecycle write `verb` of scope `id`, which the future `write` builds makes, once the
/// caller may administer the scope ([`require_scope_administration`]), and answers the scope it
/// wrote. The write is built and runs to its end in a task of its own ([`run_detached`]), which
/// records it once it succeeds ([`record`]), with `notification_sender`, so the request's future
/// holds only `write`'s captures while it authorizes the caller.
#[allow(clippy::too_many_arguments)]
pub(super) async fn administer<Written>(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &tonic::Extensions,
    repository: Arc<RepositoryContext>,
    id: ScopeId,
    user_id: &str,
    verb: ScopeVerb,
    lifecycle: Counter<u64>,
    notification_sender: Arc<dyn NotificationSender>,
    write: impl FnOnce() -> Written + Send + 'static,
) -> Result<model_v1::Scope, Status>
where
    Written: Future<Output = Result<Result<Scope, Refused>, ScopeError>> + Send + 'static,
{
    let repository_id = repository.id;
    require_scope_administration(authorizer, extensions, repository, id, user_id).await?;
    let written = run_detached(task_name(verb), async move {
        let written = write().await;
        if matches!(written, Ok(Ok(_))) {
            record(&lifecycle, &notification_sender, repository_id, id, verb).await;
        }
        written
    })
    .await?
    .map_err(scope_status)?;
    written.map(build_scope).map_err(refused_status)
}
