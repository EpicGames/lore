use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Duration;

use lore_base::error::InvalidPath;
use lore_base::log::LoreLogLevel;
use lore_base::lore_spawn;
use lore_base::runtime::core_runtime;
use lore_base::runtime::spawned_blocking_task;
use lore_error_set::ForwardStrict;
use lore_error_set::error_set;
use lore_revision::fs::mount_manager_state::MountManagerState;
use lore_revision::global::DEFAULT_IDLE_CONNECTION_TIMEOUT;
use lore_revision::global::GlobalConfig;
use lore_revision::global::SwfsSettings;
use lore_revision::lore_warn;
use lore_revision::service_state::ServiceStateImpl;
use lore_revision::util::config::SaveableConfig;
use lore_transport::connection::close_idle_connections;

use crate::interface::LoreGlobalArgs;
use crate::remote::connection::ConnectionId;
use crate::remote::connection::serve_connection;
use crate::remote::network::UdsConnectionError;
use crate::remote::network::UdsListener;
use crate::remote::network::UdsStream;
use crate::remote::network::uds_supported;
use crate::remote::service_process::ServiceStartGuard;
use crate::remote::service_process::ServiceStopRequest;
use crate::remote::service_process::begin_service_start;
use crate::remote::service_process::register_service_process;
use crate::remote::service_process::service_executable_in;
use crate::remote::service_process::wait_until_a_service_is_listening;
use crate::remote::service_socket_name;
use crate::service::initialization::background_recovery;
use crate::service::initialization::initialize_service;

#[error_set]
pub enum ServiceMainError {
    InvalidPath,
}

/// Bounds how long shutdown waits for the accept loop to unwind, so that a
/// wake-up connection that never lands cannot keep the process alive. Anything
/// left behind is a stale socket, which the next start detects and removes.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the service keeps running after a stop request arrives, so that the
/// reply reaches a caller waiting for it over IPC before the service tears
/// itself down. The reply is a few small writes to a socket the caller is
/// already reading, so this is margin rather than a measured cost.
const STOP_REPLY_DRAIN: Duration = Duration::from_millis(500);

/// Printed once the socket is bound, so that whoever started the service can
/// tell when it began accepting connections.
const LISTENING_MESSAGE: &str = "Lore service listening";

/// Stops a service start, once armed, after it listens on its socket and before it serves
/// connections.
#[cfg(feature = "test-util")]
pub static LISTENED: std::sync::LazyLock<lore_revision::test_util::ArmedPause> =
    std::sync::LazyLock::new(lore_revision::test_util::ArmedPause::default);

/// Stops a service start, once armed, after it claims its socket and records that it runs in this
/// process, and before it initializes and listens.
#[cfg(feature = "test-util")]
pub static CLAIMED: std::sync::LazyLock<lore_revision::test_util::ArmedPause> =
    std::sync::LazyLock::new(lore_revision::test_util::ArmedPause::default);

/// Stops a service start, once armed, whose socket claim another holder refused, before it waits
/// for that holder to answer.
#[cfg(feature = "test-util")]
pub static REFUSED: std::sync::LazyLock<lore_revision::test_util::ArmedPause> =
    std::sync::LazyLock::new(lore_revision::test_util::ArmedPause::default);

/// Reported by a service that exits because another one has claimed the socket.
const CLAIM_REFUSED_MESSAGE: &str = "Another Lore service has claimed the socket";

