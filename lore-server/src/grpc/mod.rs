// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use crate::authnz::repository_authorizer::Action;
pub mod admin_service;
pub mod causal_lock;
pub mod environment;
pub mod environment_service;
pub mod forwarded_lock_service;
pub mod forwarded_repository;
pub mod forwarded_requests;
pub mod forwarded_revision;
pub mod handlers;
pub mod lock_service;
pub mod notification_service;
pub mod repository;
pub mod repository_metadata;
pub mod repository_service;
pub mod revision;
pub mod revision_service;
pub mod server;
pub mod storage;
pub mod storage_service;
pub mod thinclient;

use std::borrow::Cow;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context as TaskContext;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;

mod grpc_internal_server;
mod replication_service;
pub mod tower;

pub use admin_service::LoreAdminService;
use futures::FutureExt;
use futures::Stream;
pub use grpc_internal_server::GrpcInternalServerBuilder;
use lore_base::error::Cancelled;
use lore_base::error::is_absent;
use lore_base::error::is_damaged;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_error_set::FfiError;
use lore_proto::lore::error::v1::ErrorReason;
use lore_proto::lore::error::v1::LORE_ERROR_DOMAIN;
use lore_revision::branch::BranchError;
use lore_revision::commit::CommitError;
use lore_revision::diff::DiffError;
use lore_revision::find::FindError;
use lore_revision::immutable::ImmutableError;
use lore_revision::link::LinkError;
use lore_revision::lore::RepositoryId;
use lore_revision::metadata::METADATA_MAX_SIZE;
use lore_revision::metadata::MetadataError;
use lore_revision::metadata::branch::BranchMetadataError;
use lore_revision::metadata::repository::RepositoryMetadataError;
use lore_revision::notification::NotificationSender;
use lore_revision::repository::RepositoryError;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::repository::ServerContext;
use lore_revision::runtime::Cancellation;
use lore_revision::scope::ScopeError;
use lore_revision::state::StateData;
use lore_revision::state::StateError;
use lore_storage::Fragment;
use lore_storage::FragmentFlags;
use lore_storage::StoreError;
use lore_storage::defragment::checked_list;
use lore_storage::error::StorageError;
use lore_telemetry::InstrumentProvider;
use lore_transport::grpc::CORRELATION_ID_HEADER;
use lore_transport::grpc::PARTITION_ID_KEY;
use lore_transport::grpc::REPOSITORY_ID_KEY;
use pin_project::pin_project;
pub use repository::LoreRepositoryV1Service;
pub use revision::LoreRevisionV1Service;
pub use revision_service::LoreRevisionService;
pub use server::GrpcServerBuilder;
pub use server::GrpcServiceSettings;
pub use server::GrpcTimeouts;
pub use storage_service::LoreStorageService;
pub use thinclient::LoreThinClientV1Service;
use tokio::sync::mpsc::Sender;
use tokio::time::Sleep;
use tokio::time::sleep;
use tonic::Code;
use tonic::Extensions;
use tonic::Status;
use tonic::metadata::MetadataMap;
use tonic_types::ErrorDetails;
use tonic_types::StatusExt;
use tracing::debug;
use tracing::info;
use tracing::warn;
use zerocopy::FromBytes;

use crate::auth::jwt::AuthorizationToken;
use crate::authnz::repository_authorizer::Grants;
use crate::authnz::repository_authorizer::PartitionGrants;
use crate::authnz::repository_authorizer::RawToken;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::authnz::repository_authorizer::VerifiedToken;
use crate::authnz::repository_authorizer::VerifiedTokenOwned;
use crate::authnz::repository_authorizer::is_denial;
use crate::authnz::repository_authorizer::permits_with;
use crate::hooks::HookContext;
use crate::hooks::HookDispatcher;
use crate::hooks::HookPoint;
use crate::hooks::traits::HookError;
use crate::hooks::traits::StatusCode;
use crate::protocol::attribute_map::AttributeMap;
use crate::protocol::storage::messages::MessageHandleError;
use crate::util::core_hop::poll_with_request_cancellation;
use crate::util::core_hop::request_cancellation;
use crate::util::core_hop::request_is_cancelled;
use crate::util::get_user_id_from_token_ref;

/// The status codes the server logs as a server fault.
///
/// `CANCELLED` is not one: a client that leaves or times out causes it.
pub fn is_code_considered_server_error(code: &Code) -> bool {
    matches!(
        code,
        Code::Internal | Code::Unavailable | Code::DeadlineExceeded
    )
}

pub(crate) fn simple_map_message_handle_error(error: MessageHandleError) -> Status {
    map_message_handle_error_to_status(&error, None, None)
}

pub fn map_message_handle_error_to_status(
    error: &MessageHandleError,
    message: Option<String>,
    details: Option<Bytes>,
) -> Status {
    let (code, message) = match error {
        MessageHandleError::AuthorizationFailure(err) => (
            Code::PermissionDenied,
            message.unwrap_or_else(|| format!("Authorization failed {err}")),
        ),
        MessageHandleError::MissingToken => (
            Code::Unauthenticated,
            message.unwrap_or_else(|| "Missing auth token".into()),
        ),
        MessageHandleError::AlreadyConnected => (
            Code::FailedPrecondition,
            message.unwrap_or_else(|| "Already connected".into()),
        ),
        MessageHandleError::BranchExists => (
            Code::AlreadyExists,
            message.unwrap_or_else(|| "Branch already exists".into()),
        ),
        MessageHandleError::BranchMismatch => (
            Code::InvalidArgument,
            message.unwrap_or_else(|| "Branch mismatch".into()),
        ),
        MessageHandleError::BranchProtected => (
            Code::PermissionDenied,
            message.unwrap_or_else(|| "Branch protected".into()),
        ),
        MessageHandleError::FragmentNotFound => (
            Code::NotFound,
            message.unwrap_or_else(|| "Fragment not found".into()),
        ),
        MessageHandleError::HashMismatch => (
            Code::InvalidArgument,
            message.unwrap_or_else(|| "Hash mismatch".into()),
        ),
        MessageHandleError::InvalidParentBranch => (
            Code::InvalidArgument,
            message.unwrap_or_else(|| "Invalid parent branch".into()),
        ),
        MessageHandleError::InternalError => (
            Code::Internal,
            message.unwrap_or_else(|| "Internal error".into()),
        ),
        MessageHandleError::MutableDataNotFound(hash) => (
            Code::NotFound,
            message.unwrap_or_else(|| format!("No data found for hash: {hash}")),
        ),
        MessageHandleError::NoSuchBranch => (
            Code::NotFound,
            message.unwrap_or_else(|| "No such branch".into()),
        ),
        MessageHandleError::NotConnected => (
            Code::FailedPrecondition,
            message.unwrap_or_else(|| "Not connected".into()),
        ),
        MessageHandleError::NotImplemented => (
            Code::Internal,
            message.unwrap_or_else(|| "Operation not implemented".into()),
        ),
        MessageHandleError::QueryResultSizeMismatch => (
            Code::Internal,
            message.unwrap_or_else(|| "Query result size mismatch".into()),
        ),
        MessageHandleError::StoreFailure => (
            Code::Internal,
            message.unwrap_or_else(|| "Store failure".into()),
        ),
        MessageHandleError::SlowDown => (
            Code::ResourceExhausted,
            message.unwrap_or_else(|| "slowdown".into()),
        ),
        MessageHandleError::Oversized => (
            Code::OutOfRange,
            message.unwrap_or_else(|| "Oversized fragment or blob".into()),
        ),
        MessageHandleError::Metadata => (
            Code::Internal,
            message.unwrap_or_else(|| "Metadata failure".into()),
        ),
        MessageHandleError::HashFailed => (
            Code::InvalidArgument,
            message.unwrap_or_else(|| "Hash failed".into()),
        ),
        MessageHandleError::InvalidFragment => (
            Code::InvalidArgument,
            message.unwrap_or_else(|| "Invalid fragment".into()),
        ),
        MessageHandleError::HandlerTimeout => (
            Code::Cancelled,
            message.unwrap_or_else(|| "Request Handler Timeout".into()),
        ),
        MessageHandleError::SessionLimitReached => (
            Code::Unavailable,
            message.unwrap_or_else(|| "Session limit reached".into()),
        ),
        MessageHandleError::InvalidArgument(err) => (
            Code::InvalidArgument,
            message.unwrap_or_else(|| format!("Invalid argument: {err}")),
        ),
    };

    Status::with_details(code, message, details.unwrap_or_default())
}

