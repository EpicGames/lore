// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use futures::FutureExt;
use futures::future::Either;
use lore_base::cancellation::unless_cancelled;
use lore_base::env::CallEnvironment;
use lore_base::error::Cancelled;
use lore_base::error::RepositoryNotFound;
use lore_base::error::ServiceUnavailable;
use lore_base::error::WouldBlock;
use lore_base::runtime::LORE_CONTEXT;
use lore_error_set::FfiError;
use lore_error_set::HasTrace;
use lore_error_set::prelude::*;
use lore_revision::event::LoreErrorDetail;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lore::execution_context;
use lore_revision::lore_warn;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository;
use lore_revision::repository::ImmutableStoreHold;
use lore_revision::repository::RepositoryAccess;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryError;
pub use lore_revision::repository::RepositoryWriteToken;
use lore_revision::repository::VfsType;
use lore_revision::repository::get_dot_lore_path;
use lore_revision::util;

use crate::interface::LoreEventCallback;
use crate::remote::call::EXTERNAL_ROOT_MOVING;
use crate::remote::call::ServiceCallError;
use crate::util::log_command_done;
use crate::util::log_command_info;

tokio::task_local! {
    /// The environment of the process a call running in this task was relayed from.
    static RELAYED_ENVIRONMENT: CallEnvironment;
    /// Set for a call the service socket answered with a move of the external root, which runs in
    /// this process instead.
    static EXTERNAL_ROOT_MOVE: ();
    /// Set for a call whose function takes a cancel while it runs, to the instances it takes one
    /// on.
    static ARMED: Armed;
}

/// The instances an armed call takes a cancel on.
#[derive(Clone, Copy)]
enum Armed {
    /// Every instance, and a call that names none.
    Everywhere,
    /// An ordinary instance. On a virtual instance the call runs with no cancellation.
    OrdinaryInstance,
}

/// Runs `call`, the future of a function's wrapper, armed: the command runs with the call's
/// cancellation on its execution context, so its checks stop it once its token or shutdown
/// cancels it. A function is armed at its entry point once it is audited.
#[lore_macro::test_pub]
pub(crate) fn armed<F: Future>(call: F) -> impl Future<Output = F::Output> {
    ARMED.scope(Armed::Everywhere, call)
}

/// [`armed`] for a function audited on ordinary instances alone: on a virtual instance, which
/// holds its state, the command runs with no cancellation, as an unarmed one does.
#[lore_macro::test_pub]
pub(crate) fn armed_on_ordinary_instance<F: Future>(call: F) -> impl Future<Output = F::Output> {
    ARMED.scope(Armed::OrdinaryInstance, call)
}

/// Runs `call`, handed back by the move reply, here: an open that finds no Lore directory fails
/// with the move's `ServiceUnavailable`, as the stopped service has unmounted its instances.
pub(crate) fn during_external_root_move<F: Future>(call: F) -> impl Future<Output = F::Output> {
    EXTERNAL_ROOT_MOVE.scope((), call)
}

/// Whether the running call is one the move reply handed back, which runs here.
pub(crate) fn runs_during_external_root_move() -> bool {
    EXTERNAL_ROOT_MOVE.try_with(|()| ()).is_ok()
}

/// Runs `call`, relayed from a process with `environment`, so that the execution context it sets
/// up reads that environment in place of this process's.
#[lore_macro::test_pub]
pub(crate) fn with_relayed_environment<F: Future>(
    environment: CallEnvironment,
    call: F,
) -> impl Future<Output = F::Output> {
    RELAYED_ENVIRONMENT.scope(environment, call)
}

/// Refusal of a call made with `no_block` where opening the instance would wait.
#[error_set]
pub(crate) enum NoBlockError {
    WouldBlock,
}

/// The detail a call made with `no_block` completes with where opening the instance would wait.
fn would_block() -> LoreErrorDetail {
    LoreErrorDetail::from_error(&NoBlockError::from(WouldBlock))
}

/// The detail a call completes with where it is cancelled before it opens the instance.
fn cancelled_before_open(cancelled: Cancelled) -> LoreErrorDetail {
    LoreErrorDetail::from_error(&RepositoryError::from(cancelled))
}

/// An open prepared up to the step where it takes the lock of the immutable store it opens.
pub(crate) trait PreparedStoreOpen {
    /// What the open opens.
    type Opened;
    /// The error of the open.
    type Error: FfiError + HasTrace + std::fmt::Display;

