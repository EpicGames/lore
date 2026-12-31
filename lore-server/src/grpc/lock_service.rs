// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use lore_base::error::InvalidArguments;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Hash;
use lore_base::types::LockData;
use lore_base::types::LockResource;
use lore_proto::LockService;
use lore_proto::lock::AdminLockRequest;
use lore_proto::lock::AdminLockResponse;
use lore_proto::lock::ForwardedUnlockRequest;
use lore_proto::lock::LockRequest;
use lore_proto::lock::LockResponse;
use lore_proto::lock::QueryRequest;
use lore_proto::lock::QueryResponse;
use lore_proto::lock::StatusRequest;
use lore_proto::lock::StatusResponse;
use lore_proto::lock::UnlockRequest;
use lore_proto::lock::UnlockResponse;
use lore_proto::lore::error::v1::ErrorReason;
use lore_revision::lock::LockError;
use lore_revision::lock::LockQuery;
use lore_revision::lock::LockStore;
use lore_revision::lock::util::store_lock_batch_size;
use lore_revision::lore::RepositoryId;
use lore_revision::notification::NotificationSender;
use lore_telemetry::InstrumentProvider;
use opentelemetry::metrics::Histogram;
use tonic::Code;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tracing::info;
use tracing::warn;

use super::ServerResultExt;
use super::extract_correlation_id;
use super::get_repository;
use super::get_user_id;
use super::timeout_grpc;
use crate::authnz::repository_authorizer::Action;
use crate::authnz::repository_authorizer::RepositoryAuthorizer;
use crate::grpc::check_request_cancelled;
use crate::grpc::forwarded_requests::CallerContext;
use crate::grpc::forwarded_requests::ForwardedRequests;
use crate::grpc::is_elevated;
use crate::grpc::metadata_user_agent;
use crate::grpc::no_repository_access_status;
use crate::grpc::refusal;
use crate::grpc::require_action;
use crate::grpc::warn_error_to_status;
use crate::hooks::HookContext;
use crate::hooks::HookDispatcher;
use crate::hooks::HookPoint;
use crate::hooks::context::METADATA_CALLER;
use crate::hooks::context::METADATA_LOCK_COUNT;
use crate::util::setup_execution;

#[derive(Clone)]
struct LoreLockServiceInstrumentProvider {}

fn lock_query_from_request(
    repository: RepositoryId,
    request: &QueryRequest,
) -> Result<LockQuery, LockError> {
    match (&request.branch, &request.owner, &request.description) {
        // Repository
        (None, None, None) => Ok(LockQuery::Repository(repository)),
        // RepositoryBranch
        (Some(branch), None, None) => Ok(LockQuery::RepositoryBranch(repository, branch.into())),
        // RepositoryBranchDescription
        (Some(branch), None, Some(description)) => Ok(LockQuery::RepositoryBranchDescription(
            repository,
            branch.into(),
            description.clone(),
        )),
        // OwnerRepository
        (None, Some(owner), None) => Ok(LockQuery::OwnerRepository(owner.clone(), repository)),
        // OwnerRepositoryBranch
        (Some(branch), Some(owner), None) => Ok(LockQuery::OwnerRepositoryBranch(
            owner.clone(),
            repository,
            branch.into(),
        )),
        _ => Err(InvalidArguments {
            reason: "unsupported lock query combination".into(),
        }
        .into()),
    }
}

/// Answers a lock query from this server's own lock store.
pub async fn query_implementation(
    request: QueryRequest,
    caller_context: CallerContext,
    lock_store: &dyn LockStore,
) -> Result<Response<QueryResponse>, Status> {
    let query = lock_query_from_request(caller_context.repository_id, &request)
        .map_err(|error| handle_lock_error(&error))?;

    let execution = setup_execution(
        module_path!(),
        caller_context.correlation_id,
        caller_context.user_id,
    );

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        lock_store
            .query_locks(query)
            .await
            .map(|result| {
                Response::new(QueryResponse {
                    result: result.into_iter().map(Into::into).collect(),
                })
            })
            .map_err(|error| handle_lock_error(&error))
    })
    .await
}