pub fn get_repository(metadata: &MetadataMap) -> Result<RepositoryId, Status> {
    let repo_id = metadata
        .get_bin(PARTITION_ID_KEY)
        .or_else(|| metadata.get_bin(REPOSITORY_ID_KEY))
        .ok_or_else(|| Status::invalid_argument("Missing repository ID"))?;

    let context: Context = repo_id
        .to_bytes()
        .map_err(|e| Status::invalid_argument(format!("Error converting repo ID: {e}")))?
        .into();

    Ok(context.into())
}

/// Decodes a repository id carried in a request body.
///
/// The all-zero id is refused because it identifies the namespace-root
/// partition, which holds the deployment's repository name table rather than
/// a repository.
pub fn requested_repository_id(id: &[u8]) -> Result<RepositoryId, Status> {
    let id = Context::from(id);
    if id.is_zero() {
        return Err(Status::invalid_argument("Repository id must not be zero"));
    }
    Ok(id.into())
}

pub fn get_authorization(extensions: &Extensions) -> Result<AuthorizationToken, Status> {
    match extensions.get::<AuthorizationToken>() {
        Some(auth) => Ok(auth.clone()),
        None => Err(Status::unauthenticated("Missing authorization")),
    }
}

/// Rebuild the interceptor-verified token from request extensions. `None`
/// when no interceptor ran (no verifier configured) or when either half is
/// missing.
pub fn get_verified_token(extensions: &Extensions) -> Option<VerifiedToken<'_>> {
    let claims = extensions.get::<AuthorizationToken>()?;
    let raw = extensions.get::<RawToken>()?;
    Some(VerifiedToken {
        raw: &raw.0,
        claims,
    })
}

/// The cross-partition link-read check for a revision-graph traversal: may
/// the caller behind `extensions` reach a partition a link points into?
///
/// Asked synchronously, potentially many times per request, so it consults
/// [`RepositoryAuthorizer::check_repository_access_sync`] with the verified
/// token and denies when the authorizer cannot answer without I/O. The
/// partition-access layer's `PartitionGrants` extension does not apply: it
/// answers for the request's own partition, and a link points elsewhere.
pub fn link_read_authorizer(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
) -> lore_revision::state::CanReadRepository {
    let authorizer = authorizer.clone();
    let token = get_verified_token(extensions).map(|token| token.owned());
    Arc::new(move |repository_id| {
        let token = token.as_ref().map(VerifiedTokenOwned::as_token);
        authorizer
            .check_repository_access_sync(token.as_ref(), repository_id, Action::Read)
            .is_some_and(|verdict| verdict.is_ok())
    })
}

/// The user agent a hook context at `point` carries for `request`: its `user-agent` header, when a
/// hook is registered for `point` and the header holds a valid user agent
/// ([`valid_user_agent`](crate::protocol::client_identify::valid_user_agent)). Without such a hook
/// it reads no header, so a request no hook observes does no extra work.
#[lore_macro::test_pub]
pub(crate) fn hook_user_agent<T>(
    request: &tonic::Request<T>,
    hook_dispatcher: &HookDispatcher,
    point: HookPoint,
) -> Option<String> {
    if !hook_dispatcher.has_hooks(point) {
        return None;
    }
    metadata_user_agent(request.metadata(), "user-agent")
}

/// The user agent the `key` entry of `metadata` holds, when it holds a valid one
/// ([`valid_user_agent`](crate::protocol::client_identify::valid_user_agent)).
pub(crate) fn metadata_user_agent(
    metadata: &tonic::metadata::MetadataMap,
    key: &str,
) -> Option<String> {
    let value = metadata.get(key)?;
    crate::protocol::client_identify::valid_user_agent(value.as_bytes()).map(str::to_owned)
}

pub fn get_user_id(extensions: &Extensions) -> String {
    let auth = extensions.get::<AuthorizationToken>();
    get_user_id_from_token_ref(auth)
}

/// Whether the caller's verified token marks it as a service account. False
/// without a token.
pub fn get_is_service_account(extensions: &Extensions) -> bool {
    extensions
        .get::<AuthorizationToken>()
        .and_then(|token| token.is_service_account)
        .unwrap_or(false)
}

/// Marker that opts the gRPC server crate into [`RepositoryWriteToken::server`].
///
/// Defined here (private) so the only path to mint a server token in this
/// crate is via [`get_write_token`] below.
struct LoreServer;
impl ServerContext for LoreServer {}
const LORE_SERVER: LoreServer = LoreServer;

/// Mint a fresh server-side write token. Server contexts are always writable
/// (the storage layer's per-bucket `RwLock`s are the actual concurrency
/// boundary), so handlers can call this directly at the start of a handler
/// without consulting the `RepositoryContext`.
pub fn get_write_token() -> RepositoryWriteToken {
    RepositoryWriteToken::server(&LORE_SERVER)
}

/// The notification sender, the post hooks' dispatcher and context, and the instrument provider a
/// branch create or delete uses once its write succeeds.
pub(crate) struct BranchWriteFollowUp<P> {
    pub(crate) notification_sender: Arc<dyn NotificationSender>,
    pub(crate) hook_dispatcher: Arc<HookDispatcher>,
    pub(crate) hook_context: HookContext,
    pub(crate) instrument_provider: P,
}