    /// The directory that holds the immutable store on disk the open opens, `None` where it opens
    /// none.
    fn immutable_store_directory(&self) -> Option<&Path>;

    /// The rest of the open, from the step where it takes the immutable store's lock.
    fn finish(self) -> impl Future<Output = Result<Self::Opened, Self::Error>>;
}

impl PreparedStoreOpen for repository::PreparedOpen<'_> {
    type Opened = Arc<RepositoryContext>;
    type Error = RepositoryError;

    fn immutable_store_directory(&self) -> Option<&Path> {
        repository::PreparedOpen::immutable_store_directory(self)
    }

    fn finish(self) -> impl Future<Output = Result<Self::Opened, Self::Error>> {
        repository::PreparedOpen::finish_boxed_in_debug(self)
    }
}

/// Opens what `prepare` prepares, for a call made with `no_block`. Where the prepared open opens
/// stores on disk, takes a hold on the lock of its immutable store without waiting, at the step
/// where the open takes that lock, and finishes the open only where it got the hold or there is
/// nothing to hold, keeping the hold until the open returns, by when the open's own claims keep the
/// store. Fails with `WouldBlock` where the store is busy: held by another process, or its lock
/// being taken by another task of this process at that moment. The detail on failure is
/// `WouldBlock` or the open's.
///
/// Boxed by its callers, as only a call made with `no_block` opens through it: inline, it would add
/// the hold to the future of every call.
pub(crate) async fn open_without_waiting<P, Fut>(
    prepare: impl FnOnce() -> Fut,
) -> Result<P::Opened, LoreErrorDetail>
where
    P: PreparedStoreOpen,
    Fut: Future<Output = Result<P, P::Error>>,
{
    let prepared = prepare()
        .await
        .map_err(|err| LoreErrorDetail::from_error(&err))?;
    let hold = match prepared.immutable_store_directory() {
        Some(directory) => repository::try_hold_immutable_store(directory).await,
        None => ImmutableStoreHold::Nothing,
    };
    if matches!(hold, ImmutableStoreHold::Busy) {
        return Err(would_block());
    }
    let opened = prepared.finish().await;
    drop(hold);
    opened.map_err(|err| LoreErrorDetail::from_error(&err))
}

/// Whether the running call opens the instance through [`open_without_waiting`]: it is made with
/// `no_block`, on stores on disk.
pub(crate) fn opens_without_waiting() -> bool {
    let execution = execution_context();
    let globals = execution.globals();
    globals.no_block() && !globals.in_memory()
}

/// The client execution context for a call whose events all go to `callback`.
pub fn setup_execution(
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
) -> Arc<ExecutionContext> {
    setup_execution_with(globals, EventDispatcher::new(callback))
}

/// The client execution context for a call whose events go through `dispatcher`. It reads the
/// environment of the process the call was relayed from, if any, in place of this process's. An
/// [`armed`] call's context carries the call's cancellation: a child of its token's, or of the
/// library's. So does the context of a call [`armed_on_ordinary_instance`] unless the config of
/// the instance it names, as this process finds it, names a VFS.
pub fn setup_execution_with(
    globals: LoreGlobalArgs,
    dispatcher: EventDispatcher,
) -> Arc<ExecutionContext> {
    let token = globals.cancel_token;
    let cancellable = match ARMED.try_with(|armed| *armed) {
        Ok(Armed::Everywhere) => true,
        Ok(Armed::OrdinaryInstance) => {
            !crate::call_delegation::instance_vfs(&globals).is_some_and(VfsType::is_virtual)
        }
        Err(_) => false,
    };
    let execution = ExecutionContext::new_client(globals, dispatcher);
    let execution = if cancellable {
        execution.with_cancellation(crate::cancel::stopping(token).child())
    } else {
        execution
    };
    Arc::new(match RELAYED_ENVIRONMENT.try_with(Clone::clone) {
        Ok(environment) => execution.with_environment(environment),
        Err(_) => execution,
    })
}

