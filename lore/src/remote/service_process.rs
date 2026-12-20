// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The service process a call is served by: connecting to the one that runs,
//! starting one when none does, and stopping the one that runs in this process.
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use lore_base::error::ServiceUnavailable;
use lore_error_set::prelude::*;
use lore_revision::global::GlobalConfig;
use lore_revision::lore_debug;
use lore_revision::lore_warn;
use lore_revision::util::config::SaveableConfig;
use parking_lot::Mutex;
use parking_lot::MutexGuard;
use parking_lot::RwLock;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::remote::network::UdsStream;
use crate::remote::network::uds_supported;
use crate::remote::service_socket_name;

#[error_set]
pub enum ServiceProcessError {
    ServiceUnavailable,
}

/// Reports that no service could be reached, with `reason` saying why.
fn unavailable(reason: impl Into<String>) -> ServiceProcessError {
    ServiceUnavailable {
        reason: reason.into(),
    }
    .into()
}

/// Environment variable that sets the executable to start the service with,
/// overriding the one in the global config.
#[lore_macro::test_pub]
const SERVICE_EXECUTABLE_VAR: &str = "LORE_SERVICE_EXECUTABLE";

/// Where the global config names an executable, for messages that ask a reader
/// to set it.
#[lore_macro::test_pub]
const SERVICE_EXECUTABLE_SETTING: &str = "[service] executable";

/// Arguments that make the executable run as the service.
const SERVICE_RUN_ARGUMENTS: [&str; 2] = ["service", "run"];

/// How long a caller waits for a service to answer after starting one. It
/// covers starting a process and binding the socket, and when several callers
/// start one at once it also covers the wait for whichever process won the
/// claim, so it is measured in seconds rather than milliseconds. A service that
/// lost the claim waits as long for the winner to answer.
const SERVICE_START_TIMEOUT: Duration = Duration::from_secs(10);

/// How much of that wait is left once the service this caller started has
/// exited. A service that lost the claim exits once a service answers or
/// [`SERVICE_START_TIMEOUT`] passes, and one that cannot run here exits at once;
/// neither is worth the rest of the wait.
const SERVICE_EXITED_GRACE: Duration = Duration::from_secs(2);

/// Delay between connection attempts while waiting for a service to answer.
/// One attempt is one connect on a local socket, so attempting this often costs
/// little and keeps the wait close to how long the service took to bind.
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(20);

/// How long a stop waits for the socket to be free once the service has
/// acknowledged it.
///
/// Comfortably above the service's own bound on shutting down: it drains the
/// reply, then unwinds its accept loop under a five-second cap of its own. A
/// wait shorter than that would report a failure for a service that was still
/// stopping normally.
const STOP_RELEASE_TIMEOUT: Duration = Duration::from_secs(10);

/// The executable from the environment variable, trimmed, with a blank value read as unset so
/// that clearing the field removes it.
fn executable_from_environment(from_env: Option<OsString>) -> Option<OsString> {
    from_env.filter(|value| !value.to_string_lossy().trim().is_empty())
}

/// The executable from the config, trimmed, with a blank value read as unset so
/// that clearing the field removes it.
fn executable_from_config(from_config: Option<&str>) -> Option<&str> {
    from_config.map(str::trim).filter(|value| !value.is_empty())
}

/// The executable to start the service with, from the environment variable or
/// the global config.
///
/// This ensures that clients of different versions sharing a machine have a predictable service
/// version.
#[lore_macro::test_pub]
fn resolve_service_executable(
    from_env: Option<OsString>,
    from_config: Option<&str>,
) -> Result<PathBuf, ServiceProcessError> {
    if let Some(executable) = executable_from_environment(from_env) {
        return Ok(PathBuf::from(executable));
    }

    if let Some(executable) = executable_from_config(from_config) {
        return Ok(PathBuf::from(executable));
    }

    Err(unavailable(format!(
        "no service executable set; set one under \
         {SERVICE_EXECUTABLE_SETTING} in the global config, or in {SERVICE_EXECUTABLE_VAR}"
    )))
}