/// Creates `branch` in `repository`, as `lore_revision::branch::create_at` does without a dry run
/// or linked repositories, in the scope [`new_branch_scope`] resolves from `scope`, the scope the
/// request names, in a task that runs to its end ([`run_detached`]). A default-scope branch stores
/// no `scope` key, whether the request named the default scope or the branch inherited it. A create
/// that restores the branch records the scope the request names, and keeps the branch's scope where
/// it names none. A create that names no scope is refused with `FailedPrecondition` where the scope
/// the restored branch keeps, or the scope a new branch inherits from an archived branch, is purged
/// or marked for purging when the create checks it
/// ([`lore_revision::branch::CreateScope::InheritedUnpurged`]): that check reads the scope's
/// metadata key and, only where the key holds metadata, the metadata, one immutable store read, and
/// reads nothing for the default scope or a scope inherited from a live branch. The scope is resolved after the create's argument
/// checks ([`lore_revision::branch::check_create_arguments`]) and before it writes anything: where
/// the scope is refused, the task answers that refusal and writes nothing. Once the create
/// succeeds, the task sends its notification, spawns its post hooks and counts it, with what
/// `follow_up` holds. A request dropped part way stops neither the create between its writes nor
/// what follows it.
///
/// Not an `async fn`, which would hold its arguments until its first poll, and spawn only then.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_branch_detached(
    repository: Arc<lore_revision::repository::RepositoryContext>,
    branch: lore_revision::lore::BranchId,
    name: String,
    category: String,
    creator: String,
    created: u64,
    stack: Vec<lore_base::types::BranchPoint>,
    scope: Option<lore_revision::scope::ScopeId>,
    follow_up: BranchWriteFollowUp<impl InstrumentProvider + Send + 'static>,
) -> impl Future<Output = Result<Result<Context, BranchError>, Status>> {
    let task = run_detached("branch create", async move {
        if let Err(err) = lore_revision::branch::check_create_arguments(branch, &name) {
            return Ok(Err(err));
        }
        let scope = new_branch_scope(&repository, scope, &stack).await?;
        let repository_id = repository.id;
        let created = lore_revision::branch::create_at_stacked_in_debug(
            repository,
            &get_write_token(),
            branch,
            name.as_str(),
            category.as_str(),
            creator.as_str(),
            created,
            stack,
            scope,
            false,
            false,
        )
        .await;
        let branch = match created {
            Ok(created) => created.branch,
            Err(err) if err.is_not_found() => return Err(purged_scope_status(&err)),
            Err(err) => return Ok(Err(err)),
        };
        follow_up
            .notification_sender
            .branch_created(repository_id, branch)
            .await;
        follow_up
            .hook_dispatcher
            .spawn_post(HookPoint::BranchCreate, follow_up.hook_context);
        follow_up
            .instrument_provider
            .counter("num_branches_created")
            .add(1, &[]);
        Ok(Ok(branch))
    });
    task.map(Result::flatten)
}

/// The scope a create with `stack` in `repository` gives its branch: `named`, where the request
/// names one, which must be a live scope of the repository, as the default scope is, and otherwise
/// the scope the branch inherits from `stack` ([`lore_revision::branch::inherited_scope`]), which
/// the create checks isn't purged. The default scope is given as `None`.
///
/// Answers `FailedPrecondition` where `named` is an unknown or archived scope, `ResourceExhausted`
/// where a read is throttled, and `Internal` where a read fails. Writes nothing.
async fn new_branch_scope(
    repository: &Arc<lore_revision::repository::RepositoryContext>,
    named: Option<lore_revision::scope::ScopeId>,
    stack: &[lore_base::types::BranchPoint],
) -> Result<lore_revision::branch::CreateScope, Status> {
    let Some(named) = named else {
        return lore_revision::branch::inherited_scope(repository.clone(), stack)
            .await
            .filter_slow_down()?
            .map(lore_revision::branch::CreateScope::InheritedUnpurged)
            .warn_map_err(|err| Status::internal(err.to_string()));
    };
    let live = lore_revision::scope::is_live(repository.clone(), named)
        .await
        .filter_slow_down()?
        .warn_map_err(|err| Status::internal(err.to_string()))?;
    if !live {
        return Err(Status::failed_precondition(format!(
            "The scope {named} is not a live scope of the repository"
        )));
    }
    let named = (named != lore_revision::scope::default_scope_id(repository.id)).then_some(named);
    Ok(lore_revision::branch::CreateScope::Named(named))
}

/// The status of a create refused with `err` because the branch would be in a scope a purge removed
/// or is removing, which names the scope as `err` describes it ([`described`]).
fn purged_scope_status(err: &BranchError) -> Status {
    Status::failed_precondition(format!(
        "The branch's scope is purged or being purged ({}): name another scope to restore or \
         create the branch, or merge the branch by its ID",
        described(err)
    ))
}

/// The message of `err`, followed by the last context its trace holds: the scope, for the errors
/// the scope writes and the purged-scope check of a branch create build.
pub(crate) fn described(err: &(impl lore_error_set::HasTrace + std::fmt::Display)) -> String {
    match err
        .trace()
        .locations()
        .iter()
        .rev()
        .find_map(|location| location.context())
    {
        Some(context) => format!("{err}: {context}"),
        None => err.to_string(),
    }
}

/// Archives `branch` in `repository`, as `lore_revision::branch::delete` does, in a task that runs
/// to its end ([`run_detached`]). Once the archive succeeds, the task sends its notification,
/// spawns its post hooks and counts it, with what `follow_up` holds. A request dropped part way
/// stops neither a settle nor an archive between its writes, nor what follows them.
///
/// Not an `async fn`, which would hold its arguments until its first poll, and spawn only then.
pub(crate) fn delete_branch_detached(
    repository: Arc<lore_revision::repository::RepositoryContext>,
    branch: lore_revision::lore::BranchId,
    follow_up: BranchWriteFollowUp<impl InstrumentProvider + Send + 'static>,
) -> impl Future<Output = Result<Result<(), BranchError>, Status>> {
    run_detached("branch delete", async move {
        let repository_id = repository.id;
        lore_revision::branch::delete_stacked_in_debug(repository, branch).await?;
        follow_up
            .notification_sender
            .branch_deleted(repository_id, branch)
            .await;
        follow_up
            .hook_dispatcher
            .spawn_post(HookPoint::BranchDelete, follow_up.hook_context);
        follow_up
            .instrument_provider
            .counter("num_branches_deleted")
            .add(1, &[]);
        Ok::<_, BranchError>(())
    })
}

/// Spawns `task`, named `what` in errors, in the current span, and answers its output. A request
/// dropped part way, at its deadline or by its client, drops only the task's `JoinHandle`, which
/// detaches the task, so the task isn't stopped between its writes. A task that panics fails as
/// internal, with a warning.
///
/// Not an `async fn`, which would hold `task` in its future as well as spawn it: the task starts
/// at the call, and the answer holds only its handle.
#[lore_macro::test_pub]
pub(crate) fn run_detached<T: Send + 'static>(
    what: &'static str,
    task: impl Future<Output = T> + Send + 'static,
) -> impl Future<Output = Result<T, Status>> {
    let handle = lore_base::lore_spawn!(tracing::Instrument::in_current_span(
        crate::util::core_hop::outliving_request(task)
    ));
    async move {
        handle.await.map_err(|err| {
            warn_error_to_status(&err, |err| {
                Status::internal(format!("The {what}'s task failed: {err}"))
            })
        })
    }
}