/// Read-only repository call. No `RepositoryWriteToken` is minted, so
/// closures cannot name one — write-gated leaf operations fail at compile
/// time.
///
/// With `no_block` and stores on disk, the instance is opened through [`open_without_waiting`], and
/// the call completes with `WouldBlock` where its immutable store is busy.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
///
/// ```compile_fail
/// # use std::sync::Arc;
/// # use lore::call::repository_call_read;
/// # use lore::call::RepositoryWriteToken;
/// # use lore_revision::repository::RepositoryContext;
/// # use lore_revision::interface::LoreGlobalArgs;
/// # async fn demo(globals: LoreGlobalArgs, callback: lore::interface::LoreEventCallback) {
/// repository_call_read(globals, callback, (), "demo",
///     |_repo: Arc<RepositoryContext>, _token: RepositoryWriteToken, _args: ()|
///         async move { Ok::<(), std::io::Error>(()) },
/// ).await;
/// # }
/// ```
pub fn repository_call_read<Arg, T, F, Fut, ResT, ErrT>(
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
    args: Arg,
    caller: T,
    command: F,
) -> impl Future<Output = i32>
where
    ErrT: FfiError + HasTrace + std::fmt::Display,
    Arg: std::fmt::Debug,
    F: FnOnce(Arc<RepositoryContext>, Arg) -> Fut,
    Fut: Future<Output = Result<ResT, ErrT>> + 'static,
{
    prepare_repository_call(globals, callback).then(move |prepared| match prepared {
        Ok((repository_path, execution)) => Either::Left(
            LORE_CONTEXT.scope(execution, read_call(repository_path, args, caller, command)),
        ),
        Err(status) => Either::Right(std::future::ready(status)),
    })
}

/// The command of [`repository_call_read`], run in the call's execution context.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn read_call<Arg, T, F, Fut, ResT, ErrT>(
    repository_path: PathBuf,
    args: Arg,
    caller: T,
    command: F,
) -> impl Future<Output = i32>
where
    ErrT: FfiError + HasTrace + std::fmt::Display,
    Arg: std::fmt::Debug,
    F: FnOnce(Arc<RepositoryContext>, Arg) -> Fut,
    Fut: Future<Output = Result<ResT, ErrT>> + 'static,
{
    async move {
        log_command_info(&caller, &args);
        let time_start = Instant::now();

        let (detail, weak_repository) = 'call: {
            let repository = if opens_without_waiting() {
                match Box::pin(open_without_waiting(|| {
                    repository::prepare_open_boxed_in_debug(
                        &repository_path,
                        RepositoryAccess::ReadOnly,
                        None,
                    )
                }))
                .await
                {
                    Ok(repository) => repository,
                    Err(detail) => break 'call (detail, None),
                }
            } else {
                match repository::load_and_connect_with_token_boxed_in_debug(
                    &repository_path,
                    RepositoryAccess::ReadOnly,
                    None,
                )
                .await
                {
                    Ok(repository) => repository,
                    Err(err) => break 'call (LoreErrorDetail::from_error(&err), None),
                }
            };
            let detail = LoreErrorDetail::from_result(&command(repository.clone(), args).await);
            let detail = held_back_writes_outcome(&repository, detail).await;
            (detail, Some(post_command_cleanup(repository)))
        };

        check_no_lingering_repository(weak_repository);

        log_command_done(&caller, time_start);
        execution_context().dispatcher.complete(detail).await
    }
}