/// Has the peer named by `forwarded_requests` answer the query, and relays its
/// answer to the client.
async fn forward_query(
    request: QueryRequest,
    caller_context: CallerContext,
    forwarded_requests: &Arc<dyn ForwardedRequests>,
) -> Result<Response<QueryResponse>, Status> {
    let mut client = forwarded_requests.forwarded_lock_service();
    let request = caller_context.to_forwarded_request(request)?;

    let query_result = client
        .query(request)
        .await
        .warn_map_err(|_err| Status::internal("Error making forwarded request"))?;

    // the Error arm of this result is for the client
    let response = query_result?;
    Ok(response)
}

/// Refuse a request `lock_store` cannot apply as one operation.
///
/// **Too many resources.** A request naming more resources than [`store_lock_batch_size`] gives
/// for the store is refused with `OUT_OF_RANGE`.
///
/// **The same resource twice.** A resource is keyed by its branch and hash as the store reads
/// them; the description is not part of that key, so two resources differing only there name
/// one lock. A request naming one key more than once is refused with `INVALID_ARGUMENT`.
///
/// The count is checked before the keys. A server forwarding a request checks it first, against
/// the store whose limit it advertises, and the peer checks it again against its own store, whose
/// limit may be lower.
fn check_resources(
    lock_store: &dyn LockStore,
    resources: &[lore_proto::lock::Resource],
) -> Result<(), Status> {
    let limit = store_lock_batch_size(lock_store);

    if resources.len() > limit {
        return Err(Status::out_of_range(format!(
            "Resource count {} exceeds limit {limit}",
            resources.len()
        )));
    }

    let mut seen = HashSet::with_capacity(resources.len());
    if let Some(duplicate) = resources.iter().find(|resource| {
        !seen.insert((
            BranchId::from(resource.branch.as_ref()),
            Hash::from(resource.hash.as_ref()),
        ))
    }) {
        return Err(Status::invalid_argument(format!(
            "Resource {} is named more than once",
            duplicate.description
        )));
    }

    Ok(())
}

/// Locks resources for the caller in this server's own lock store, announces the new locks, and
/// dispatches the `Lock` post-handlers for them.
pub async fn lock_implementation(
    request: LockRequest,
    caller_context: CallerContext,
    lock_store: &dyn LockStore,
    notification: &dyn NotificationSender,
    hook_dispatcher: &Arc<HookDispatcher>,
) -> Result<Response<LockResponse>, Status> {
    if request.resources.is_empty() {
        return Ok(Response::new(LockResponse { locks: vec![] }));
    }

    check_resources(lock_store, &request.resources)?;

    let hook = LockHook::new(
        hook_dispatcher,
        &caller_context.correlation_id,
        &caller_context.user_id,
        caller_context.user_agent,
    );
    let execution = setup_execution(
        module_path!(),
        caller_context.correlation_id,
        caller_context.user_id.clone(),
    );

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        lock_as_user(
            lock_store,
            notification,
            hook,
            caller_context.repository_id,
            request.resources,
            &caller_context.user_id,
        )
        .await
        .map(|locks| Response::new(LockResponse { locks }))
    })
    .await
}

/// Has the peer named by `forwarded_requests` take the locks, and relays its
/// answer to the client.
async fn forward_lock(
    request: LockRequest,
    caller_context: CallerContext,
    forwarded_requests: &Arc<dyn ForwardedRequests>,
) -> Result<Response<LockResponse>, Status> {
    let mut client = forwarded_requests.forwarded_lock_service();
    let request = caller_context.to_forwarded_request(request)?;

    let lock_result = client
        .lock(request)
        .await
        .warn_map_err(|_err| Status::internal("Error making forwarded request"))?;

    // the Error arm of this result is for the client
    let response = lock_result?;
    Ok(response)
}