pub(crate) fn metadata_to_attribute(
    metadata: &MetadataMap,
    extensions: &Extensions,
) -> Result<AttributeMap, Status> {
    let repository = get_repository(metadata)?;
    let attr_map = AttributeMap::default();
    attr_map.insert(repository);

    // Both halves of the verified token, so a handler working from the
    // attribute map (copy's source check) can rebuild a `VerifiedToken`.
    if let Ok(token) = get_authorization(extensions) {
        attr_map.insert(token);
    }
    if let Some(raw) = extensions.get::<RawToken>() {
        attr_map.insert(raw.clone());
    }

    Ok(attr_map)
}

pub fn interpret_streaming_error(err: Status) -> Status {
    // Surfaced from tonic crate src/codec/decode.rs
    // An abrupt client error has occurred where they were streaming data then suddenly
    // they have dropped.
    if err.code() == Code::Internal && err.message() == "Unexpected EOF decoding stream." {
        return Status::invalid_argument(format!("Probable client disconnect: {}", err.message()));
    }

    err
}

pub(crate) async fn send_err<T>(status: Status, tx: Sender<Result<T, Status>>) {
    let rpc_status_code = rpc_code_to_str(&status.code());

    if is_code_considered_server_error(&status.code()) {
        warn!(response = ?status, rpc_status_code, "GRPC service send_err - server error");
    } else {
        info!(response = ?status, rpc_status_code, "GRPC service send_err - user error");
    }
    if let Err(e) = tx.send(Err(status)).await {
        debug!(send_error = ?e, "GRPC service error performing send_err");
    }
}

/// Warns if the status code is a server error — call at unified response points so internal failures are observable even when the error path didn't go through `warn_error_to_status`.
pub(crate) fn log_server_error(status: &Status) {
    if is_code_considered_server_error(&status.code()) {
        warn!(
            response = ?status,
            rpc_status_code = rpc_code_to_str(&status.code()),
            "GRPC handler server error response",
        );
    }
}

/// What the caller's grants allow for administering a repository, before
/// the recorded creator is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepositoryAdministration {
    /// `owner` or `admin`; also `write` without a verified token, where there
    /// is no identity to compare with the creator: every caller is
    /// `<unknown>` while the recorded creator is whatever identity the client
    /// sent at create.
    Permitted,
    /// `write`: permitted only to the recorded creator.
    CreatorOnly,
    Denied,
    /// The caller's enumerated grants do not reach the repository at all. A
    /// handler whose refusal would tell an existing repository from a missing
    /// one answers this as the missing one.
    Unreachable,
}

impl RepositoryAdministration {
    pub fn permits(self, creator: &str, user_id: &str) -> bool {
        match self {
            Self::Permitted => true,
            Self::CreatorOnly => creator == user_id,
            Self::Denied | Self::Unreachable => false,
        }
    }
}

/// Answered from the grants the partition-access layer enumerated for
/// `repository` when the request carries them, else from one enumeration,
/// else per action ([`caller_grants`]). `Err` when a check failed rather than
/// denied.
pub async fn repository_administration(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
    repository: RepositoryId,
) -> Result<RepositoryAdministration, Status> {
    let token = get_verified_token(extensions);
    let Some(grants) = caller_grants(&**authorizer, extensions, token.as_ref(), repository).await?
    else {
        return Ok(RepositoryAdministration::Denied);
    };
    let grants = grants.held();
    if grants.is_some_and(|grants| !grants.reachable()) {
        return Ok(RepositoryAdministration::Unreachable);
    }
    let permits = async |action| {
        permits_with(&**authorizer, grants, token.as_ref(), repository, action).await
    };
    Ok(
        if permits(Action::Owner).await? || permits(Action::Admin).await? {
            RepositoryAdministration::Permitted
        } else if !permits(Action::Write).await? {
            RepositoryAdministration::Denied
        } else if token.is_none() {
            RepositoryAdministration::Permitted
        } else {
            RepositoryAdministration::CreatorOnly
        },
    )
}

/// Whether the caller holds `owner` or `admin` on `repository`, which waives a lock's ownership
/// check and grants past what only those roles may override. Up to two questions of the
/// authorizer, answered in memory where the request carries the partition-access layer's grants.
pub async fn is_elevated(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
    repository: RepositoryId,
) -> Result<bool, Status> {
    Ok(authorizer
        .permits(extensions, repository, Action::Owner)
        .await?
        || authorizer
            .permits(extensions, repository, Action::Admin)
            .await?)
}

/// Whether the caller may act for another user's lock in `repository`: conclude its session,
/// and count as its session on its holder branch. An `owner`, an `admin`, or a caller granted
/// [`Action::ConcludeOnBehalf`] may. Without authentication no caller holds any of them: every
/// caller is the same user, or, on a server that trusts unsigned identities, the user its unsigned
/// token names, which no check verifies. A caller compares the lock's user with its own first and
/// asks this only where they differ.
///
/// Answered as [`repository_administration`] is, from [`caller_grants`]: in memory where the
/// request carries the partition-access layer's grants, from one enumeration otherwise, and per
/// action, up to three questions, of an authorizer that can't enumerate. `Err` when a check
/// failed rather than denied.
pub async fn may_act_on_behalf(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
    repository: RepositoryId,
) -> Result<bool, Status> {
    let token = get_verified_token(extensions);
    let Some(grants) = caller_grants(&**authorizer, extensions, token.as_ref(), repository).await?
    else {
        return Ok(false);
    };
    for action in [Action::Owner, Action::Admin, Action::ConcludeOnBehalf] {
        if permits_with(
            &**authorizer,
            grants.held(),
            token.as_ref(),
            repository,
            action,
        )
        .await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// How a caller's action checks are answered once [`caller_grants`] hasn't denied the caller.
enum CallerGrants<'a> {
    /// From the caller's grants, in memory: borrowed from the request where the partition-access
    /// layer enumerated them, owned where enumerated here.
    Held(Cow<'a, Grants>),
    /// By the authorizer, which can't enumerate, one question per action.
    PerAction,
}

impl CallerGrants<'_> {
    /// The grants that answer each action check in memory, `None` where the authorizer is asked.
    fn held(&self) -> Option<&Grants> {
        match self {
            Self::Held(grants) => Some(grants),
            Self::PerAction => None,
        }
    }
}

/// The grants of the caller of `extensions`, holding `token`, on `repository`, for a run of action
/// checks: those the partition-access layer enumerated when the request carries them for
/// `repository`, at no cost, else one enumeration by `authorizer`. `None` where the authorizer
/// denied the enumeration, and `Err` where it failed rather than denied.
async fn caller_grants<'a>(
    authorizer: &dyn RepositoryAuthorizer,
    extensions: &'a Extensions,
    token: Option<&VerifiedToken<'_>>,
    repository: RepositoryId,
) -> Result<Option<CallerGrants<'a>>, Status> {
    if let Some(grants) = extensions
        .get::<PartitionGrants>()
        .filter(|grants| grants.repository_id == repository)
    {
        return Ok(Some(CallerGrants::Held(Cow::Borrowed(&grants.grants))));
    }
    match authorizer.granted_actions(token, repository).await {
        Ok(Some(grants)) => Ok(Some(CallerGrants::Held(Cow::Owned(grants)))),
        Ok(None) => Ok(Some(CallerGrants::PerAction)),
        Err(status) if is_denial(&status) => Ok(None),
        Err(status) => Err(status),
    }
}