/// The executable named to start the service with, and whether the global config could be read.
///
/// A config that cannot be read leaves the executable unknown rather than failing
/// the call. Most callers have none set, so a config Lore cannot read is reported
/// and stepped over.
pub async fn service_executable() -> (Result<PathBuf, ServiceProcessError>, bool) {
    match GlobalConfig::load().await {
        Ok(config) => (service_executable_in(Some(&config)), true),
        Err(error) => {
            lore_warn!(
                "Could not read {SERVICE_EXECUTABLE_SETTING} from the global config: {error}"
            );
            (service_executable_in(None), false)
        }
    }
}

/// The executable to start the service with, from the environment variable or `config`, which is
/// `None` for a config that could not be read.
pub(crate) fn service_executable_in(
    config: Option<&GlobalConfig>,
) -> Result<PathBuf, ServiceProcessError> {
    resolve_service_executable(
        std::env::var_os(SERVICE_EXECUTABLE_VAR),
        config.and_then(GlobalConfig::service_executable),
    )
}

/// Whether this program's own executable runs the service when started with
/// [`SERVICE_RUN_ARGUMENTS`]. Set once through [`serve_from_this_executable`].
static SERVES_FROM_THIS_EXECUTABLE: AtomicBool = AtomicBool::new(false);

/// Records that this program's own executable runs the service when started with
/// `service run`.
///
/// A start asked for outright, and a command only the service may carry out, such as one
/// that makes a virtual clone, then start a service from this executable when none is
/// running and none is named. A program whose executable does not run the service that
/// way must not call this: it would be started in place of a service.
pub fn serve_from_this_executable() {
    SERVES_FROM_THIS_EXECUTABLE.store(true, Ordering::Release);
}

/// Whether this program has called [`serve_from_this_executable`], as the Lore CLI does.
pub(crate) fn serves_from_this_executable() -> bool {
    SERVES_FROM_THIS_EXECUTABLE.load(Ordering::Acquire)
}

/// The executables a caller may start a service from when none is running.
#[lore_macro::test_pub]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServiceStart {
    /// The one named in `LORE_SERVICE_EXECUTABLE` or `[service] executable`. Relaying, once
    /// turned on, is on for every program on the machine that links the library, so without a
    /// name the build serving the machine would be whichever relayed first.
    Named,
    /// The named one, else this program's own where it runs the service
    /// ([`serve_from_this_executable`]). For a start asked for outright, and for a command
    /// only the service may carry out, which has no other place to run.
    NamedOrThisProgram,
}

/// The executable a `start` may start a service from: `named`, else, where none is named,
/// this program's own, from `this_executable`, where `start` allows it and `may_serve` holds.
/// `may_serve` is false for a program that doesn't run the service, and where the global config
/// couldn't be read, as it may name one. Fails as `named` does otherwise, and says so as well
/// when this program's own cannot be found.
#[lore_macro::test_pub]
fn executable_to_start(
    named: Result<PathBuf, ServiceProcessError>,
    start: ServiceStart,
    may_serve: bool,
    this_executable: impl FnOnce() -> std::io::Result<PathBuf>,
) -> Result<PathBuf, ServiceProcessError> {
    let none_named = match named {
        Err(ServiceProcessError::ServiceUnavailable(unavailable))
            if start == ServiceStart::NamedOrThisProgram && may_serve =>
        {
            unavailable.into_inner().reason
        }
        named => return named,
    };
    this_executable().map_err(|error| {
        unavailable(format!(
            "finding this program's executable failed: {error}, and {none_named}"
        ))
    })
}

/// Environment variable that turns relaying on or off, overriding the setting
/// in the global config.
const USE_SERVICE_VAR: &str = "LORE_USE_SERVICE";

/// Where the global config turns relaying on, for messages naming it.
const USE_SERVICE_SETTING: &str = "[service] use_automatically";

/// The decision already made in this process, so that a config file is read
/// once rather than on every call. A caller that changes the setting from inside
/// the process clears it through [`forget_whether_service_is_in_use`].
static SERVICE_IN_USE: RwLock<Option<bool>> = RwLock::new(None);