/// Answers a lock status request from this server's own lock store.
pub async fn status_implementation(
    request: StatusRequest,
    caller_context: CallerContext,
    lock_store: &dyn LockStore,
) -> Result<Response<StatusResponse>, Status> {
    if request.resources.is_empty() {
        return Ok(Response::new(StatusResponse { locks: vec![] }));
    }

    check_resources(lock_store, &request.resources)?;

    info!(
        num_items = request.resources.len(),
        "Handling LockService::Status request"
    );

    let resources: Vec<LockResource> = request.resources.into_iter().map(Into::into).collect();

    let execution = setup_execution(
        module_path!(),
        caller_context.correlation_id,
        caller_context.user_id,
    );

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        let locks = lock_store
            .check_locks_status(caller_context.repository_id, &resources)
            .await
            .map_err(|error| handle_lock_error(&error))?;

        Ok(Response::new(StatusResponse {
            locks: locks.into_iter().map(Into::into).collect(),
        }))
    })
    .await
}

/// Has the peer named by `forwarded_requests` answer the status request, and
/// relays its answer to the client.
async fn forward_status(
    request: StatusRequest,
    caller_context: CallerContext,
    forwarded_requests: &Arc<dyn ForwardedRequests>,
) -> Result<Response<StatusResponse>, Status> {
    let mut client = forwarded_requests.forwarded_lock_service();
    let request = caller_context.to_forwarded_request(request)?;

    let status_result = client
        .status(request)
        .await
        .warn_map_err(|_err| Status::internal("Error making forwarded request"))?;

    // the Error arm of this result is for the client
    let response = status_result?;
    Ok(response)
}

/// Releases the locks this server's own lock store holds on `resources`, and answers and announces
/// the resources whose lock it released. Answers `NOT_FOUND` where none of them has a lock. Unless
/// `elevated_caller` is set, a lock another user holds when the store checks the resource fails the
/// request, which releases nothing, and a lock another user takes on a resource the store found
/// without one is left alone and left out of the answer.
pub async fn unlock_implementation(
    resources: Vec<lore_proto::lock::Resource>,
    elevated_caller: bool,
    caller_context: CallerContext,
    lock_store: &dyn LockStore,
    notification: &dyn NotificationSender,
) -> Result<Response<UnlockResponse>, Status> {
    if resources.is_empty() {
        return Ok(Response::new(UnlockResponse { resources: vec![] }));
    }

    check_resources(lock_store, &resources)?;

    let resources: Vec<LockResource> = resources.iter().map(Into::into).collect();
    let repository = caller_context.repository_id;
    let user_id = caller_context.user_id;

    let execution = setup_execution(
        module_path!(),
        caller_context.correlation_id,
        user_id.clone(),
    );

    lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
        check_request_cancelled()?;
        let resources = lock_store
            .unlock_resources(user_id.as_str(), !elevated_caller, repository, &resources)
            .await
            .map_err(|error| handle_lock_error(&error))?;

        // TODO: UCS-13626 move branch out of individual resources into the main message
        // All resources are on the same branch and the lock call has to be made with at least 1 resource
        if !resources.is_empty() {
            notification
                .resource_unlocked(repository, resources[0].branch, &user_id, &resources)
                .await;
        }

        Ok(Response::new(UnlockResponse {
            resources: resources.into_iter().map(Into::into).collect(),
        }))
    })
    .await
}

/// Has the peer named by `forwarded_requests` release the locks, and relays
/// its answer to the client.
async fn forward_unlock(
    request: ForwardedUnlockRequest,
    caller_context: CallerContext,
    forwarded_requests: &Arc<dyn ForwardedRequests>,
) -> Result<Response<UnlockResponse>, Status> {
    let mut client = forwarded_requests.forwarded_lock_service();
    let request = caller_context.to_forwarded_request(request)?;

    let unlock_result = client
        .unlock(request)
        .await
        .warn_map_err(|_err| Status::internal("Error making forwarded request"))?;

    // the Error arm of this result is for the client
    let response = unlock_result?;
    Ok(response)
}