/// Whether `user_id` may administer `repository`, recorded as created by
/// `creator`, per [`RepositoryAdministration`]. `Err` when a check failed
/// rather than denied.
pub async fn may_administer_repository(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
    repository: RepositoryId,
    creator: &str,
    user_id: &str,
) -> Result<bool, Status> {
    Ok(
        repository_administration(authorizer, extensions, repository)
            .await?
            .permits(creator, user_id),
    )
}

/// The metadata of `repository`, refused with `not_found` where the repository or its metadata
/// doesn't exist, and as [`found_or_status`] says where a read fails. Reads only, so it does not
/// repair the name mapping and may run before the caller is authorized.
pub async fn read_repository_metadata(
    repository: Arc<lore_revision::repository::RepositoryContext>,
) -> Result<lore_revision::metadata::Metadata, Status> {
    let hash = found_or_status(
        lore_revision::repository::metadata_hash(repository.clone()).await,
        repository_missing,
    )?;
    found_or_status(
        lore_revision::metadata::Metadata::deserialize(repository, hash).await,
        repository_missing,
    )
}

/// The answer for a repository that doesn't exist, or whose metadata doesn't.
fn repository_missing<E>(_err: &E) -> Status {
    Status::not_found("Repository does not exist")
}

/// The metadata blob `hash` names in `repository`, which a metadata write says it replaces, refused
/// as [`read_named_metadata`] refuses it. The zero hash names no metadata, and reads as empty without
/// asking the store.
#[inline]
pub(crate) fn read_current_metadata(
    repository: Arc<lore_revision::repository::RepositoryContext>,
    hash: Hash,
) -> impl Future<Output = Result<lore_revision::metadata::Metadata, Status>> {
    read_named_metadata(repository, hash, "current")
}

/// The metadata blob `hash` names in `repository`, which a metadata write proposes to store,
/// refused as [`read_named_metadata`] refuses it, and with `invalid_argument` where
/// [`refuse_doubled_keys`] refuses it.
///
/// Returns the read's future with the check mapped onto its output, so it holds nothing beside
/// the read.
#[inline]
pub fn read_proposed_metadata(
    repository: Arc<lore_revision::repository::RepositoryContext>,
    hash: Hash,
) -> impl Future<Output = Result<lore_revision::metadata::Metadata, Status>> {
    read_named_metadata(repository, hash, "proposed").map(|read| {
        let metadata = read?;
        refuse_doubled_keys(&metadata)?;
        Ok(metadata)
    })
}

/// The metadata blob `hash` names in `repository`, which a metadata write names as `named`, refused
/// with `invalid_argument` where the store doesn't hold it, or holds content there that this build
/// can't take for metadata: something else, a newer version, or more than metadata can be. A read
/// that fails, or finds damaged content, answers as [`found_or_status`] does.
///
/// As in [`read_named_state`], a second read tells content of another kind from damaged content
/// ([`holds_intact`]).
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn read_named_metadata(
    repository: Arc<lore_revision::repository::RepositoryContext>,
    hash: Hash,
    named: &'static str,
) -> impl Future<Output = Result<lore_revision::metadata::Metadata, Status>> {
    async move {
        let refused = |err: &lore_revision::metadata::MetadataError| {
            Status::invalid_argument(format!("failed to deserialize {named} metadata: {err}"))
        };
        let read = lore_revision::metadata::Metadata::deserialize(repository.clone(), hash).await;
        if let Err(err) = &read
            && is_damaged(err)
            && Box::pin(holds_intact(repository, hash)).await?
        {
            return Err(refused(err));
        }
        found_or_status(read, refused)
    }
}

/// Refuses `proposed`, metadata a client offers to be stored in place of `current`, with
/// `not_found` where an address value it adds names content the immutable store of `repository`
/// does not hold whole or whose fragment lists are malformed, as
/// [`lore_storage::defragment::check_held`] checks it without reading the content, and with
/// `internal` where the store fails. An address value `current` holds is not checked again.
pub async fn validate_binary_blobs(
    repository: &lore_revision::repository::RepositoryContext,
    current: &lore_revision::metadata::Metadata,
    proposed: &lore_revision::metadata::Metadata,
) -> Result<(), Status> {
    let mut held = current.address_values();
    held.sort_unstable();
    let mut added = proposed.address_values();
    added.sort_unstable();
    added.dedup();
    added.retain(|address| held.binary_search(address).is_err());

    let store = repository.immutable_store();
    let options = lore_revision::immutable::read_options_from_repository(repository).with_cache();
    let mut check = lore_storage::defragment::HeldCheck::default();
    for address in added {
        check_request_cancelled()?;
        match lore_storage::defragment::check_held(
            &store,
            repository.id,
            address,
            options,
            &mut check,
        )
        .await
        .filter_cancelled()?
        .filter_slow_down()?
        {
            Ok(()) => {}
            Err(err) if err.is_address_not_found() || err.is_invalid_arguments() => {
                return Err(Status::not_found(format!(
                    "binary blob not found: {address}"
                )));
            }
            Err(err) => {
                return Err(warn_error_to_status(&err, |err| {
                    Status::internal(format!("failed to check binary blob {address}: {err}"))
                }));
            }
        }
    }
    Ok(())
}

/// Refuses `metadata`, which a client offers to be stored, with `invalid_argument` where it holds
/// a key more than once.
pub fn refuse_doubled_keys(metadata: &lore_revision::metadata::Metadata) -> Result<(), Status> {
    metadata
        .check_unique_keys()
        .map_err(|err| Status::invalid_argument(err.to_string()))
}

/// The creator recorded in `repository`'s metadata, read as [`read_repository_metadata`] reads.
pub async fn repository_creator(
    repository: Arc<lore_revision::repository::RepositoryContext>,
) -> Result<String, Status> {
    let metadata = read_repository_metadata(repository).await?;
    metadata
        .get_string(lore_revision::repository::CREATOR)
        .map(str::to_string)
        .warn_map_err(|err| Status::internal(format!("Failed to read repository metadata: {err}")))
}

/// Refuses with `permission_denied` unless the caller may administer
/// `repository` or holds [`Action::SetProtected`]. The recorded creator is
/// read only when the decision rests on it.
pub async fn require_branch_protection_administration(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    extensions: &Extensions,
    repository: Arc<lore_revision::repository::RepositoryContext>,
    user_id: &str,
) -> Result<(), Status> {
    if authorizer
        .permits(extensions, repository.id, Action::SetProtected)
        .await?
    {
        return Ok(());
    }
    let permitted = match repository_administration(authorizer, extensions, repository.id).await? {
        RepositoryAdministration::Permitted => true,
        RepositoryAdministration::CreatorOnly => repository_creator(repository).await? == user_id,
        RepositoryAdministration::Denied | RepositoryAdministration::Unreachable => false,
    };
    if permitted {
        Ok(())
    } else {
        info!(user_id, "Repository administration refused");
        Err(Status::permission_denied(
            "Not permitted to change branch protection",
        ))
    }
}

/// Whether the caller may perform `action` on the partition the request's
/// metadata names, answered from the partition-access layer's grants when
/// present. Denial is the uniform [`no_repository_access_status`].
pub async fn require_action<T>(
    authorizer: &Arc<dyn RepositoryAuthorizer>,
    request: &tonic::Request<T>,
    action: Action,
) -> Result<(), Status> {
    let repository = get_repository(request.metadata())?;
    if authorizer
        .permits(request.extensions(), repository, action)
        .await?
    {
        Ok(())
    } else {
        Err(no_repository_access_status())
    }
}