/// Write repository call. Mints a [`RepositoryWriteToken`] for the callback
/// and shares a sibling with the [`RepositoryContext`] so opportunistic
/// leaf-fetch writes (mtime cache, status flush) still see it.
///
/// Acquiring the token serializes writes in-process on a per-path
/// `tokio::sync::Mutex`; reads skip this. Cross-process exclusion is the store
/// claims `load_and_connect` takes, and the repository `FSLock` it takes inside them.
///
/// With `no_block` the token is taken without waiting, and with stores on disk the instance is then
/// opened through [`open_without_waiting`]. The call completes with `WouldBlock` where the token or
/// the immutable store is busy, releasing the token before it completes. Without `no_block`, a call
/// cancelled while it waits for the token completes with `Cancelled`.
pub async fn repository_call_write<Arg, T, F, Fut, ResT, ErrT>(
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
    args: Arg,
    caller: T,
    command: F,
) -> i32
where
    ErrT: FfiError + HasTrace + std::fmt::Display,
    Arg: std::fmt::Debug,
    F: FnOnce(Arc<RepositoryContext>, RepositoryWriteToken, Arg) -> Fut,
    Fut: Future<Output = Result<ResT, ErrT>> + 'static,
{
    let (repository_path, execution) = match prepare_repository_call(globals, callback).await {
        Ok(v) => v,
        Err(status) => return status,
    };

    LORE_CONTEXT
        .scope(execution, async move {
            log_command_info(&caller, &args);
            let token = if execution_context().globals().no_block() {
                match RepositoryWriteToken::try_acquire(&repository_path) {
                    Some(token) => token,
                    None => return execution_context().dispatcher.complete(would_block()).await,
                }
            } else {
                match unless_cancelled(RepositoryWriteToken::acquire(&repository_path)).await {
                    Ok(token) => token,
                    Err(cancelled) => {
                        return execution_context()
                            .dispatcher
                            .complete(cancelled_before_open(cancelled))
                            .await;
                    }
                }
            };
            let context_token = token.share();

            let time_start = Instant::now();

            let (detail, weak_repository) = 'call: {
                let repository = if opens_without_waiting() {
                    match Box::pin(open_without_waiting(|| {
                        repository::prepare_open_boxed_in_debug(
                            &repository_path,
                            RepositoryAccess::ReadWrite,
                            Some(context_token),
                        )
                    }))
                    .await
                    {
                        Ok(repository) => repository,
                        Err(detail) => {
                            // Released before the call completes, so a call retried at once finds
                            // the token free.
                            drop(token);
                            break 'call (detail, None);
                        }
                    }
                } else {
                    match repository::load_and_connect_with_token_boxed_in_debug(
                        &repository_path,
                        RepositoryAccess::ReadWrite,
                        Some(context_token),
                    )
                    .await
                    {
                        Ok(repository) => repository,
                        Err(err) => break 'call (LoreErrorDetail::from_error(&err), None),
                    }
                };
                let detail =
                    LoreErrorDetail::from_result(&command(repository.clone(), token, args).await);
                let detail = held_back_writes_outcome(&repository, detail).await;
                (detail, Some(post_command_cleanup(repository)))
            };

            check_no_lingering_repository(weak_repository);

            log_command_done(&caller, time_start);
            execution_context().dispatcher.complete(detail).await
        })
        .await
}

/// Write repository call that holds the instance's repository lock alone, in three steps.
///
/// - `plan` runs on the instance opened without stores, before the instance's repository lock
///   is taken, and keeps nothing of that opened instance. `None` ends the call there.
///   An instance whose instance file is missing is first opened with its stores, which recovers
///   its ID as a write command does. That step is boxed, as only that cold path makes it large, so
///   the call's future holds its box alone.
/// - `command` runs with the plan, holding the lock alone: it waits for the other commands of
///   this process that hold the instance's repository lock to finish and keeps them out until
///   it is done, as the lock keeps out other processes. Otherwise as [`repository_call_write`].
/// - `finish` runs with the plan after `command`, whatever it returned, and where the instance
///   could not be opened for it, or the call was cancelled while it waited for the lock, without
///   the call's hold of the lock. The flush that ends `command` may still hold it. Where the
///   call's future is dropped first, `finish` does not run, so what it cleans up needs another way
///   to be cleaned up too.
///
/// The locked steps repeat [`repository_call_write`]'s body rather than sharing a helper with it:
/// a helper holds the call's arguments a second time, which grew the future of every write
/// command by 72 to 136 bytes.
pub async fn repository_call_exclusive_planned<Arg, T, P, FutP, FutF, ResT, ErrT>(
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
    args: Arg,
    caller: T,
    plan: impl FnOnce(Arc<RepositoryContext>, Arg) -> FutP,
    command: impl AsyncFnOnce(Arc<RepositoryContext>, RepositoryWriteToken, &P) -> Result<ResT, ErrT>,
    finish: impl FnOnce(P) -> FutF,
) -> i32
where
    ErrT: FfiError + HasTrace + std::fmt::Display,
    Arg: std::fmt::Debug,
    FutP: Future<Output = Result<Option<P>, ErrT>> + 'static,
    FutF: Future<Output = ()> + 'static,
{
    let (repository_path, execution) = match prepare_repository_call(globals, callback).await {
        Ok(v) => v,
        Err(status) => return status,
    };

    LORE_CONTEXT
        .scope(execution, async move {
            log_command_info(&caller, &args);
            let time_start = Instant::now();

            let detail = 'call: {
                if let Err(err) =
                    repository::recover_missing_instance_file_boxed(&repository_path).await
                {
                    break 'call LoreErrorDetail::from_error(&err);
                }
                let planned = {
                    let unlocked = match repository::load_and_connect_with_token_boxed_in_debug(
                        &repository_path,
                        RepositoryAccess::NoStore,
                        None,
                    )
                    .await
                    {
                        Ok(repository) => repository,
                        Err(err) => break 'call LoreErrorDetail::from_error(&err),
                    };
                    let planned = plan(unlocked.clone(), args).await;
                    let weak = Arc::downgrade(&unlocked);
                    drop(unlocked);
                    check_no_lingering_repository(Some(weak));
                    planned
                };
                let plan = match planned {
                    Ok(Some(plan)) => plan,
                    Ok(None) => break 'call LoreErrorDetail::default(),
                    Err(err) => break 'call LoreErrorDetail::from_error(&err),
                };

                let token =
                    match unless_cancelled(RepositoryWriteToken::acquire(&repository_path)).await {
                        Ok(token) => token,
                        Err(cancelled) => {
                            finish(plan).await;
                            break 'call cancelled_before_open(cancelled);
                        }
                    };
                let (detail, weak_repository) = 'locked: {
                    let context_token = token.share();
                    let repository = match repository::load_and_connect_exclusive_boxed_in_debug(
                        &repository_path,
                        context_token,
                    )
                    .await
                    {
                        Ok(repository) => repository,
                        Err(err) => {
                            // Released before `finish`, as the command releases it when it ends.
                            drop(token);
                            break 'locked (LoreErrorDetail::from_error(&err), None);
                        }
                    };
                    let detail = LoreErrorDetail::from_result(
                        &command(repository.clone(), token, &plan).await,
                    );
                    let detail = held_back_writes_outcome(&repository, detail).await;
                    (detail, Some(post_command_cleanup(repository)))
                };
                check_no_lingering_repository(weak_repository);

                finish(plan).await;
                detail
            };

            log_command_done(&caller, time_start);
            execution_context().dispatcher.complete(detail).await
        })
        .await
}