/// Where a lock acquisition reports to the `Lock` post-handlers, and who asked for it.
#[derive(Clone)]
pub struct LockHook {
    dispatcher: Arc<HookDispatcher>,
    correlation_id: String,
    /// The user ID of the caller who made the request, [`METADATA_CALLER`].
    caller: String,
    user_agent: Option<String>,
}

impl LockHook {
    /// The hook for an acquisition, or `None` when no `Lock` post-handler is registered.
    /// Acquisitions that no hook observes require no copying.
    fn new(
        dispatcher: &Arc<HookDispatcher>,
        correlation_id: &str,
        caller: &str,
        user_agent: Option<String>,
    ) -> Option<Self> {
        dispatcher.has_hooks(HookPoint::Lock).then(|| Self {
            dispatcher: dispatcher.clone(),
            correlation_id: correlation_id.to_owned(),
            caller: caller.to_owned(),
            user_agent,
        })
    }

    /// [`Self::new`] for an acquisition `request` asks this server for, reading the request's
    /// caller, correlation ID and user agent only where a `Lock` post-handler is registered.
    #[lore_macro::test_pub]
    pub(crate) fn of_request<T>(
        dispatcher: &Arc<HookDispatcher>,
        request: &Request<T>,
    ) -> Option<Self> {
        dispatcher.has_hooks(HookPoint::Lock).then(|| Self {
            dispatcher: dispatcher.clone(),
            correlation_id: extract_correlation_id(request).unwrap_or_default(),
            caller: get_user_id(request.extensions()),
            user_agent: metadata_user_agent(request.metadata(), "user-agent"),
        })
    }

    /// [`Self::granted_on`] for each branch that `locks`, the locks an acquisition newly granted
    /// `owner_id`, are on.
    fn granted(&self, repository: RepositoryId, owner_id: &str, locks: &[LockData]) {
        let mut counts = BTreeMap::<BranchId, usize>::new();
        for lock in locks {
            *counts.entry(lock.resource.branch).or_default() += 1;
        }
        for (branch, count) in counts {
            self.granted_on(repository, branch, owner_id, count);
        }
    }

    /// Dispatches the `Lock` post-handlers for the `count` locks an acquisition newly granted
    /// `branch` for `owner_id`, and nothing where it granted none. Spawns the handlers and awaits
    /// none of them.
    pub(crate) fn granted_on(
        &self,
        repository: RepositoryId,
        branch: BranchId,
        owner_id: &str,
        count: usize,
    ) {
        if count == 0 {
            return;
        }
        let ctx = HookContext::builder()
            .correlation_id(self.correlation_id.as_str())
            .hook_point(HookPoint::Lock)
            .repository(repository)
            .user(owner_id)
            .user_agent(self.user_agent.as_deref())
            .branch(branch)
            .metadata(METADATA_LOCK_COUNT, count.to_string())
            .metadata(METADATA_CALLER, self.caller.as_str())
            .build();
        self.dispatcher.spawn_post(HookPoint::Lock, ctx);
    }
}