pub fn extract_correlation_id<B>(request: &tonic::Request<B>) -> Option<String> {
    match request.metadata().get(CORRELATION_ID_HEADER) {
        Some(val) => val.to_str().map(|s| s.to_string()).ok(),
        None => None,
    }
}

pub fn extract_authorization_header<B>(request: &tonic::Request<B>) -> Option<String> {
    request
        .metadata()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .map(|s| s.to_string())
}

pub fn rpc_code_to_str(code: &Code) -> &'static str {
    match code {
        Code::Ok => "Ok",
        Code::Cancelled => "Cancelled",
        Code::Unknown => "Unknown",
        Code::InvalidArgument => "InvalidArgument",
        Code::DeadlineExceeded => "DeadlineExceeded",
        Code::NotFound => "NotFound",
        Code::AlreadyExists => "AlreadyExists",
        Code::PermissionDenied => "PermissionDenied",
        Code::ResourceExhausted => "ResourceExhausted",
        Code::FailedPrecondition => "FailedPrecondition",
        Code::Aborted => "Aborted",
        Code::OutOfRange => "OutOfRange",
        Code::Unimplemented => "Unimplemented",
        Code::Internal => "Internal",
        Code::Unavailable => "Unavailable",
        Code::DataLoss => "DataLoss",
        Code::Unauthenticated => "Unauthenticated",
    }
}

pub trait ServerResultExt<T, E> {
    fn warn_map_err<Callback>(self, map: Callback) -> Result<T, Status>
    where
        Callback: FnOnce(&E) -> Status;
}

impl<T, E> ServerResultExt<T, E> for Result<T, E>
where
    E: std::error::Error,
{
    fn warn_map_err<Callback>(self, map: Callback) -> Result<T, Status>
    where
        Callback: FnOnce(&E) -> Status,
    {
        match self {
            Ok(t) => Ok(t),
            Err(error) => {
                let response = warn_error_to_status(&error, map);
                Err(response)
            }
        }
    }
}

/// `code` carrying an `ErrorInfo` of `reason` with the metadata entry `metadata` where one is
/// given, as the rich error model encodes it. An `ErrorInfo`'s type URL alone is 40 bytes, before
/// its domain and reason, so the details are never 32 or 48 bytes long, the lengths of a branch
/// latest and an address a client reads from the details of other refusals.
pub(crate) fn refusal(
    code: Code,
    reason: ErrorReason,
    metadata: Option<(&str, String)>,
    message: &str,
) -> Status {
    Status::with_error_details(
        code,
        message,
        ErrorDetails::with_error_info(
            reason.as_str_name(),
            LORE_ERROR_DOMAIN,
            metadata
                .map(|(key, value)| (key.to_string(), value))
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
        ),
    )
}

pub fn warn_error_to_status<E, Callback>(error: &E, map: Callback) -> Status
where
    E: std::error::Error,
    Callback: FnOnce(&E) -> Status,
{
    let response = map(error);
    warn_mapped_error_status(error, &response);
    response
}

pub fn warn_mapped_error_status<E>(error: &E, response: &Status)
where
    E: std::error::Error,
{
    if !is_code_considered_server_error(&response.code()) {
        return;
    }
    let rpc_status_code = rpc_code_to_str(&response.code());
    warn!(?error, ?response, rpc_status_code, "error status");
}

/// Converts a [`HookError`] into a [`tonic::Status`].
///
/// Maps [`StatusCode`] variants to their corresponding gRPC status codes. A
/// timeout maps to `UNAVAILABLE`, so the client may retry. Other non-rejection
/// errors (panic, execution failure) map to `INTERNAL`.
pub fn hook_error_to_status(error: HookError) -> Status {
    match &error {
        HookError::Rejected {
            message, status, ..
        } => match status {
            StatusCode::PermissionDenied => Status::permission_denied(message),
            StatusCode::FailedPrecondition => Status::failed_precondition(message),
            StatusCode::ResourceExhausted => Status::resource_exhausted(message),
            StatusCode::InvalidArgument => Status::invalid_argument(message),
            StatusCode::Aborted => Status::aborted(message),
            StatusCode::Internal => Status::internal(message),
            StatusCode::Unavailable => Status::unavailable(message),
        },
        HookError::Timeout { .. } => Status::unavailable(error.to_string()),
        _ => Status::internal(error.to_string()),
    }
}

pub fn no_repository_access_status() -> Status {
    Status::permission_denied("Unauthorized")
}

/// What an authorization check answers with when its own bound elapses,
/// wherever that check is made. A server condition rather than a denial, and
/// worded apart from a handler timeout so that which of the two elapsed stays
/// legible in logs and metrics.
pub fn authorization_timeout_status() -> Status {
    Status::deadline_exceeded("Authorization timeout exceeded")
}

/// Runs a request handler with a deadline.
///
/// At the deadline the handler is cancelled, not dropped: it runs on to its next cancellation
/// check, so a write it has started is never cut off part way. A handler that still fails as
/// cancelled reports the timeout as `DEADLINE_EXCEEDED`, unless its request was cancelled before
/// the deadline, and one that completes regardless keeps its result.
pub fn timeout_grpc<T, F>(duration: Duration, fut: F) -> TimeoutGrpc<F>
where
    F: Future<Output = Result<T, Status>>,
{
    TimeoutGrpc {
        handler: fut,
        sleep: sleep(duration),
        duration,
        deadline: None,
        elapsed: false,
    }
}

/// The future [`timeout_grpc`] returns. It holds the handler future once, in place.
#[pin_project]
pub struct TimeoutGrpc<F> {
    #[pin]
    handler: F,
    #[pin]
    sleep: Sleep,
    duration: Duration,
    /// The handler's cancellation: a child of the request's, made on first poll.
    deadline: Option<Cancellation>,
    elapsed: bool,
}

impl<T, F> Future for TimeoutGrpc<F>
where
    F: Future<Output = Result<T, Status>>,
{
    type Output = Result<T, Status>;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let deadline = this.deadline.get_or_insert_with(|| {
            request_cancellation().map_or_else(Cancellation::new, |request| request.child())
        });
        let handler = this.handler;
        if let Poll::Ready(result) =
            poll_with_request_cancellation(deadline.clone(), || handler.poll(cx))
        {
            return Poll::Ready(match result {
                // The deadline fired first, so the timeout is reported even if the client has
                // also gone: nobody receives the status then, but metrics and logs record it.
                Err(status) if *this.elapsed && status.code() == Code::Cancelled => Err(
                    Status::deadline_exceeded("Request handler timeout exceeded"),
                ),
                result => result,
            });
        }
        // A request its client has already left has no deadline left to miss, so the client's
        // own status stands. Only this future cancels `deadline` alone.
        if !*this.elapsed && !deadline.is_cancelled() && this.sleep.poll(cx).is_ready() {
            warn!(
                timeout_ms = this.duration.as_millis(),
                "Request handler timeout exceeded, cancelling"
            );
            *this.elapsed = true;
            // Wakes the handler if it waits for cancellation, so it is polled again to see it.
            deadline.cancel();
        }
        Poll::Pending
    }
}