/// Repository call that doesn't open stores. For notification /
/// config-introspection commands that need a `RepositoryContext` but neither
/// read nor write stores; skips the `FSLock` and never mints a write token.
pub async fn repository_call_no_store<Arg, T, F, Fut, ResT, ErrT>(
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
    args: Arg,
    caller: T,
    command: F,
) -> i32
where
    ErrT: FfiError + HasTrace + std::fmt::Display,
    Arg: std::fmt::Debug,
    F: FnOnce(Arc<RepositoryContext>, Arg) -> Fut,
    Fut: Future<Output = Result<ResT, ErrT>> + 'static,
{
    let (repository_path, execution) = match prepare_repository_call(globals, callback).await {
        Ok(v) => v,
        Err(status) => return status,
    };

    LORE_CONTEXT
        .scope(execution, async move {
            log_command_info(&caller, &args);
            let time_start = Instant::now();

            let (detail, weak_repository) = 'call: {
                let repository = match repository::load_and_connect_with_token_boxed_in_debug(
                    &repository_path,
                    RepositoryAccess::NoStore,
                    None,
                )
                .await
                {
                    Ok(repository) => repository,
                    Err(err) => break 'call (LoreErrorDetail::from_error(&err), None),
                };
                let detail = LoreErrorDetail::from_result(&command(repository.clone(), args).await);
                (detail, Some(post_command_cleanup(repository)))
            };

            check_no_lingering_repository(weak_repository);

            log_command_done(&caller, time_start);
            execution_context().dispatcher.complete(detail).await
        })
        .await
}

/// Resolves `globals.repository_path` against the call's working directory and records the result
/// in `globals`. Left as given when it cannot be resolved.
pub(crate) fn resolve_repository_path(globals: &mut LoreGlobalArgs) -> PathBuf {
    match util::path::make_absolute_from(
        globals.repository_path.as_str(),
        globals.working_directory().map(Path::new),
    ) {
        Ok(path) => {
            globals.repository_path = path.display().to_string().into();
            path
        }
        Err(_) => PathBuf::from(globals.repository_path.as_str()),
    }
}