/// Runs the service in this process until a stop is requested, either over IPC
/// by `lore service stop` or in this process by `quit`.
///
/// The working directory of the process is left as it is: it is not this
/// function's to change when embedded, so the process that serves alone parks it
/// itself before calling this.
///
/// The process owns one `service_state`, handed in so that nothing below reaches
/// for the global itself.
pub async fn service_main(
    globals: LoreGlobalArgs,
    service_state: Arc<ServiceStateImpl>,
) -> Result<(), ServiceMainError> {
    if !uds_supported() {
        return Err(ServiceMainError::internal("IPC not supported on this OS"));
    }

    // Initialize uptime tracking early so all errors can be captured.
    service_state.initialize();

    // From here a stop asked for in this process is kept, so that one arriving
    // before the service is serving still ends it.
    let Some(start) = begin_service_start() else {
        return Err(ServiceMainError::internal(
            "A Lore service is already running in this process",
        ));
    };

    // Claimed ahead of initializing, which mounts every instance: a process that would lose the
    // socket must find out before it mounts anything, since its mounts die with it.
    let Some(claim) = UdsListener::claim(service_socket_name())
        .forward::<ServiceMainError>("Failed to claim the service socket")?
    else {
        return Err(refuse_claimed_socket(&start).await);
    };
    // Before the listen, so that a command in this process acts on this service here.
    register_service_process(&start);
    #[cfg(feature = "test-util")]
    CLAIMED.pass().await;

    // Taken before the mounts are made, so that every way out of the service from here closes
    // them, dropping this future at an await among them, once the background recovery has ended.
    let mounts = CloseOnExit::new({
        let service_state = Arc::clone(&service_state);
        move || async move {
            service_state.end_background_recovery().await;
            close_swfs_mounts(&service_state).await;
        }
    });

    // What the service takes from the global config, so that the config itself is not held for
    // as long as the service runs.
    let (swfs_settings, idle_connection_timeout, configured_executable) = {
        let config = service_config().await;
        (
            swfs_settings(config.as_ref()),
            config.as_ref().map_or(
                DEFAULT_IDLE_CONNECTION_TIMEOUT,
                GlobalConfig::service_idle_connection_timeout,
            ),
            service_executable_in(config.as_ref()).ok(),
        )
    };
    // Brings up the mount manager and routes its events into the service state.
    let recovers = initialize_service(globals, Arc::clone(&service_state), swfs_settings)
        .await
        .forward::<ServiceMainError>("Failed initializing service")?;

    let listener: UdsListener = match claim.listen() {
        Ok(listener) => listener,
        Err(error) => {
            mounts.close().await;
            return Err(error).forward::<ServiceMainError>("Failed to start listener socket");
        }
    };
    println!("{LISTENING_MESSAGE}");
    #[cfg(feature = "test-util")]
    LISTENED.pass().await;
    if recovers {
        service_state.hold_background_recovery(lore_spawn!(
            "external root recovery",
            background_recovery(Arc::clone(&service_state))
        ));
    }
    report_build_that_is_not_the_configured_one(configured_executable);

    let stop_request = start.stop_request();

    let _idle_connections = close_idle_connections(idle_connection_timeout);

    // Declared after `start` and `mounts`, so that it drops first: the accept loop is
    // told to end before the process stops being one that runs a service, and before the
    // mounts close, including when this future is dropped before it finishes.
    let mut accept_shutdown = AcceptShutdown::new();
    let (accept_thread, accept_ended) =
        match start_accept_loop(listener, Arc::clone(&service_state), accept_shutdown.flag()) {
            Ok(started) => started,
            Err(error) => {
                mounts.close().await;
                return Err(ServiceMainError::internal_with_context(
                    error,
                    "starting the thread that accepts the service's connections",
                ));
            }
        };

    wait_for_stop(&stop_request).await;

    println!("Shutting down Lore service");
    if let Err(error) = accept_shutdown.shut_down() {
        service_state.push_log(
            LoreLogLevel::Error,
            format!("Failed to wake the accept loop: {error}"),
        );
    }
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, accept_ended).await {
        Ok(_ended) => {
            // The thread reports the loop's end as its last action, so the join waits only while
            // the thread exits. It fails only for a panic, which aborts the shipped build.
            let _ = accept_thread.join();
        }
        // The thread is left in `accept`: a join would wait as long as it does.
        Err(_elapsed) => service_state.push_log(
            LoreLogLevel::Error,
            "Timed out waiting for the accept loop to stop".to_string(),
        ),
    }

    // Once no command can arrive to use a mount, and however the stop was asked for.
    mounts.close().await;

    Ok(())
}