/// Whether a value written as a word means off.
///
/// `LORE_USE_SERVICE=0` has to turn relaying off. Reading any non-empty value as
/// on, which is what a bare emptiness check does, makes the obvious way to
/// disable something enable it instead.
fn reads_as_off(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// Whether relaying is asked for, from the environment variable for this command
/// and the setting in the config.
///
/// A blank value reads as unset and defers to the config, matching how a blank
/// `[service] executable` defers to the config.
#[lore_macro::test_pub]
fn relaying_is_asked_for(from_env: Option<OsString>, from_config: bool) -> bool {
    if let Some(from_env) = from_env {
        let from_env = from_env.to_string_lossy();
        if !from_env.trim().is_empty() {
            return !reads_as_off(&from_env);
        }
    }
    from_config
}

/// Reports settings that may not relay as expected, for a caller that has just
/// written one of them.
///
/// Relaying can use a service that is already running, but starting one when
/// none is running requires an executable. A user turning relaying on without
/// setting an executable may not realize commands will fail if no service is
/// running.
pub(crate) fn report_settings_update_that_will_not_relay(config: &GlobalConfig) {
    if !config.use_service_automatically() {
        return;
    }

    if service_executable_in(Some(config)).is_ok() {
        return;
    }

    lore_warn!(
        "No service executable is set. Commands will use a service that is \
         already running, but will fail if none is running. To let commands \
         start a service when needed, set an executable with \
         `lore service set-executable <path>`, or under \
         {SERVICE_EXECUTABLE_SETTING} in the global config."
    );
}

/// The config values the relaying decision reads, so the two loaders below agree
/// on what they take from a config they could not read.
struct ServiceSettings {
    relaying_on: bool,
}

impl ServiceSettings {
    fn from(config: &GlobalConfig) -> Self {
        Self {
            relaying_on: config.use_service_automatically(),
        }
    }

    /// What an unreadable config yields: relaying off, which is the setting's own
    /// default, so a config Lore cannot read is reported and stepped over rather
    /// than failing the call.
    fn unreadable(error: &impl std::fmt::Display) -> Self {
        lore_warn!("Could not read {USE_SERVICE_SETTING} from the global config: {error}");
        Self { relaying_on: false }
    }

    /// Whether calls are relayed to the service, which is when relaying is asked for.
    ///
    /// An executable is not required here: a service already running can be used
    /// without one. Only starting a service when none is running requires a named
    /// executable, and that check happens in [`connect_or_spawn_service`].
    fn decide_use_service(&self) -> bool {
        relaying_is_asked_for(std::env::var_os(USE_SERVICE_VAR), self.relaying_on)
    }
}

/// Whether this process is the service, set once by [`initialize_service`] before it starts
/// handling connections.
///
/// A FUSE instance's commands, and a clone or create whose `vfs` resolves to FUSE, are always
/// forced to relay to the service (see `command_requires_service` in `call_delegation`), but the
/// service handling a relayed command re-enters the same dispatch path — without this flag it
/// would relay to itself forever. Never cleared, unlike [`service_runs_in_this_process`], which
/// answers false again once the service ends.
///
/// [`initialize_service`]: crate::service::initialization::initialize_service
static IN_SERVICE_PROCESS: AtomicBool = AtomicBool::new(false);

pub(crate) fn mark_running_as_service() {
    IN_SERVICE_PROCESS.store(true, Ordering::Release);
}

#[lore_macro::test_pub]
pub(crate) fn running_as_service() -> bool {
    IN_SERVICE_PROCESS.load(Ordering::Acquire)
}

/// Whether this call is carried out by the service rather than here.
///
/// Decided once per process: an embedder makes many calls, and each would
/// otherwise read the config file again to learn something that does not change
/// underneath it.
pub(crate) async fn service_in_use() -> bool {
    if let Some(decided) = *SERVICE_IN_USE.read() {
        return decided;
    }

    let settings = match GlobalConfig::load().await {
        Ok(config) => ServiceSettings::from(&config),
        Err(error) => ServiceSettings::unreadable(&error),
    };

    let decided = settings.decide_use_service();
    *SERVICE_IN_USE.write() = Some(decided);
    decided
}

/// Whether calls are relayed, answered without a runtime.
///
/// The runtime is sized before the first call runs, and a relaying process wants
/// a smaller one than a working process, so that decision has to be made before
/// there is a runtime to make it on. Reads the config with the blocking loader
/// for the same reason, and fills the same answer [`service_in_use`] reads, so
/// the file is read once either way.
pub(crate) fn service_in_use_blocking() -> bool {
    if let Some(decided) = *SERVICE_IN_USE.read() {
        return decided;
    }

    let settings = match GlobalConfig::load_blocking() {
        Ok(config) => ServiceSettings::from(&config),
        Err(error) => ServiceSettings::unreadable(&error),
    };

    let decided = settings.decide_use_service();
    *SERVICE_IN_USE.write() = Some(decided);
    decided
}

/// Forgets the decision, so that a setting changed in this process is read again
/// rather than answered from before the change.
pub(crate) fn forget_whether_service_is_in_use() {
    *SERVICE_IN_USE.write() = None;
}

/// Releases the service from the session and terminal of the command starting
/// it, so that it outlives them — and, on Windows, from its caller's standard
/// handles, so that they outlive the service rather than the other way around.
///
/// A service that shares its caller's session is sent the same `SIGHUP` when
/// that terminal closes, which would end it along with the shell that happened
/// to run the first command. On Unix that means its own session, via `setsid` in
/// the child between fork and exec. On Windows it means no inherited console and
/// no console of its own, which would otherwise appear as a stray window.
#[lore_macro::test_pub]
fn detach_from_caller(command: &mut Command) {
    #[cfg(target_family = "unix")]
    {
        use std::os::unix::process::CommandExt;

        // Safety: runs in the forked child before exec, where only
        // async-signal-safe calls are allowed. `setsid` is one of them (POSIX
        // lists it as such) and reads no memory through pointers. It fails only
        // for a process that already leads its group, which a fresh child never
        // does, so an error here means something is wrong enough to report
        // rather than to start an attached service over.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;

        /// `DETACHED_PROCESS`: the service inherits no console from its caller.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        /// `CREATE_NO_WINDOW`: nor does it get a console window of its own.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        keep_standard_handles_out_of_the_service();
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
}

/// Stops this process's standard handles being inherited by the service, so
/// that a caller reading this process's output sees it end.
///
/// `CreateProcessW` with handle inheritance on — which `std::process` uses, to
/// pass the service its `NUL` handles — copies *every* inheritable handle into
/// the child, not only the three it was given. A parent that runs this program
/// with its output piped hands it the pipes' write ends marked inheritable, and
/// an inherited handle keeps that mark, so the service inherits them too. The
/// service is built to outlive this process, so the pipes never close, and the
/// parent waiting to read them to the end waits forever. That is any program
/// capturing `lore`'s output on a machine with the service turned on: a build
/// script, a hook, an editor — measured, it is also this suite's own Windows
/// run, where one such wait ate the whole job.
///
/// Clearing `HANDLE_FLAG_INHERIT` on this process's three standard handles is
/// enough: writes to them are unaffected, and both `std::process` and `CPython`
/// duplicate a handle afresh — inheritable — when asked to pass one on, so
/// later children that should share these handles still do. The flags are not
/// restored afterwards, because restoring makes a race of it: another thread
/// spawning during the window would leak the handles the same way, sometimes.
///
/// What this does not do is stop the service inheriting *other* inheritable
/// handles a program that links the library may hold. Only a spawn that lists
/// the handles the child may take — `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` — closes
/// that, and from `std::process` that is `Command::inherit_handles` /
/// `raw_attribute`, both unstable at the time of writing. This buys the part
/// that hangs callers, without hand-rolling `CreateProcessW`.
#[cfg(target_os = "windows")]
fn keep_standard_handles_out_of_the_service() {
    use windows_sys::Win32::Foundation::HANDLE_FLAG_INHERIT;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Foundation::SetHandleInformation;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_ERROR_HANDLE;
    use windows_sys::Win32::System::Console::STD_INPUT_HANDLE;
    use windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE;

    for standard_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // Safety: necessary to call windows APIs. `GetStdHandle` takes no
        // pointers; `SetHandleInformation` is called only on a handle it
        // returned, after screening the two values that mean there is none.
        unsafe {
            let handle = GetStdHandle(standard_handle);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            // Best effort: a flag this cannot clear leaves that handle as
            // inheritable as it was before this function existed.
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// Services started by this process, kept only so that they can be collected.
///
/// Dropping a `Child` leaves the process it names a zombie once it exits, for as
/// long as the process that started it runs. For a command that is no time at
/// all — it exits, and the service is left to init. For a program that links the
/// library and runs for days, a service that started and later stopped would sit
/// in the process table until the program itself ended.
static STARTED_SERVICES: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Collects the services started here that have since exited.
///
/// Called at the three points a program that outlives its services is known or
/// last able to have lost one: before starting another, which is why it is back
/// here at all; once a stop finds nothing listening, for a program that stops
/// its service and never starts another; and from `lore::shutdown()`, after
/// which no service call will come to do either.
///
/// Not on a timer. What is left uncovered is a service that dies of its own
/// accord in a program that then makes no further service call and never shuts
/// the library down — one process table entry, held until that program exits,
/// against a task polling for the life of every program that ever started a
/// service.
#[lore_macro::test_pub]
pub(crate) fn collect_exited_services() {
    STARTED_SERVICES
        .lock()
        .retain_mut(|service| !matches!(service.try_wait(), Ok(Some(_))));
}

/// Keeps a started service, whether it won the socket or lost it, so that it can
/// be collected once it exits.
#[lore_macro::test_pub]
fn remember_started_service(service: Child) {
    STARTED_SERVICES.lock().push(service);
}

/// Whether the service process `process_id` is kept for collection.
#[cfg(feature = "test-util")]
pub fn keeps_started_service(process_id: u32) -> bool {
    STARTED_SERVICES
        .lock()
        .iter()
        .any(|service| service.id() == process_id)
}

/// Starts a service process running `executable`.
///
/// The service outlives the command that starts it, so it takes none of that
/// command's standard streams: a pipe left open would hold a reader waiting for
/// the service to exit, and anything the service wrote would land in the
/// caller's output. It is released from the caller's session for the same
/// reason — see [`detach_from_caller`].
fn spawn_service(executable: PathBuf) -> Result<Child, ServiceProcessError> {
    lore_debug!("Starting Lore service with {}", executable.display());

    let mut command = Command::new(&executable);
    command
        .args(SERVICE_RUN_ARGUMENTS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_from_caller(&mut command);

    let service = command.spawn().map_err(|error| {
        unavailable(format!("starting {} failed: {error}", executable.display()))
    })?;
    Ok(service)
}

/// One connection attempt.
///
/// Nothing listening is the expected answer while a service is starting, and one
/// wait makes hundreds of attempts, so a refused connection is reported as
/// `None` rather than logged. Only a failure to make the attempt at all is an
/// error.
async fn connect_attempt() -> Result<Option<UdsStream>, ServiceProcessError> {
    let connection =
        lore_base::lore_spawn_blocking!(|| UdsStream::connect(service_socket_name()).ok())
            .await
            .internal("joining the service connect task")?;
    Ok(connection)
}

/// Connects to a service that is already running, without starting one.
///
/// Reports `None` when none is listening, so that a caller which acts only on a
/// running service can tell that apart from a failure to look for one.
pub(crate) async fn connect_to_running_service() -> Result<Option<UdsStream>, ServiceProcessError> {
    if !uds_supported() {
        return Err(unavailable("OS doesn't support IPC"));
    }
    #[cfg(feature = "test-util")]
    CONNECTING.pass().await;
    connect_attempt().await
}

/// Stops a connection to the running service, once armed, before it connects.
#[cfg(feature = "test-util")]
pub static CONNECTING: std::sync::LazyLock<lore_revision::test_util::ArmedPause> =
    std::sync::LazyLock::new(lore_revision::test_util::ArmedPause::default);

/// Connects to the service, starting one when none is running from an executable
/// `start` allows.
///
/// Several callers reach this at once with no service running, and each starts
/// one. Only the first to claim the socket keeps running, and the rest exit once
/// it answers, so what is waited for afterwards is *a* service answering rather
/// than the one this caller started: the callers whose service lost the claim
/// become clients of the one that won it.
pub(crate) async fn connect_or_spawn_service(
    start: ServiceStart,
) -> Result<UdsStream, ServiceProcessError> {
    if let Some(connection) = connect_to_running_service().await? {
        return Ok(connection);
    }
    start_and_connect(start).await
}

/// Starts a service from an executable `start` allows, and connects to the first service that
/// answers, as [`connect_or_spawn_service`] does where none is running.
pub(crate) async fn start_and_connect(
    start: ServiceStart,
) -> Result<UdsStream, ServiceProcessError> {
    let (named, config_read) = service_executable().await;
    let executable = executable_to_start(
        named,
        start,
        config_read && serves_from_this_executable(),
        std::env::current_exe,
    )?;
    spawn_service_and_connect(executable).await
}

/// Starts a service from `executable` and connects to the first service that answers, whether it
/// is the one started here or another that won the socket, as [`StartedService::connect`] does.
pub(crate) async fn spawn_service_and_connect(
    executable: PathBuf,
) -> Result<UdsStream, ServiceProcessError> {
    start_service(executable).await?.connect().await
}

/// Starts a service process running `executable`, once the services started here that have since
/// exited are collected.
pub(crate) async fn start_service(
    executable: PathBuf,
) -> Result<StartedService, ServiceProcessError> {
    collect_exited_services();
    #[cfg(feature = "test-util")]
    STARTING.pass().await;
    let process = lore_base::lore_spawn_blocking!(move || spawn_service(executable))
        .await
        .internal("joining the service start task")??;
    Ok(StartedService {
        process: Some(process),
    })
}

/// Stops a start of a service process, once armed, before it starts the process.
#[cfg(feature = "test-util")]
pub static STARTING: std::sync::LazyLock<lore_revision::test_util::ArmedPause> =
    std::sync::LazyLock::new(lore_revision::test_util::ArmedPause::default);

/// A service process [`start_service`] started. When dropped, it is kept for collection, as
/// [`remember_started_service`] keeps one, whether it answered, lost the socket to another
/// service, or was given up before it answered.
pub(crate) struct StartedService {
    /// The process, which only the drop takes.
    process: Option<Child>,
}

impl StartedService {
    /// Connects to the first service that answers, whether it is the one started here or another
    /// that won the socket. Fails once none has answered within [`SERVICE_START_TIMEOUT`], or soon
    /// after the started one exits.
    pub(crate) async fn connect(mut self) -> Result<UdsStream, ServiceProcessError> {
        let started = Instant::now();
        let deadline = started + SERVICE_START_TIMEOUT;
        let mut deadline_once_exited = None;
        loop {
            tokio::time::sleep(CONNECT_RETRY_DELAY).await;

            if let Some(connection) = connect_attempt().await? {
                return Ok(connection);
            }

            if deadline_once_exited.is_none()
                && self
                    .process
                    .as_mut()
                    .is_some_and(|process| matches!(process.try_wait(), Ok(Some(_))))
            {
                deadline_once_exited = Some(Instant::now() + SERVICE_EXITED_GRACE);
            }

            let now = Instant::now();
            if now >= deadline || deadline_once_exited.is_some_and(|exited| now >= exited) {
                let elapsed = started.elapsed().as_secs_f32();
                let state = self.process.as_mut().map_or_default(started_service_state);
                return Err(unavailable(format!(
                    "none accepted a connection in {elapsed:.1} seconds; {state}"
                )));
            }
        }
    }
}

impl Drop for StartedService {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            remember_started_service(process);
        }
    }
}

/// Waits up to [`SERVICE_START_TIMEOUT`] for a service to accept a connection,
/// and reports whether one did.
pub async fn wait_until_a_service_is_listening() -> Result<bool, ServiceProcessError> {
    wait_for_listening(true, SERVICE_START_TIMEOUT).await
}

/// Waits until nothing is listening.
///
/// A service acknowledges a stop over IPC and then keeps its socket while the
/// reply drains and its accept loop unwinds, so a caller that returns on the
/// acknowledgement leaves the socket held. A script or a test that stops one
/// service and starts another would then race the first one's shutdown, and the
/// second would find the socket taken.
pub(crate) async fn wait_until_no_service_is_listening() -> Result<(), ServiceProcessError> {
    let started = Instant::now();
    if wait_for_listening(false, STOP_RELEASE_TIMEOUT).await? {
        return Ok(());
    }
    // Not `ServiceUnavailable`: one is available, which is the problem.
    Err(ServiceProcessError::internal(format!(
        "a Lore service was asked to stop and was still listening {:.1} seconds later",
        started.elapsed().as_secs_f32()
    )))
}

/// Polls the socket until a service answers on it when `listening`, or until none does
/// otherwise, for up to `timeout`; answers whether that happened in time.
async fn wait_for_listening(
    listening: bool,
    timeout: Duration,
) -> Result<bool, ServiceProcessError> {
    let deadline = Instant::now() + timeout;
    loop {
        if connect_attempt().await?.is_some() == listening {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(CONNECT_RETRY_DELAY).await;
    }
}

/// What became of the service this caller started, to report alongside a wait
/// that ran out. It separates a service that failed to start from one that is
/// running but not answering.
fn started_service_state(service: &mut Child) -> String {
    match service.try_wait() {
        Ok(Some(status)) => format!("the service started here exited with {status}"),
        Ok(None) => "the service started here is still running".to_string(),
        Err(error) => format!("the service started here cannot be waited on: {error}"),
    }
}

/// The lifecycle of the service in this process, which changes only under the
/// lock on [`StopRequest`] so that starting, running and being asked to stop
/// cannot interleave.
#[derive(Default)]
struct StopState {
    /// Set once a stop has been asked for, and kept until the next service
    /// begins to start.
    requested: bool,
    /// Whether a service is running in this process at the moment: it has
    /// claimed its socket and not yet ended. Clear for a process that has stopped,
    /// or has not got as far as claiming its socket.
    running: bool,
    /// Whether a service is starting in this process, from the moment it begins
    /// until it ends. A stop asked for in that window is kept for the service
    /// to find once it is serving, rather than lost.
    starting: bool,
}

/// The stop request for a service running in this process.
#[lore_macro::test_pub]
struct StopRequest {
    state: Mutex<StopState>,
    notify: Notify,
}

impl StopRequest {
    #[lore_macro::test_pub]
    fn new() -> Self {
        Self {
            state: Mutex::new(StopState::default()),
            notify: Notify::new(),
        }
    }

    fn state(&self) -> MutexGuard<'_, StopState> {
        self.state.lock()
    }

    /// Claims the start for the caller, answering `false` when a service already
    /// starts or runs. Clearing the stop asked of an earlier service happens in
    /// the same step as publishing the start, so a stop that sees the start
    /// is never one this clears.
    #[lore_macro::test_pub]
    fn begin_start(&self) -> bool {
        let mut state = self.state();
        if state.starting {
            return false;
        }
        state.requested = false;
        state.starting = true;
        true
    }

    /// Ends the service that holds the start.
    #[lore_macro::test_pub]
    fn end_service(&self) {
        let mut state = self.state();
        state.running = false;
        state.starting = false;
    }

    #[lore_macro::test_pub]
    fn set_running(&self) {
        self.state().running = true;
    }

    #[lore_macro::test_pub]
    fn is_running(&self) -> bool {
        self.state().running
    }

    #[lore_macro::test_pub]
    fn is_requested(&self) -> bool {
        self.state().requested
    }

    /// Asks the service to stop, and reports whether there was one, starting or
    /// running, to ask. The request is stored before the wait is woken, so a wait
    /// that reads it afterwards sees the request either way.
    #[lore_macro::test_pub]
    fn request_stop(&self) -> bool {
        {
            let mut state = self.state();
            if !(state.running || state.starting) {
                return false;
            }
            state.requested = true;
        }
        self.notify.notify_one();
        true
    }
}

/// Held by the process that runs the service. It is both the request that
/// process waits on and the record that a service runs here, or has run here.
static STOP_REQUEST: OnceLock<Arc<StopRequest>> = OnceLock::new();

/// The stop request the process running the service waits on.
#[lore_macro::test_pub]
pub struct ServiceStopRequest {
    request: Arc<StopRequest>,
}

impl ServiceStopRequest {
    /// Resolves once a stop has been requested, including one requested before
    /// the wait began.
    pub async fn requested(&self) {
        while !self.request.is_requested() {
            self.request.notify.notified().await;
        }
    }
}

fn stop_request() -> &'static Arc<StopRequest> {
    STOP_REQUEST.get_or_init(|| Arc::new(StopRequest::new()))
}

/// Held by a service from the moment it begins to start until it ends, however
/// it ends. Dropping it makes the process one that runs no service.
pub struct ServiceStartGuard {
    request: Arc<StopRequest>,
}

impl ServiceStartGuard {
    /// The stop request, to wait on before the service is serving as well.
    pub fn stop_request(&self) -> ServiceStopRequest {
        ServiceStopRequest {
            request: Arc::clone(&self.request),
        }
    }
}

impl Drop for ServiceStartGuard {
    fn drop(&mut self) {
        self.request.end_service();
    }
}

/// Records that a service begins to start in this process, and answers `None` when
/// one already has: a process runs one service, and a second start must not take
/// the first's guard, whose drop would clear the state the running service still
/// needs. From here a stop asked for in this process is kept until the service
/// waits on it, so one that arrives while the service is still claiming its
/// socket and mounting is not lost. Clears any stop asked for an earlier service,
/// so that a service started after one has stopped is not stopped on arrival.
pub fn begin_service_start() -> Option<ServiceStartGuard> {
    let request = Arc::clone(stop_request());
    // Built only on success: a guard made for a refused start would clear the state
    // of the service that holds it when dropped.
    request.begin_start().then(|| ServiceStartGuard { request })
}

/// Records that this process runs the service, which is what makes a command here act on it
/// rather than reach for the socket this process owns. Left until the socket is claimed, so
/// that a process whose claim is refused is not taken for the service.
pub fn register_service_process(guard: &ServiceStartGuard) {
    guard.request.set_running();
}

/// Whether the service runs in this process, from the moment it has claimed its socket, before
/// the socket accepts anything, until it ends. A command in this process acts on that service
/// here rather than reach for the socket it owns.
#[lore_macro::test_pub]
pub(crate) fn service_runs_in_this_process() -> bool {
    STOP_REQUEST
        .get()
        .is_some_and(|request| request.is_running())
}

/// The service a call that acts on the running service reaches.
pub(crate) enum Reached {
    /// The service that runs in this process.
    Here,
    /// The service of another process, which listens on the socket.
    Connected(UdsStream),
    /// No service.
    Nothing,
}

/// Connects to the running service, as [`connect_to_running_service`] does, then reads again
/// whether the service runs in this process. A service start in this process records that it runs
/// here once it claims the socket, before it listens, so a connect made or refused meanwhile finds
/// the record. A call relayed to this process's service would wait indefinitely on a reply that
/// needs the blocking thread its wait holds.
pub(crate) async fn reach_running_service() -> Result<Reached, ServiceProcessError> {
    let connection = connect_to_running_service().await?;
    if service_runs_in_this_process() {
        return Ok(Reached::Here);
    }
    Ok(connection.map_or(Reached::Nothing, Reached::Connected))
}

/// Asks the service running in this process to stop, and reports whether there
/// was one to ask. This is the one path to a stop for both `stop` and `quit`.
#[lore_macro::test_pub]
pub(crate) fn request_service_stop() -> bool {
    STOP_REQUEST
        .get()
        .is_some_and(|request| request.request_stop())
}