/// Locks `resources` for `owner_id`, reports them to `hook`, and announces the new locks.
///
/// The lock store returns only newly granted locks, excluding those `owner_id` already held
/// ([`LockStore::lock_resources`]). The hook and notification therefore count only newly granted
/// locks.
async fn lock_as_user(
    lock_store: &dyn LockStore,
    notification: &dyn NotificationSender,
    hook: Option<LockHook>,
    repository: RepositoryId,
    resources: Vec<lore_proto::lock::Resource>,
    owner_id: &str,
) -> Result<Vec<lore_proto::lock::Lock>, Status> {
    if resources.is_empty() {
        return Err(Status::invalid_argument("At least one resource needed"));
    }

    let lock_resources: Vec<LockResource> = resources.into_iter().map(Into::into).collect();

    check_request_cancelled()?;
    let locks = lock_store
        .lock_resources(owner_id, repository, &lock_resources)
        .await
        .map_err(|error| handle_lock_error(&error))?;

    // Reported before the notification's await: a request cancelled there keeps its locks.
    if let Some(hook) = hook {
        hook.granted(repository, owner_id, &locks);
    }

    // TODO: UCS-13626 move branch out of individual resources into the main message
    // All resources are on the same branch and the lock call has to be made with at least 1 resource
    let branch = lock_resources[0].branch;
    let locked_resources: Vec<LockResource> =
        locks.iter().map(|lock| lock.resource.clone()).collect();

    notification
        .resource_locked(repository, branch, owner_id, &locked_resources)
        .await;

    Ok(locks.into_iter().map(Into::into).collect())
}

/// The status a failed lock store call answers. A store that is unavailable answers `UNAVAILABLE`
/// with a reason of `ERROR_REASON_LOCK_STORE_UNAVAILABLE`, which tells a client the outage from a
/// connection that dropped.
pub(crate) fn handle_lock_error(error: &LockError) -> Status {
    match error {
        LockError::Cancelled(_) => Status::cancelled(error.to_string()),
        LockError::LockNotFound(_) => Status::not_found(error.to_string()),
        LockError::LockNotOwned(_) => Status::failed_precondition(error.to_string()),
        LockError::SlowDown(_) => Status::resource_exhausted(error.to_string()),
        LockError::Unavailable(_) => warn_error_to_status(error, |error| {
            refusal(
                Code::Unavailable,
                ErrorReason::LockStoreUnavailable,
                None,
                &error.to_string(),
            )
        }),
        LockError::InvalidArguments(_) => Status::invalid_argument(error.to_string()),
        LockError::Internal(_) => {
            warn!(error = ?error, "LockData operation failed");
            Status::internal(error.to_string())
        }
    }
}

#[derive(Clone)]
pub struct LoreLockService {
    lock_store: Arc<dyn LockStore>,
    notification: Arc<dyn NotificationSender>,
    authorizer: Arc<dyn RepositoryAuthorizer>,
    forwarded_requests: Option<Arc<dyn ForwardedRequests>>,
    rpc_timeout: Duration,
    hook_dispatcher: Arc<HookDispatcher>,

    instrument_provider: LoreLockServiceInstrumentProvider,
    locking_histogram: Histogram<u64>,
    status_histogram: Histogram<u64>,
}

impl LoreLockService {
    pub fn new(
        lock_store: Arc<dyn LockStore>,
        notification: Arc<dyn NotificationSender>,
        authorizer: Arc<dyn RepositoryAuthorizer>,
        forwarded_requests: Option<Arc<dyn ForwardedRequests>>,
        rpc_timeout: Duration,
    ) -> Self {
        let instrument_provider = LoreLockServiceInstrumentProvider {};

        Self {
            lock_store,
            notification,
            authorizer,
            forwarded_requests,
            rpc_timeout,
            hook_dispatcher: Arc::new(HookDispatcher::empty()),
            locking_histogram: instrument_provider.length_histogram(
                "locking.request.resources.length",
                vec![1., 5., 10., 25., 50., 75., 100., 200.],
            ),
            status_histogram: instrument_provider.length_histogram(
                "status.request.resources.length",
                vec![
                    1., 5., 10., 50., 100., 200., 300., 500., 2_500., 5_000., 10_000., 20_000.,
                    40_000., 60_000., 80_000.,
                ],
            ),
            instrument_provider,
        }
    }
}