/// Starts `lore-svc-accept`, a thread that accepts the service's connections on `listener` and
/// serves each until `shutting_down` is set and a connection wakes it. Returns the thread and a
/// receiver that resolves once the loop has ended, which the thread reports as its last action.
///
/// The loop waits in `accept` as long as the service runs, so its thread is outside the thread
/// limit: the core blocking pool reads every connection's requests, and a limit can leave it one
/// thread. The loop runs on that thread, entered into the core runtime, in the caller's context,
/// and counts among the caller's tasks.
fn start_accept_loop(
    listener: UdsListener,
    service_state: Arc<ServiceStateImpl>,
    shutting_down: Arc<AtomicBool>,
) -> std::io::Result<(JoinHandle<()>, tokio::sync::oneshot::Receiver<()>)> {
    let accept_loop = spawned_blocking_task(move || {
        let mut connection_id = 0;
        loop {
            match listener.accept() {
                Ok(stream) => {
                    if shutting_down.load(Ordering::SeqCst) {
                        break;
                    }
                    let new_connection_id = connection_id;
                    connection_id += 1;
                    serve_connection(
                        service_state.clone(),
                        ConnectionId(new_connection_id),
                        stream,
                    );
                }
                Err(err) => {
                    if shutting_down.load(Ordering::SeqCst) {
                        break;
                    }
                    service_state
                        .push_log(LoreLogLevel::Error, format!("Failed when accepting: {err}"));
                }
            }
        }
    });
    let core = core_runtime();
    let (ended, ended_receiver) = tokio::sync::oneshot::channel();
    let thread = std::thread::Builder::new()
        .name("lore-svc-accept".to_string())
        .spawn(move || {
            let _core = core.enter();
            accept_loop();
            let _ = ended.send(());
        })?;
    Ok((thread, ended_receiver))
}

/// The global config the service reads its settings from when it starts. A config that cannot be
/// read leaves each setting at its default, since the service runs either way.
async fn service_config() -> Option<GlobalConfig> {
    match GlobalConfig::load().await {
        Ok(config) => Some(config),
        Err(error) => {
            lore_warn!(
                "Could not read the [service] settings from the global config, leaving them at \
                 their defaults: {error}"
            );
            None
        }
    }
}

/// The `[service.swfs]` settings of `config`, or none where the config could not be read, which
/// leaves the registered SWFS instances unmounted. A value outside its range is brought to the
/// nearest end of it, and its key is logged.
fn swfs_settings(config: Option<&GlobalConfig>) -> Option<SwfsSettings> {
    let config = config?;
    let (settings, out_of_range) = SwfsSettings::from_config(&config.service.swfs);
    if !out_of_range.is_empty() {
        lore_warn!(
            "[service.swfs] sets {} outside its range in the global config; the service uses \
             {settings:?}",
            out_of_range.join(", ")
        );
    }
    Some(settings)
}

/// Runs `close` when the service ends, however it ends: the service closes its SWFS mounts with it.
/// The mount manager is a static, which is never dropped, so a mount not closed by the service is
/// left to the driver when the process ends - and the driver does not tear down a mount whose client
/// went away without closing it, which keeps it from unloading.
///
/// [`close`](Self::close) runs it and waits. Dropped without that, as when the service future is
/// dropped, the guard runs it on a task of its own, which outlives the future. It runs once either
/// way: a close cut short by the future being dropped is not started again, so the close has to
/// finish its work where a dropped future cannot stop it, as `close_swfs_mounts` does on a blocking
/// thread.
#[lore_macro::test_pub]
struct CloseOnExit<Close, Closing>
where
    Close: FnOnce() -> Closing,
    Closing: Future<Output = ()> + Send + 'static,
{
    close: Option<Close>,
}

impl<Close, Closing> CloseOnExit<Close, Closing>
where
    Close: FnOnce() -> Closing,
    Closing: Future<Output = ()> + Send + 'static,
{
    #[lore_macro::test_pub]
    fn new(close: Close) -> Self {
        Self { close: Some(close) }
    }

    /// Runs the close and waits for it.
    #[lore_macro::test_pub]
    async fn close(mut self) {
        if let Some(close) = self.close.take() {
            close().await;
        }
    }
}