pub trait FilterSlowDownExt<T, E> {
    fn filter_slow_down(self) -> Result<Result<T, E>, Status>;
}

/// Implements [`FilterSlowDownExt`] for error sets that declare a `SlowDown`
/// variant: the backpressure signal becomes `RESOURCE_EXHAUSTED`, and every
/// other outcome passes through for the caller to match on.
macro_rules! impl_filter_slow_down {
    ($($error:ty),+ $(,)?) => {
        $(
            impl<T> FilterSlowDownExt<T, $error> for Result<T, $error> {
                fn filter_slow_down(self) -> Result<Result<T, $error>, Status> {
                    if let Err(err) = &self
                        && err.is_slow_down()
                    {
                        return Err(Status::resource_exhausted(err.to_string()));
                    }
                    Ok(self)
                }
            }
        )+
    };
}

impl_filter_slow_down!(
    BranchError,
    BranchMetadataError,
    CommitError,
    DiffError,
    FindError,
    ImmutableError,
    LinkError,
    MetadataError,
    RepositoryError,
    RepositoryMetadataError,
    ScopeError,
    StateError,
    StorageError,
    StoreError,
);

/// Fails with `CANCELLED` once the request being served has been cancelled, whether or not the
/// caller has entered the request's execution context yet.
///
/// Call it only where returning leaves no partial write behind, as with
/// [`lore_revision::runtime::check_cancelled`].
pub fn check_request_cancelled() -> Result<(), Status> {
    if request_is_cancelled() {
        return Err(Status::cancelled(Cancelled.to_string()));
    }
    Ok(())
}

/// `stream`, ending once the request being served is cancelled rather than at its next message.
pub fn until_request_cancelled<S: Stream>(stream: S) -> UntilCancelled<S> {
    UntilCancelled {
        stream,
        cancellation: request_cancellation(),
        waiting: None,
        ended: false,
    }
}

/// The stream [`until_request_cancelled`] returns. Each poll reads the cancellation's flags
/// before polling the inner stream, and only an inner stream that is waiting also waits on the
/// cancellation, so a message costs no lock.
#[pin_project]
pub struct UntilCancelled<S> {
    #[pin]
    stream: S,
    cancellation: Option<Cancellation>,
    #[pin]
    waiting: Option<lore_revision::runtime::CancellationWait>,
    ended: bool,
}

impl<S: Stream> Stream for UntilCancelled<S> {
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<S::Item>> {
        let mut this = self.project();
        if *this.ended {
            return Poll::Ready(None);
        }
        if this
            .cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            *this.ended = true;
            return Poll::Ready(None);
        }
        if let Poll::Ready(item) = this.stream.poll_next(cx) {
            *this.ended = item.is_none();
            return Poll::Ready(item);
        }
        let Some(cancellation) = this.cancellation.as_ref() else {
            return Poll::Pending;
        };
        if this.waiting.is_none() {
            this.waiting.set(Some(cancellation.cancelled()));
        }
        if let Some(waiting) = this.waiting.as_pin_mut()
            && waiting.poll(cx).is_ready()
        {
            *this.ended = true;
            return Poll::Ready(None);
        }
        Poll::Pending
    }
}

pub trait FilterCancelledExt<T, E> {
    fn filter_cancelled(self) -> Result<Result<T, E>, Status>;
}

/// Implements [`FilterCancelledExt`] for error sets that declare a `Cancelled` variant: an
/// operation that stopped because nobody waits for it any more becomes `CANCELLED`, and every
/// other outcome passes through for the caller to match on.
macro_rules! impl_filter_cancelled {
    ($($error:ty),+ $(,)?) => {
        $(
            impl<T> FilterCancelledExt<T, $error> for Result<T, $error> {
                fn filter_cancelled(self) -> Result<Result<T, $error>, Status> {
                    if let Err(err) = &self
                        && err.is_cancelled()
                    {
                        return Err(Status::cancelled(err.to_string()));
                    }
                    Ok(self)
                }
            }
        )+
    };
}

impl_filter_cancelled!(
    BranchError,
    BranchMetadataError,
    CommitError,
    DiffError,
    FindError,
    ImmutableError,
    LinkError,
    MetadataError,
    RepositoryError,
    RepositoryMetadataError,
    ScopeError,
    StateError,
    StorageError,
    StoreError,
);

/// Converts a failed result into `Ok(None)` when `discard` accepts the error,
/// and into a [`Status`] otherwise.
///
/// The failing path routes through [`FilterSlowDownExt::filter_slow_down`] and
/// [`FilterCancelledExt::filter_cancelled`] first, so an error that carries its
/// own status keeps it and only the remainder is reported as internal. A caller
/// that can act on `None` keeps that path without also discarding the errors it
/// cannot act on.
pub fn none_or_status<T, E>(
    result: Result<T, E>,
    discard: impl FnOnce(&E) -> bool,
) -> Result<Option<T>, Status>
where
    Result<T, E>: FilterSlowDownExt<T, E> + FilterCancelledExt<T, E>,
    E: std::error::Error,
{
    match result.filter_slow_down()?.filter_cancelled()? {
        Ok(value) => Ok(Some(value)),
        Err(err) if discard(&err) => Ok(None),
        Err(err) => Err(warn_error_to_status(&err, |err| {
            Status::internal(err.to_string())
        })),
    }
}

/// What a call reads to answer for one record, or the status `absent` answers where the record or its
/// content doesn't exist ([`is_absent`]). A throttled read answers `RESOURCE_EXHAUSTED`, a cancelled
/// one `CANCELLED`, and any other failure, damaged content among them, `INTERNAL`, with a warning.
#[lore_macro::test_pub]
pub(crate) fn found_or_status<T, E>(
    read: Result<T, E>,
    absent: impl FnOnce(&E) -> Status,
) -> Result<T, Status>
where
    Result<T, E>: FilterSlowDownExt<T, E> + FilterCancelledExt<T, E>,
    E: FfiError + std::error::Error,
{
    found_or(read, absent, |err| Status::internal(err.to_string()))
}

/// [`found_or_status`], with the `INTERNAL` status `failed` answers for a read that failed.
pub(crate) fn found_or<T, E>(
    read: Result<T, E>,
    absent: impl FnOnce(&E) -> Status,
    failed: impl FnOnce(&E) -> Status,
) -> Result<T, Status>
where
    Result<T, E>: FilterSlowDownExt<T, E> + FilterCancelledExt<T, E>,
    E: FfiError + std::error::Error,
{
    read.filter_slow_down()?
        .filter_cancelled()?
        .warn_map_err(|err| {
            if is_absent(err) {
                absent(err)
            } else {
                failed(err)
            }
        })
}