impl LoreLockService {
    /// Dispatches the `Lock` hooks through `hook_dispatcher`, instead of a dispatcher without
    /// hooks.
    pub fn with_hook_dispatcher(mut self, hook_dispatcher: Arc<HookDispatcher>) -> Self {
        self.hook_dispatcher = hook_dispatcher;
        self
    }
}

impl InstrumentProvider for LoreLockServiceInstrumentProvider {
    fn namespace(&self) -> &'static str {
        "urc.lock_service"
    }
}

impl LoreLockService {
    async fn handle_lock(
        &self,
        request: Request<LockRequest>,
    ) -> Result<Response<LockResponse>, Status> {
        require_action(&self.authorizer, &request, Action::Write).await?;
        let forwarded = self
            .forwarded_requests
            .as_ref()
            .filter(|forwarded_requests| forwarded_requests.rpc_flags().lock_lock);
        let caller_context = CallerContext::from_original_request(&request)?;
        let caller_context = if forwarded.is_some() {
            caller_context.with_forwarded_user_agent(&request)
        } else {
            caller_context.with_hook_user_agent(&request, &self.hook_dispatcher, HookPoint::Lock)
        };
        let lock_request = request.into_inner();

        self.locking_histogram.record(
            lock_request.resources.len() as u64,
            &self
                .instrument_provider
                .get_labels_for_operation_context("lock"),
        );

        // Answered here so an empty request never waits on, or fails with, the peer.
        if lock_request.resources.is_empty() {
            return Ok(Response::new(LockResponse { locks: vec![] }));
        }

        if let Some(forwarded_requests) = forwarded {
            check_resources(self.lock_store.as_ref(), &lock_request.resources)?;
            forward_lock(lock_request, caller_context, forwarded_requests).await
        } else {
            lock_implementation(
                lock_request,
                caller_context,
                self.lock_store.as_ref(),
                self.notification.as_ref(),
                &self.hook_dispatcher,
            )
            .await
        }
    }

    async fn handle_query(
        &self,
        request: Request<QueryRequest>,
    ) -> Result<Response<QueryResponse>, Status> {
        let caller_context = CallerContext::from_original_request(&request)?;
        let query_request = request.into_inner();

        if let Some(forwarded_requests) = &self.forwarded_requests
            && forwarded_requests.rpc_flags().lock_query
        {
            forward_query(query_request, caller_context, forwarded_requests).await
        } else {
            query_implementation(query_request, caller_context, self.lock_store.as_ref()).await
        }
    }

    async fn handle_status(
        &self,
        request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        let caller_context = CallerContext::from_original_request(&request)?;
        let status_request = request.into_inner();

        self.status_histogram.record(
            status_request.resources.len() as u64,
            &self
                .instrument_provider
                .get_labels_for_operation_context("status"),
        );

        // Answered here so an empty request never waits on, or fails with, the peer.
        if status_request.resources.is_empty() {
            return Ok(Response::new(StatusResponse { locks: vec![] }));
        }

        if let Some(forwarded_requests) = &self.forwarded_requests
            && forwarded_requests.rpc_flags().lock_status
        {
            check_resources(self.lock_store.as_ref(), &status_request.resources)?;
            forward_status(status_request, caller_context, forwarded_requests).await
        } else {
            status_implementation(status_request, caller_context, self.lock_store.as_ref()).await
        }
    }