/// The failure of a call on the repository at `repository_path` where it holds no Lore directory
/// or its Lore directory can't be found, and `None` where it holds one. Call it inside the call's
/// `LORE_CONTEXT` scope, which names the global data directory whose external root holds the Lore
/// directory of a virtual instance.
pub(crate) fn missing_repository(repository_path: &Path) -> Option<LoreErrorDetail> {
    Some(match get_dot_lore_path(repository_path) {
        Ok(dotpath) if dotpath.is_dir() => return None,
        Ok(_) if runs_during_external_root_move() => {
            LoreErrorDetail::from_error(&ServiceCallError::from(ServiceUnavailable {
                reason: format!(
                    "{} holds no Lore directory, and {EXTERNAL_ROOT_MOVING}",
                    repository_path.display()
                ),
            }))
        }
        Ok(_) => LoreErrorDetail::from_error(&RepositoryError::from(RepositoryNotFound {
            repository: repository_path.display().to_string(),
        })),
        Err(err) => LoreErrorDetail::from_error(&err),
    })
}

/// On `Err`, the error has already been dispatched to the callback.
async fn prepare_repository_call(
    mut globals: LoreGlobalArgs,
    callback: LoreEventCallback,
) -> Result<(PathBuf, Arc<ExecutionContext>), i32> {
    let repository_path = resolve_repository_path(&mut globals);

    let execution = setup_execution(globals, callback);

    // Inside the call's scope, so the external root of a virtual instance is the one of the global
    // data directory the call carries: a service relaying calls for another global data directory
    // would otherwise look in its own.
    let missing = LORE_CONTEXT
        .scope(execution.clone(), async {
            missing_repository(&repository_path)
        })
        .await;
    let Some(failure) = missing else {
        return Ok((repository_path, execution));
    };
    // A pre-command failure reports the same status, return value, and
    // detail as a command failure. Complete inside the execution scope so
    // the failure log routes to the dispatcher.
    let status = LORE_CONTEXT
        .scope(execution, async move {
            execution_context().dispatcher.complete(failure).await
        })
        .await;
    Err(status)
}

/// The outcome of a call whose command on `repository` ended in `detail`, once the index writes
/// the command held back ([`RepositoryContext::flush_held_back`]) are written, whatever the command
/// returned: `detail` where the command failed, with a failure of the flush logged
/// ([`RepositoryContext::flush_held_back_after_failure`]), and otherwise the error of the flush
/// where it fails.
async fn held_back_writes_outcome(
    repository: &RepositoryContext,
    detail: LoreErrorDetail,
) -> LoreErrorDetail {
    let options = execution_context().globals().flush_options();
    if detail.error_code != 0 {
        repository.flush_held_back_after_failure(options).await;
        return detail;
    }
    match repository.flush_held_back(options).await {
        Err(err) => LoreErrorDetail::from_error(&err),
        Ok(()) => detail,
    }
}

fn post_command_cleanup(repository: Arc<RepositoryContext>) -> std::sync::Weak<RepositoryContext> {
    repository.try_spawn_post_command_flush(execution_context().globals().flush_options());

    if let Some(duration) = execution_context().globals().store_keep_alive_duration() {
        repository.spawn_keep_alive(duration);
    }

    Arc::downgrade(&repository)
}

fn check_no_lingering_repository(weak: Option<std::sync::Weak<RepositoryContext>>) {
    if let Some(repository) = weak
        && repository.strong_count() > 0
    {
        // A stray strong reference means the command spawned a task that
        // outlives completion and is holding the repository context.
        lore_warn!("Repository has strong reference remaining after completion");
        debug_assert!(
            repository.strong_count() == 0,
            "Repository has strong reference remaining after completion"
        );
    }
}

pub async fn no_repository_call<Arg, T, F, Fut, ResT, ErrT>(
    globals: LoreGlobalArgs,
    callback: LoreEventCallback,
    args: Arg,
    caller: T,
    command: F,
) -> i32
where
    ErrT: FfiError + HasTrace + std::fmt::Display,
    Arg: std::fmt::Debug,
    F: FnOnce(Arg) -> Fut,
    Fut: Future<Output = Result<ResT, ErrT>> + 'static,
{
    let execution = setup_execution(globals, callback);

    LORE_CONTEXT
        .scope(execution, async move {
            log_command_info(&caller, &args);

            let time_start = Instant::now();

            let detail = LoreErrorDetail::from_result(&command(args).await);

            log_command_done(&caller, time_start);
            execution_context().dispatcher.complete(detail).await
        })
        .await
}