/// The state of `revision`, which a request names, refused with `invalid_argument` and `refusal`
/// where the store doesn't hold it, or holds content there that isn't a revision, such as a file's.
/// A read that fails, or finds damaged content or a revision in a format this build doesn't read,
/// answers as [`found_or_status`] does.
///
/// The read of a state fails alike for damaged content and content that isn't a revision, so a
/// second read, of the content as it is, tells the two apart ([`held_fragment`]). It's boxed, as only
/// that failure makes it. Where it is throttled or cancelled, the call answers so.
pub(crate) async fn read_named_state(
    repository: &Arc<lore_revision::repository::RepositoryContext>,
    revision: Hash,
    refusal: &'static str,
) -> Result<Arc<lore_revision::state::State>, Status> {
    let read = lore_revision::state::State::deserialize(repository.clone(), revision).await;
    if read.as_ref().is_err_and(is_damaged)
        && let HeldFragment::Intact(_, content) =
            Box::pin(held_fragment(repository.clone(), revision)).await?
        && !StateData::read_from_bytes(&content).is_ok_and(|state| state.has_state_magic())
    {
        return Err(Status::invalid_argument(refusal));
    }
    found_or_status(read, |_err| Status::invalid_argument(refusal))
}

/// Whether what the store holds of the content `hash` names is as it was written: the payload of its
/// root fragment, and of each leaf of a fragment list, is what its hash names, and the list's record
/// claims the size its last leaf ends at, which no hash covers. Of a list for content larger than
/// metadata can be, which is no metadata whatever it holds, only the last leaf is read. Damage is
/// logged as a warning.
///
/// The leaves are read in order, up to the first that is a list itself or isn't as long as the range
/// the list gives it. Metadata isn't stored so, and the list says so itself, so the content counts as
/// intact, except where the last leaf has another length: a record that claims a wrong size looks the
/// same, and counts as damage. So what is read stays within the size of metadata and one fragment
/// more, whatever the list names. A leaf the store doesn't hold is passed over, as absent content
/// isn't damaged. A read that is throttled or cancelled answers as [`held_fragment`] says.
async fn holds_intact(
    repository: Arc<lore_revision::repository::RepositoryContext>,
    hash: Hash,
) -> Result<bool, Status> {
    let HeldFragment::Intact(root, payload) = held_fragment(repository.clone(), hash).await? else {
        return Ok(false);
    };
    if !is_fragment_list(&root) {
        return Ok(true);
    }
    let size = root.size_content;
    let list = match checked_list(&root, payload) {
        Ok(list) => list,
        Err(err) => {
            warn!(%hash, size, ?err, "A fragment list a request names is damaged");
            return Ok(false);
        }
    };
    let entries = list.references();
    let last = entries.len() - 1;
    let first = if size > METADATA_MAX_SIZE as u64 {
        last
    } else {
        0
    };
    for index in first..=last {
        check_request_cancelled()?;
        let entry = entries[index];
        if entry.is_hole() {
            continue;
        }
        let leaf = match held_fragment(repository.clone(), entry.hash).await? {
            HeldFragment::Intact(leaf, _payload) if !is_fragment_list(&leaf) => leaf,
            HeldFragment::Intact(..) => return Ok(true),
            HeldFragment::Absent => continue,
            HeldFragment::Damaged => return Ok(false),
        };
        let end = entries
            .get(index + 1)
            .map_or(list.level_end, |next| next.offset_content);
        if leaf.size_content != end - entry.offset_content {
            if index == last {
                warn!(%hash, size, "A fragment list a request names claims a wrong size");
            }
            return Ok(index != last);
        }
    }
    Ok(true)
}

/// Whether `fragment` holds a list of fragments, not content.
fn is_fragment_list(fragment: &Fragment) -> bool {
    (fragment.flags & FragmentFlags::PayloadFragmented) != 0
}

/// What the store holds of the fragment a hash names.
enum HeldFragment {
    /// The fragment and its expanded payload, which is what the hash names.
    Intact(Fragment, Bytes),
    /// Nothing.
    Absent,
    /// Another payload, or one that fails to read.
    Damaged,
}

/// What the store holds of the fragment `hash` names, a damaged one or a failed read logged as a
/// warning. A throttled read answers `RESOURCE_EXHAUSTED` and a cancelled one `CANCELLED`, as what
/// the store holds isn't known.
async fn held_fragment(
    repository: Arc<lore_revision::repository::RepositoryContext>,
    hash: Hash,
) -> Result<HeldFragment, Status> {
    let options = lore_revision::immutable::read_options_from_repository(&repository);
    let read =
        lore_revision::immutable::load_root(repository, Address::zero_context_hash(hash), options)
            .await;
    Ok(match read.filter_slow_down()?.filter_cancelled()? {
        Ok((fragment, payload)) if lore_storage::hash_slice(&payload) == hash => {
            HeldFragment::Intact(fragment, payload)
        }
        Ok(_) => {
            warn!(%hash, "A fragment of content a request names isn't what its hash names");
            HeldFragment::Damaged
        }
        Err(err) if is_absent(&err) => HeldFragment::Absent,
        Err(err) => {
            warn!(%hash, ?err, "Failed to read a fragment of content a request names");
            HeldFragment::Damaged
        }
    })
}

/// One record of a listing, from what reading it answered, or `None` where the listing goes on
/// without it: a record that doesn't exist ([`is_absent`]), and one that is damaged
/// ([`is_damaged`]), so that it can't fail the listing for everyone. Each is logged as the `record`
/// of `id`, a damaged one as a warning. Any other failure fails the listing, since the caller can't
/// tell a short listing from a whole one: a throttled read with `RESOURCE_EXHAUSTED`, a cancelled
/// one with `CANCELLED`, and any other with `INTERNAL` and a message that names the record and the
/// cause. It isn't logged here, as every record of a listing can fail: the listing logs the failure
/// it answers.
#[lore_macro::test_pub]
pub(crate) fn listed_record<T, E>(
    read: Result<T, E>,
    record: &'static str,
    id: impl std::fmt::Display,
) -> Result<Option<T>, Status>
where
    Result<T, E>: FilterSlowDownExt<T, E> + FilterCancelledExt<T, E>,
    E: FfiError + std::error::Error + 'static,
{
    match read.filter_slow_down()?.filter_cancelled()? {
        Ok(value) => Ok(Some(value)),
        Err(err) if is_absent(&err) => {
            debug!(record, %id, ?err, "Listing without a record that doesn't exist");
            Ok(None)
        }
        Err(err) if is_damaged(&err) => {
            warn!(record, %id, ?err, "Listing without a damaged record");
            Ok(None)
        }
        Err(err) => Err(Status::internal(format!(
            "reading the {record} {id}: {err}"
        ))),
    }
}

/// Reads a revision hash out of a request's `signature` field, refusing a
/// signature that is not a whole one.
///
/// A partial hash signature is a request the server cannot act on rather than a
/// revision it looked for and did not find, so it is refused as
/// `FAILED_PRECONDITION`: retrying it unchanged fails the same way.
///
/// An empty field is not a partial signature but an unset one, and is left to
/// the zero hash its callers already handle.
pub fn revision_signature(signature: Bytes) -> Result<Hash, Status> {
    if !signature.is_empty() && signature.len() != size_of::<Hash>() {
        return Err(Status::failed_precondition(format!(
            "partial revision hash signature of {} byte(s) - give the whole {} byte signature, or a branch and revision number",
            signature.len(),
            size_of::<Hash>(),
        )));
    }

    Ok(Hash::from(signature))
}