    async fn handle_unlock(
        &self,
        request: Request<UnlockRequest>,
    ) -> Result<Response<UnlockResponse>, Status> {
        let repository = get_repository(request.metadata())?;
        let elevated_caller =
            is_elevated(&self.authorizer, request.extensions(), repository).await?;
        if !elevated_caller
            && !self
                .authorizer
                .permits(request.extensions(), repository, Action::Write)
                .await?
        {
            return Err(no_repository_access_status());
        }
        let caller_context = CallerContext::from_original_request(&request)?;
        let unlock_request = request.into_inner();

        self.locking_histogram.record(
            unlock_request.resources.len() as u64,
            &self
                .instrument_provider
                .get_labels_for_operation_context("unlock"),
        );

        // Answered here so an empty request never waits on, or fails with, the peer.
        if unlock_request.resources.is_empty() {
            return Ok(Response::new(UnlockResponse { resources: vec![] }));
        }

        if let Some(forwarded_requests) = &self.forwarded_requests
            && forwarded_requests.rpc_flags().lock_unlock
        {
            check_resources(self.lock_store.as_ref(), &unlock_request.resources)?;
            let request = ForwardedUnlockRequest {
                resources: unlock_request.resources,
                elevated_caller,
            };
            forward_unlock(request, caller_context, forwarded_requests).await
        } else {
            unlock_implementation(
                unlock_request.resources,
                elevated_caller,
                caller_context,
                self.lock_store.as_ref(),
                self.notification.as_ref(),
            )
            .await
        }
    }

    async fn handle_admin_lock(
        &self,
        request: Request<AdminLockRequest>,
    ) -> Result<Response<AdminLockResponse>, Status> {
        let correlation_id = extract_correlation_id(&request).unwrap_or_default();
        let repository = get_repository(request.metadata())?;
        if !self
            .authorizer
            .permits(request.extensions(), repository, Action::Migrate)
            .await?
        {
            warn!("Attempt to apply admin locks, but user does not have the correct permissions");
            return Err(Status::permission_denied("Permission denied"));
        }

        let user_id = get_user_id(request.extensions());
        let hook = LockHook::of_request(&self.hook_dispatcher, &request);
        let lock_request = request.into_inner();

        self.locking_histogram.record(
            lock_request.resources.len() as u64,
            &self
                .instrument_provider
                .get_labels_for_operation_context("admin_lock"),
        );

        check_resources(self.lock_store.as_ref(), &lock_request.resources)?;

        if lock_request.resources.is_empty() {
            return Ok(Response::new(AdminLockResponse { locks: vec![] }));
        }

        let resources = lock_request.resources;
        let owner = lock_request.owner;

        let execution = setup_execution(module_path!(), correlation_id, user_id.clone());

        lore_base::task_local::scope(&LORE_CONTEXT, execution, async move {
            lock_as_user(
                self.lock_store.as_ref(),
                self.notification.as_ref(),
                hook,
                repository,
                resources,
                &owner,
            )
            .await
            .map(|locks| Response::new(AdminLockResponse { locks }))
        })
        .await
    }
}

#[lore_macro::async_trait_impl]
impl LockService for LoreLockService {
    #[tracing::instrument(name = "LoreLockService::lock", skip_all)]
    async fn lock(&self, request: Request<LockRequest>) -> Result<Response<LockResponse>, Status> {
        timeout_grpc(self.rpc_timeout, self.handle_lock(request)).await
    }

    #[tracing::instrument(name = "LoreLockService::query", skip_all)]
    async fn query(
        &self,
        request: Request<QueryRequest>,
    ) -> Result<Response<QueryResponse>, Status> {
        timeout_grpc(self.rpc_timeout, self.handle_query(request)).await
    }

    #[tracing::instrument(name = "LoreLockService::status", skip_all)]
    async fn status(
        &self,
        request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        timeout_grpc(self.rpc_timeout, self.handle_status(request)).await
    }

    #[tracing::instrument(name = "LoreLockService::unlock", skip_all)]
    async fn unlock(
        &self,
        request: Request<UnlockRequest>,
    ) -> Result<Response<UnlockResponse>, Status> {
        timeout_grpc(self.rpc_timeout, self.handle_unlock(request)).await
    }

    #[tracing::instrument(name = "LoreLockService::admin_lock", skip_all)]
    async fn admin_lock(
        &self,
        request: Request<AdminLockRequest>,
    ) -> Result<Response<AdminLockResponse>, Status> {
        timeout_grpc(self.rpc_timeout, self.handle_admin_lock(request)).await
    }
}