impl<Close, Closing> Drop for CloseOnExit<Close, Closing>
where
    Close: FnOnce() -> Closing,
    Closing: Future<Output = ()> + Send + 'static,
{
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            // Detached: nothing is left to wait for it, and the close must run all the same.
            drop(lore_spawn!(close()));
        }
    }
}

async fn close_swfs_mounts(service_state: &ServiceStateImpl) {
    let Some(manager) = MountManagerState::mount_manager() else {
        return;
    };
    if let Err(error) = manager.swfs().close_all().await {
        service_state.push_log(LoreLogLevel::Error, error.to_string());
    }
}

/// Ends the accept loop, which owns the listener on a thread of its own that a
/// dropped future cannot cancel. Ending it is a flag the loop checks and a
/// connection that wakes it from `accept`, done on drop as well, so that a service
/// future dropped mid-run does not leave an unreachable service holding the socket.
struct AcceptShutdown {
    shutting_down: Arc<AtomicBool>,
    done: bool,
}

impl AcceptShutdown {
    fn new() -> Self {
        Self {
            shutting_down: Arc::new(AtomicBool::new(false)),
            done: false,
        }
    }

    fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutting_down)
    }

    /// Tells the loop to end and wakes it. Reports a failure to wake it.
    fn shut_down(&mut self) -> Result<(), UdsConnectionError> {
        self.done = true;
        self.shutting_down.store(true, Ordering::SeqCst);
        UdsStream::connect(service_socket_name()).map(drop)
    }
}

impl Drop for AcceptShutdown {
    fn drop(&mut self) {
        if !self.done {
            // Nothing to report to: the future is gone. A failed wake leaves a stale
            // socket, which the next start detects and removes.
            let _ = self.shut_down();
        }
    }
}

/// Waits for the service holding the claim to answer, then reports the refusal. The command that
/// started this process gives it a short grace once it exits, which a winner still mounting its
/// instances can outlast, so exiting at once would fail that command. A quit ends the wait.
async fn refuse_claimed_socket(start: &ServiceStartGuard) -> ServiceMainError {
    #[cfg(feature = "test-util")]
    REFUSED.pass().await;
    let stop_request = start.stop_request();
    let outcome = match tokio::select! {
        outcome = wait_until_a_service_is_listening() => Some(outcome),
        () = stop_request.requested() => None,
    } {
        None => ", and stopped waiting for it on a quit",
        Some(Ok(true)) => "",
        Some(Ok(false)) => ", and it did not answer in time",
        Some(Err(error)) => {
            return ServiceMainError::internal_with_context(
                error,
                "waiting for the service holding the socket claim to answer",
            );
        }
    };
    ServiceMainError::internal(format!(
        "{CLAIM_REFUSED_MESSAGE} {}{outcome}",
        service_socket_name()
    ))
}

/// Reports serving from a build other than `configured`, the one that would be started
/// automatically, which is the one the global config names when it names any.
///
/// Running a service from a chosen build is allowed: whoever ran this command
/// picked it. What is not wanted is silence about it afterwards, when a service
/// started long ago from a stale path is serving a machine and nothing says so.
fn report_build_that_is_not_the_configured_one(configured: Option<std::path::PathBuf>) {
    let Some(configured) = configured else {
        return;
    };
    let Ok(running) = std::env::current_exe() else {
        return;
    };

    // Compared through the filesystem where possible, so that a link or a
    // relative path to the same build does not read as a different one.
    let resolve =
        |path: &std::path::Path| std::fs::canonicalize(path).unwrap_or(path.to_path_buf());
    if resolve(&configured) == resolve(&running) {
        return;
    }

    println!(
        "Serving from {}, which is not the configured Lore service ({})",
        running.display(),
        configured.display()
    );
}

/// Waits for a stop, asked for over IPC by `lore service stop` or in this
/// process by `quit`.
async fn wait_for_stop(stop_request: &ServiceStopRequest) {
    stop_request.requested().await;

    // A caller that asked over IPC is waiting for its reply on a connection this
    // process owns, so the reply drains before the teardown.
    tokio::time::sleep(STOP_REPLY_DRAIN).await;
}
