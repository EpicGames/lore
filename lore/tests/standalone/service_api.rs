// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The service API as an embedder calls it, rather than as the client does.
//!
//! `scripts/test/test_service.py` drives the same behaviours through `lore
//! service ...`, so it covers the CLI's wrapper and not the crate entry points a
//! program linking `liblore` uses. These are those entry points.
//!
//! What is here is the settings, the decision they feed, a stop with nothing to
//! stop, and the error a relayed call fails with when no service can be reached.
//! It also runs the service in this process with `service::run` and ends it with
//! `service::quit`, which only a Rust embedder can do. Starting the service
//! from its executable, and stopping it from the CLI, stay with the smoke
//! suite. One test relays calls to a service that runs in a child of this binary, and one runs
//! the service under the least thread limit.
//!
//! Each test runs in a process of its own (`own_process!`), with its own `LORE_GLOBAL_PATH`,
//! socket, process-wide decision and, where it sets one, thread limit, which sizes the runtime
//! once for the process. Each sets the settings it depends on rather than inheriting them.
#![allow(clippy::disallowed_methods)]

use crate::test_util;

mod tests {
    use std::sync::Arc;
    use std::sync::LazyLock;
    use std::sync::Mutex;
    use std::sync::mpsc;
    use std::time::Duration;
    use std::time::Instant;

    use lore::interface::LoreArray;
    use lore::interface::LoreEvent;
    use lore::interface::LoreEventCallback;
    use lore::interface::LoreString;
    use lore::remote::message::Answer;
    use lore::remote::message::FrameKind;
    use lore::remote::message::Header;
    use lore::remote::message::Schemas;
    use lore::remote::message::blocking_read_answer;
    use lore::remote::message::blocking_read_stop_result;
    use lore::remote::message::write_payload;
    use lore::remote::message::write_stop;
    use lore::revision::LoreRevisionCherryPickArgs;
    use lore::service::LoreServiceQuitArgs;
    use lore::service::LoreServiceRunArgs;
    use lore::service::LoreServiceSetExecutableArgs;
    use lore::service::LoreServiceSetUseAutomaticallyArgs;
    use lore::service::LoreServiceStartArgs;
    use lore::service::LoreServiceStatusArgs;
    use lore::service::LoreServiceStopArgs;
    use lore::shared_store::LoreSharedStoreListArgs;
    use lore_base::error::Cancelled;
    use lore_base::error::ServiceUnavailable;
    use lore_error_set::FfiError;
    use lore_revision::interface::LoreEventCallbackConfig;
    use lore_revision::interface::LoreGlobalArgs;
    use rand::distr::Alphanumeric;
    use rand::distr::SampleString;
    use serial_test::serial;

    use super::test_util::Classifier;
    use super::test_util::Delivered;
    use super::test_util::Replier;
    use super::test_util::TempDir;
    use super::test_util::failed_with;

    /// Names the executable a service is started from. It takes precedence over the global config's
    /// `[service] executable`.
    const EXECUTABLE_VAR: &str = "LORE_SERVICE_EXECUTABLE";

    /// Bound on reporting a service that exited instead of listening. Above the
    /// two-second grace `connect_or_spawn_service` allows once the process it
    /// started has gone, and well under the ten-second start timeout, so a wait
    /// that ran to that timeout instead fails this.
    const REPORTED_WITHIN: Duration = Duration::from_secs(6);

    /// A socket of this process's own, so that a `stop` here cannot end a service
    /// a developer has running.
    ///
    /// `stop` connects to whatever is listening whether or not calls relay, so
    /// turning relaying off is no protection from it: on the default per-user
    /// socket, a `stop` from a test would stop a developer's service and report
    /// success. `.cargo/config.toml` moves everything cargo runs off that socket
    /// already. This name is unique to the test process and its children. Two test
    /// processes that run at once do not stop each other's service.
    ///
    /// Nothing is left behind to clean up: the tests that run a service end it
    /// before they finish, and a name no service ever bound has no socket to
    /// remove.
    static SOCKET_NAME: LazyLock<String> = LazyLock::new(|| {
        let name = format!(
            "lore_service-api-test-{}",
            Alphanumeric.sample_string(&mut rand::rng(), 12)
        );
        // Safety: runs once, before the calling test makes any call. That test runs alone in its
        // process (`own_process!`).
        unsafe { std::env::set_var(lore::remote::LORE_SERVICE_SOCKET_VAR, &name) };
        name
    });

    /// Sets this process's socket name and returns it. [`machine_settings`] calls it before reading
    /// the name back.
    fn use_a_socket_of_our_own() -> &'static str {
        SOCKET_NAME.as_str()
    }

    /// Where the tests make their global data directories and the targets they move the external
    /// root to: one volume, in a directory this process trusts as local and as the user's own
    /// ([`lore_io::test_util::trust_scratch`]), as a move by rename needs.
    static SCRATCH: LazyLock<std::path::PathBuf> = LazyLock::new(|| {
        lore_io::test_util::verified_scratch_base(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")))
    });

    /// Asks the service running in this process to stop as it drops, and waits up to 15 s for it
    /// to end, so that a test that fails leaves none running for the next.
    struct StopsTheService;

    impl Drop for StopsTheService {
        fn drop(&mut self) {
            lore::remote::service_process::request_service_stop();
            let deadline = Instant::now() + Duration::from_secs(15);
            while lore::remote::service_process::service_runs_in_this_process()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            if lore::remote::service_process::service_runs_in_this_process() {
                eprintln!("the service in this process still runs 15 s after it was asked to stop");
            }
        }
    }

    /// Waits up to 30 s for `pause` to stop a pass, failing the test where `task`, which is to
    /// reach it, ends first.
    async fn until_reached<T>(
        pause: &lore_revision::test_util::ArmedPause,
        task: &mut tokio::task::JoinHandle<T>,
        what: &str,
    ) {
        tokio::select! {
            () = pause.reached() => {}
            _ = task => panic!("the task ended before it reached {what}"),
            () = tokio::time::sleep(Duration::from_secs(30)) => {
                panic!("the task didn't reach {what} within 30 s")
            }
        }
    }

    /// Points this process at a global config and a socket of its own, so the
    /// settings under test are the ones written here and not the machine's, and no
    /// call here can reach the machine's service.
    fn machine_settings(prefix: &str) -> TempDir {
        let ours = use_a_socket_of_our_own();
        let directory = TempDir::new_in(&SCRATCH, prefix);
        // Safety: the calling test runs alone in its process (`own_process!`), and the runtime is
        // not reading the environment concurrently.
        unsafe {
            std::env::set_var("LORE_GLOBAL_PATH", directory.path());
            // The two per-call overrides, cleared so that only the config decides.
            // `.cargo/config.toml` sets the first for everything cargo runs.
            std::env::remove_var("LORE_USE_SERVICE");
            std::env::remove_var(EXECUTABLE_VAR);
        }

        // Asserted before any call. A name that did not take effect leaves this
        // process on the machine's socket, where a `stop` would end the machine's
        // service.
        assert_eq!(
            lore::remote::service_socket_name(),
            ours,
            "this test process must act on a socket of its own"
        );
        directory
    }

    fn no_callback() -> lore_revision::interface::LoreEventCallbackConfig {
        lore_revision::interface::LoreEventCallbackConfig {
            user_context: 0,
            func: None,
        }
    }

    fn globals() -> LoreGlobalArgs {
        LoreGlobalArgs::default()
    }

    async fn set_executable(executable: &str) -> i32 {
        lore::service::set_executable(
            globals(),
            LoreServiceSetExecutableArgs {
                executable: LoreString::from(executable),
            },
            lore_revision::event::convert_event_callback(no_callback()),
        )
        .await
    }

    async fn set_use_automatically(enabled: bool) -> i32 {
        lore::service::set_use_automatically(
            globals(),
            LoreServiceSetUseAutomaticallyArgs {
                enabled: u8::from(enabled),
            },
            lore_revision::event::convert_event_callback(no_callback()),
        )
        .await
    }

    async fn stop() -> i32 {
        lore::service::stop(
            globals(),
            LoreServiceStopArgs {},
            lore_revision::event::convert_event_callback(no_callback()),
        )
        .await
    }

    async fn quit() -> i32 {
        lore::service::quit(
            globals(),
            LoreServiceQuitArgs {},
            lore_revision::event::convert_event_callback(no_callback()),
        )
        .await
    }

    /// Runs the service in this process on a task of its own, as an embedder
    /// would, and waits until it accepts connections.
    async fn run_service_here() -> tokio::task::JoinHandle<i32> {
        let service = tokio::spawn(lore::service::test_util::run(
            globals(),
            LoreServiceRunArgs {},
            lore_revision::event::convert_event_callback(no_callback()),
        ));
        until_listening().await;
        service
    }

    /// Waits up to 15 s for this process's socket to accept a connection, failing the test where it
    /// doesn't.
    ///
    /// Connects from the calling thread rather than through the core runtime's blocking pool. The
    /// service's connections hold threads of that pool, and a wait that needs one more can't see
    /// the service while other work holds it.
    async fn until_listening() {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !socket_is_accepting() {
            assert!(
                Instant::now() < deadline,
                "the service must begin listening within 15 s"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits up to 15 s for the service task `service` to end, failing the test where it doesn't,
    /// and answers its status.
    async fn service_ended(service: tokio::task::JoinHandle<i32>) -> i32 {
        tokio::time::timeout(Duration::from_secs(15), service)
            .await
            .expect("the service must end within 15 s of being asked to")
            .expect("the service task must not panic")
    }

    /// Waits up to 15 s for `child` to exit, and answers how it exited. Kills it and fails the test
    /// where it hasn't exited by then.
    fn child_exit(child: &mut std::process::Child) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().expect("the child can be waited on") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the child must exit within 15 s");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Runs `call` on the runtime for up to 30 s, failing the test where it hasn't finished by then.
    fn within_30_s<T>(call: impl Future<Output = T>) -> T {
        lore::runtime().block_on(async {
            tokio::time::timeout(Duration::from_secs(30), call)
                .await
                .expect("the call must finish within 30 s")
        })
    }

    /// Whether anything accepts connections on this process's socket.
    fn socket_is_accepting() -> bool {
        lore::remote::network::UdsStream::connect(lore::remote::service_socket_name()).is_ok()
    }

    async fn start(callback: LoreEventCallback) -> i32 {
        lore::service::start(globals(), LoreServiceStartArgs {}, callback).await
    }

    async fn status(callback: LoreEventCallback) -> i32 {
        lore::service::status(globals(), LoreServiceStatusArgs {}, callback).await
    }

    /// The code a caller branches on when a call did not run because no service
    /// could be reached or started.
    fn unavailable_code() -> i32 {
        ServiceUnavailable {
            reason: String::new(),
        }
        .ffi_code()
    }

    /// Collects the failure message a call reports on its `Complete` event, so a
    /// test can assert on what a reader is told and not only on the code they
    /// branch on.
    fn capturing() -> (Arc<Mutex<Vec<String>>>, LoreEventCallback) {
        let collected: Arc<Mutex<Vec<String>>> = Arc::default();
        let recorder = Arc::clone(&collected);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::Complete(data) = event
                && !data.error.message.is_empty()
            {
                recorder
                    .lock()
                    .expect("the collector lock is not poisoned")
                    .push(data.error.message.to_string());
            }
        }));
        (collected, callback)
    }

    /// Where [`record`] sends what it records, and the [`Classifier`] it gives each event to.
    struct Recording {
        sender: mpsc::Sender<Delivered>,
        classifier: Classifier,
    }

    /// The [`Recording`] that [`record`] uses. `record` does nothing while it is `None`.
    /// [`recording`] sets it. Every test that records through [`delivered`] or
    /// [`delivered_asynchronously`] holds the `#[serial]` lock, so no two tests record at once.
    static RECORDED: Mutex<Option<Recording>> = Mutex::new(None);

    /// Records every `Complete` and `End`, and every event after the first `End`.
    unsafe extern "C" fn record(event: &LoreEvent, _user_context: u64) {
        let mut recorded = RECORDED.lock().expect("the recording lock is not poisoned");
        let Some(recording) = recorded.as_mut() else {
            return;
        };
        let Some(delivered) = recording.classifier.classify(event) else {
            return;
        };
        let _ = recording.sender.send(delivered);
    }

    /// Runs `call` with [`record`] as its C callback, and returns the receiver of what the
    /// callback receives.
    fn recording(call: impl FnOnce(LoreEventCallbackConfig)) -> mpsc::Receiver<Delivered> {
        let (sender, receiver) = mpsc::channel();
        *RECORDED.lock().expect("the recording lock is not poisoned") = Some(Recording {
            sender,
            classifier: Classifier::default(),
        });
        call(LoreEventCallbackConfig {
            user_context: 0,
            func: Some(record),
        });
        receiver
    }

    /// Runs `call` with [`record`] as its C callback, and returns what `record` recorded. `call`
    /// must return only after its callback has received its last event.
    fn delivered(call: impl FnOnce(LoreEventCallbackConfig)) -> Vec<Delivered> {
        recording(call).try_iter().collect()
    }

    /// The signature of an asynchronous C API entry point, such as `lore_revision_info_async`.
    type AsyncEntryPoint<Args> = extern "C" fn(&LoreGlobalArgs, &Args, LoreEventCallbackConfig);

    /// Runs the call of `args` twice with [`record`] as its C callback, and returns what `record`
    /// recorded the second time. Panics where the two runs differ up to the first `End`.
    ///
    /// The first run calls `entry` and records up to the first `End`. `entry` must pass
    /// `dispatch_command` to `run_asynchronously`. `run_asynchronously` drops the handle of the
    /// task it starts, and nothing signals the end of that task. The second run passes
    /// `dispatch_command`, in its boxed form `dispatch_command_boxed`, to `run_asynchronously`
    /// itself.
    ///
    /// The second run waits up to 30 seconds for the future that `dispatch_command_boxed` returns
    /// to resolve, and panics if it does not resolve by then. It returns what `record` has recorded
    /// when the wait ends. The future of a call that holds no `KeepOpen` resolves only after the
    /// callback has received `End`. The future of a call that holds one, such as a notification
    /// subscription, can resolve before `End`.
    fn delivered_asynchronously<Args>(
        entry: AsyncEntryPoint<Args>,
        globals: &LoreGlobalArgs,
        args: &Args,
    ) -> Vec<Delivered>
    where
        Args: lore_base::text::ValidateText + Clone + Into<lore::remote::command::LoreCommand>,
    {
        let through_entry = delivered_up_to_end(|callback| entry(globals, args, callback));
        let (ended, task_ended) = mpsc::channel();
        let receiver = recording(|callback| {
            lore::call_delegation::run_asynchronously(
                globals,
                args,
                callback,
                move |globals, command, callback| {
                    let call = lore::call_delegation::test_util::dispatch_command_boxed(
                        globals, command, callback,
                    );
                    async move {
                        let status = call.await;
                        let _ = ended.send(());
                        status
                    }
                },
            );
        });
        task_ended
            .recv_timeout(Duration::from_secs(30))
            .expect("the call's task ends");
        let delivered: Vec<Delivered> = receiver.try_iter().collect();
        let up_to_end = delivered
            .iter()
            .position(|event| *event == Delivered::End)
            .map_or(delivered.len(), |end| end + 1);
        assert_eq!(
            through_entry.as_slice(),
            &delivered[..up_to_end],
            "the entry point delivers what its call delivers, up to the first End"
        );
        delivered
    }

    /// Runs `call` with [`record`] as its C callback, and returns what `record` recorded up to and
    /// including the first `End`. Waits up to 30 seconds for each event, and panics if none arrives
    /// in that time.
    fn delivered_up_to_end(call: impl FnOnce(LoreEventCallbackConfig)) -> Vec<Delivered> {
        let receiver = recording(call);
        let mut received = Vec::new();
        while received.last() != Some(&Delivered::End) {
            received.push(
                receiver
                    .recv_timeout(Duration::from_secs(30))
                    .expect("every call ends with an End event"),
            );
        }
        received
    }

    /// A call that returns what its callback received.
    type Delivering<'a> = Box<dyn FnOnce() -> Vec<Delivered> + 'a>;

    /// Set in the child of this binary that runs the service.
    const RUN_THE_SERVICE_VAR: &str = "LORE_TEST_RUN_THE_SERVICE";

    /// A child of this binary that runs the service.
    ///
    /// Dropping it kills the child if the child still runs. A failed test then leaves no service
    /// running.
    struct ServiceInAChild(std::process::Child);

    impl Drop for ServiceInAChild {
        fn drop(&mut self) {
            if let Ok(None) = self.0.try_wait() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    /// Runs the service in a child of this binary, on this process's socket and global
    /// directory, and waits until it accepts connections.
    ///
    /// A call relayed to a service in this process waits on blocking threads that the service also
    /// needs, and this process has too few for both.
    fn run_the_service_in_a_child() -> ServiceInAChild {
        let service = ServiceInAChild(child(
            "a_relayed_call_delivers_one_end",
            &[
                (RUN_THE_SERVICE_VAR, "1".as_ref()),
                ("LORE_USE_SERVICE", "0".as_ref()),
            ],
        ));
        assert!(
            lore::runtime()
                .block_on(lore::remote::service_process::wait_until_a_service_is_listening())
                .expect("waiting for the service must not fail"),
            "the service must begin listening"
        );
        service
    }

    /// Runs the service on the socket and in the global directory this process inherited, until the
    /// service is stopped.
    fn run_the_service() {
        let status = lore::runtime().block_on(lore::service::test_util::run(
            globals(),
            LoreServiceRunArgs {},
            lore_revision::event::convert_event_callback(no_callback()),
        ));
        assert_eq!(status, 0, "the service ends without a failure");
    }

    /// A call relayed to a service in another process delivers one `Complete` with the call's
    /// outcome, then one `End`. The test makes a synchronous and an asynchronous call that succeed,
    /// and a synchronous and an asynchronous call that fail in the service. In the child that
    /// [`RUN_THE_SERVICE_VAR`] marks, the test runs the service instead.
    #[test]
    #[serial]
    fn a_relayed_call_delivers_one_end() {
        lore_base::own_process!();
        if std::env::var_os(RUN_THE_SERVICE_VAR).is_some() {
            run_the_service();
            return;
        }
        let settings = relaying_to_no_service("service-api-relayed-one-end-");
        assert!(lore::will_use_service(), "relaying is on");
        let mut service = run_the_service_in_a_child();
        let outside_any_repository = LoreGlobalArgs {
            repository_path: settings.path().into(),
            offline: 1,
            ..LoreGlobalArgs::default()
        };
        let info = lore::revision::LoreRevisionInfoArgs::default();
        let listing = LoreSharedStoreListArgs::default();
        let succeeded = [
            Delivered::Complete {
                status: 0,
                error_code: 0,
                has_message: false,
                has_trace: false,
            },
            Delivered::End,
        ];
        let not_found = failed_with(
            lore_base::error::RepositoryNotFound {
                repository: String::new(),
            }
            .ffi_code(),
        );

        let calls: [(&str, Delivering<'_>, &[Delivered]); 4] = [
            (
                "a synchronous call that succeeds",
                Box::new(|| {
                    delivered(|callback| {
                        assert_eq!(
                            lore::interface::lore_shared_store_list(&globals(), &listing, callback),
                            0
                        );
                    })
                }),
                &succeeded,
            ),
            (
                "an asynchronous call that succeeds",
                Box::new(|| {
                    delivered_asynchronously(
                        lore::interface::lore_shared_store_list_async,
                        &globals(),
                        &listing,
                    )
                }),
                &succeeded,
            ),
            (
                "a synchronous call that fails",
                Box::new(|| {
                    delivered(|callback| {
                        assert_ne!(
                            lore::interface::lore_revision_info(
                                &outside_any_repository,
                                &info,
                                callback
                            ),
                            0
                        );
                    })
                }),
                &not_found,
            ),
            (
                "an asynchronous call that fails",
                Box::new(|| {
                    delivered_asynchronously(
                        lore::interface::lore_revision_info_async,
                        &outside_any_repository,
                        &info,
                    )
                }),
                &not_found,
            ),
        ];
        for (path, call, expected) in calls {
            assert_eq!(call(), expected, "{path}");
        }

        assert_eq!(within_30_s(stop()), 0);
        assert!(
            child_exit(&mut service.0).success(),
            "the service ends without a failure"
        );
    }

    /// Turns relaying on and names an executable that does not exist, so no
    /// relayed call starts a service.
    fn relaying_to_no_service(prefix: &str) -> TempDir {
        let settings = machine_settings(prefix);
        let missing = settings.path().join("no-such-lore");
        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(set_executable(&missing.to_string_lossy()).await, 0);
        });
        settings
    }

    /// An executable that exits at once rather than listening, which is what a
    /// path that is not a Lore binary does.
    ///
    /// Started as `<executable> service run`, so it has to be one program that
    /// exits when handed those two arguments. `where.exe` searches for them,
    /// finds nothing, and exits.
    fn exits_immediately() -> &'static str {
        if cfg!(windows) {
            "where.exe"
        } else {
            "/usr/bin/true"
        }
    }

    /// A stop asks for no service to be running. With none running that is
    /// already so, which is a success and not a failure to find one.
    #[test]
    #[serial]
    fn stopping_when_no_service_runs_succeeds() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-stop-none-");

        assert_eq!(
            within_30_s(stop()),
            0,
            "a stop with no service running asks for a state that already holds"
        );
    }

    /// A quit reaches only a service running in this process. With none there it
    /// is a no-op that succeeds, and must not go looking for one elsewhere.
    #[test]
    #[serial]
    fn quitting_when_no_service_runs_in_this_process_succeeds() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-quit-none-");

        assert_eq!(
            lore::runtime().block_on(quit()),
            0,
            "a quit with no service in this process has nothing to do"
        );
    }

    /// A quit ends a service running in this process: `run` returns success,
    /// and the socket stops accepting.
    #[test]
    #[serial]
    fn quitting_ends_a_service_running_in_this_process() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-quit-running-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            assert!(socket_is_accepting());

            assert_eq!(quit().await, 0);
            let status = service_ended(service).await;
            assert_eq!(status, 0, "a service that is quit ends successfully");

            assert!(
                !socket_is_accepting(),
                "a service that has ended must not still hold its socket"
            );
        });
    }

    /// A service can be run again in the same process after one has been quit,
    /// and the earlier quit does not stop the later service on arrival.
    #[test]
    #[serial]
    fn a_service_can_run_again_after_being_quit() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-quit-restart-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            for round in 0..2 {
                let service = run_service_here().await;

                // Still serving shortly after it began listening, which a stop
                // left over from the previous round would not allow.
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert!(
                    !service.is_finished(),
                    "round {round} must still be serving"
                );
                assert!(socket_is_accepting());

                assert_eq!(quit().await, 0);
                let status = service_ended(service).await;
                assert_eq!(status, 0);
            }
        });
    }

    /// A quit that arrives after `run` has begun but before the service is
    /// serving, as a signal can, is kept and ends the service rather than being
    /// lost.
    #[test]
    #[serial]
    fn a_quit_while_the_service_is_starting_is_not_lost() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-quit-starting-");

        lore::runtime().block_on(async {
            let service = lore::service::test_util::run(
                globals(),
                LoreServiceRunArgs {},
                lore_revision::event::convert_event_callback(no_callback()),
            );
            tokio::pin!(service);

            // Polled once, which takes it as far as its first wait: begun, and
            // not yet listening.
            assert!(
                tokio::time::timeout(Duration::ZERO, &mut service)
                    .await
                    .is_err(),
                "the service must still be starting after one poll"
            );
            assert_eq!(quit().await, 0);

            let status = tokio::time::timeout(Duration::from_secs(15), service)
                .await
                .expect("a quit during start must still end the service");
            assert_eq!(status, 0);
            assert!(!socket_is_accepting());
        });
    }

    /// A second `run` in a process that already runs a service fails without
    /// disturbing the first: a later quit still reaches and ends it.
    #[test]
    #[serial]
    fn a_concurrent_run_fails_and_leaves_the_service_quittable() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-run-concurrent-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            // The socket accepts a moment before the service is recorded as running.
            let deadline = Instant::now() + Duration::from_secs(15);
            while !lore::remote::service_process::service_runs_in_this_process() {
                assert!(Instant::now() < deadline, "the service must be recorded");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let second = lore::service::test_util::run(
                globals(),
                LoreServiceRunArgs {},
                lore_revision::event::convert_event_callback(no_callback()),
            )
            .await;
            assert_ne!(second, 0, "a second service in one process must be refused");

            assert!(
                lore::remote::service_process::service_runs_in_this_process(),
                "the refused run must not clear the running service's state"
            );
            assert_eq!(quit().await, 0);
            let status = service_ended(service).await;
            assert_eq!(status, 0);
            assert!(!socket_is_accepting());
        });
    }

    /// Dropping the `run` future before it finishes does not leave an
    /// unreachable service holding the socket.
    #[test]
    #[serial]
    fn dropping_run_releases_the_socket() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-run-dropped-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            assert!(socket_is_accepting());

            service.abort();
            let _ = tokio::time::timeout(Duration::from_secs(15), service)
                .await
                .expect("an aborted service task must end within 15 s");

            let deadline = Instant::now() + Duration::from_secs(15);
            while socket_is_accepting() {
                assert!(
                    Instant::now() < deadline,
                    "an abandoned service must stop accepting connections"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
    }

    /// Running the service leaves the process's working directory as it was,
    /// since an embedder's is not the service's to change.
    #[test]
    #[serial]
    fn running_the_service_leaves_the_working_directory_alone() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-run-cwd-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let before = std::env::current_dir().expect("a working directory");
            let service = run_service_here().await;
            assert_eq!(
                std::env::current_dir().expect("a working directory"),
                before
            );

            assert_eq!(quit().await, 0);
            service_ended(service).await;
        });
    }

    /// A quit with the service already gone is the state it asks for, so it
    /// succeeds again rather than reaching for a service that has ended.
    #[test]
    #[serial]
    fn quitting_twice_succeeds() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-quit-twice-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            assert_eq!(quit().await, 0);
            assert_eq!(quit().await, 0);
            let status = service_ended(service).await;
            assert_eq!(status, 0);

            assert_eq!(quit().await, 0, "a quit after the service ended is a no-op");
        });
    }

    /// What `read` reads of the service's answer to `opening`, written on a
    /// connection of its own to this process's socket, whether the write fails or not.
    async fn exchange<Answer: Send + 'static>(
        opening: Vec<u8>,
        read: fn(&mut lore::remote::network::UdsStream) -> Answer,
    ) -> Answer {
        exchange_writing(opening, read).await.1
    }

    /// Whether `opening` wrote in full on a connection of its own to this process's
    /// socket, and what `read` then reads of the service's answer.
    ///
    /// Runs on a thread of its own rather than on the runtime's blocking pool:
    /// the pool is small, and the service reads the opening on a thread of it.
    async fn exchange_writing<Answer: Send + 'static>(
        opening: Vec<u8>,
        read: fn(&mut lore::remote::network::UdsStream) -> Answer,
    ) -> (std::io::Result<()>, Answer) {
        let (written, answer, _connection) = exchange_keeping_open(opening, read).await;
        (written, answer)
    }

    /// What [`exchange_writing`] answers, with the connection, which stays open until the caller
    /// drops it. Fails the test where the service hasn't answered within 15 seconds.
    async fn exchange_keeping_open<Answer: Send + 'static>(
        opening: Vec<u8>,
        read: fn(&mut lore::remote::network::UdsStream) -> Answer,
    ) -> (
        std::io::Result<()>,
        Answer,
        lore::remote::network::UdsStream,
    ) {
        let (answered, answer) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let mut connection =
                lore::remote::network::UdsStream::connect(lore::remote::service_socket_name())
                    .expect("the service must accept a connection");
            let written = std::io::Write::write_all(connection.writer(), &opening);
            let answer = read(&mut connection);
            let _ = answered.send((written, answer, connection));
        });
        tokio::time::timeout(Duration::from_secs(15), answer)
            .await
            .expect("the service must answer within 15 seconds")
            .expect("the exchange must not panic")
    }

    /// Stops `service`, a service running in this process, with the stop request any client
    /// writes over its socket, and checks that the service answers it with a status of 0 and no
    /// message, and then ends with a status of 0.
    async fn stop_over_ipc(service: tokio::task::JoinHandle<i32>) {
        let mut stop = Vec::new();
        write_stop(&mut stop, false).expect("the stop must write");
        let (status, message) = exchange(stop, |connection| {
            blocking_read_stop_result(connection.reader())
                .expect("the service must answer the stop")
                .expect("the service must not close the connection unanswered")
        })
        .await;
        assert_eq!((status, message.as_str()), (0, ""));
        assert_eq!(service_ended(service).await, 0);
    }

    fn hello_of(schemas: [u64; 2]) -> Vec<u8> {
        let mut hello = vec![3];
        hello.extend_from_slice(&Header::new(16, FrameKind::Hello).to_bytes());
        hello.extend_from_slice(&schemas[0].to_le_bytes());
        hello.extend_from_slice(&schemas[1].to_le_bytes());
        hello
    }

    fn read_answer(connection: &mut lore::remote::network::UdsStream) -> Answer {
        blocking_read_answer(connection.reader()).expect("the service must answer")
    }

    /// A service answers the hello of a client of its own build with its schemas,
    /// and refuses one whose schemas differ in either direction, or whose
    /// protocol is another, before it reads a call. It goes on serving after a
    /// refusal.
    #[test]
    #[serial]
    fn a_service_refuses_a_client_of_another_build() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-handshake-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            let ours = Schemas::THIS_BUILD;

            assert_eq!(
                exchange(hello_of([ours.to_server, ours.to_client]), read_answer).await,
                Answer::Hello(ours)
            );
            // A call larger than the socket buffers hold follows the hello. The service reads it
            // to the end before it closes the connection: a socket closed with data unread
            // resets the connection on Windows, which can discard the refusal unread.
            let mut refused_call = hello_of([ours.to_server ^ 1, ours.to_client]);
            write_payload(&mut refused_call, &vec![0; 8 << 20]).expect("the call must write");
            let (written, answer) = exchange_writing(refused_call, read_answer).await;
            written.expect("the service must read the call it refused to the end");
            assert!(matches!(answer, Answer::Refusal(_)));
            for schemas in [
                [ours.to_server ^ 1, ours.to_client],
                [ours.to_server, ours.to_client ^ 1],
            ] {
                assert!(
                    matches!(
                        exchange(hello_of(schemas), read_answer).await,
                        Answer::Refusal(_)
                    ),
                    "schemas {schemas:x?} must be refused"
                );
            }
            // The first bytes of a call of protocol version 2.
            let mut older = hello_of([ours.to_server, ours.to_client]);
            older[0] = 1;
            assert!(matches!(
                exchange(older, read_answer).await,
                Answer::Refusal(_)
            ));

            // A refused client that stays open without closing must not hold a core blocking
            // worker and stall other clients behind its drain window.
            let (written, answer, silent_refused) =
                exchange_keeping_open(hello_of([ours.to_server ^ 1, ours.to_client]), read_answer)
                    .await;
            written.expect("the refused hello must write");
            assert!(matches!(answer, Answer::Refusal(_)));
            let began = Instant::now();
            assert_eq!(
                exchange(hello_of([ours.to_server, ours.to_client]), read_answer).await,
                Answer::Hello(ours)
            );
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "a silent refused client stalled another client for {:?}",
                began.elapsed()
            );
            drop(silent_refused);

            assert!(socket_is_accepting(), "a refusal must not end the service");
            assert_eq!(quit().await, 0);
            service_ended(service).await;
        });
    }

    /// A service stops on the stop request that any build of its protocol writes,
    /// whatever that build's schemas, and answers it with the stop's status.
    #[test]
    #[serial]
    fn a_service_stops_on_a_stop_request() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-stop-request-");

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            stop_over_ipc(service).await;
        });
    }

    /// A service sized as `lore service run` sizes it, under the least thread limit a process can
    /// set, answers a client's hello and its stop request. That limit leaves the core blocking pool
    /// a single thread, and the service reads each request and writes each answer on that pool, so
    /// the accept loop, which waits for connections as long as the service runs, must hold none of
    /// its threads.
    #[test]
    #[serial]
    fn a_service_under_the_least_thread_limit_answers_its_clients() {
        lore_base::own_process!();
        // Safety: the test runs alone in its process (`own_process!`), and no runtime exists yet
        // to read the environment.
        unsafe { std::env::set_var("LORE_MAX_THREADS", "1") };
        let _settings = machine_settings("service-api-least-threads-");
        assert!(
            lore::size_threads_for_service(),
            "the threads must be sized before any runtime is built"
        );
        assert_eq!(
            lore_base::runtime::core_blocking_threads(lore_base::runtime::thread_counts()),
            1,
            "the limit must leave the core blocking pool a single thread"
        );

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            let ours = Schemas::THIS_BUILD;
            assert_eq!(
                exchange(hello_of([ours.to_server, ours.to_client]), read_answer).await,
                Answer::Hello(ours)
            );
            stop_over_ipc(service).await;
        });
    }

    /// The `use_automatically` setting alone turns relaying on. An executable is
    /// only needed to start a service when none is running; a running service can
    /// be used without one configured.
    #[test]
    #[serial]
    fn use_automatically_alone_turns_relaying_on() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-use-automatically-");

        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert!(
                lore::will_use_service(),
                "the setting alone must relay: a running service can be used \
                 without an executable configured"
            );
        });
    }

    /// The executable alone asks for nothing. Naming one says which build would
    /// serve the machine, not that anything should be relayed to it.
    #[test]
    #[serial]
    fn the_executable_alone_does_not_turn_relaying_on() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-executable-alone-");

        lore::runtime().block_on(async {
            assert_eq!(set_executable("/opt/lore/1.9/bin/lore").await, 0);
            assert!(!lore::will_use_service());
        });
    }

    /// Clearing the executable does not turn relaying off. An executable is only
    /// needed to start a service; relaying stays on so that a running service can
    /// still be used.
    #[test]
    #[serial]
    fn clearing_the_executable_does_not_turn_relaying_off() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-clear-executable-");

        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(set_executable("/opt/lore/1.9/bin/lore").await, 0);
            assert!(lore::will_use_service(), "relaying is on");

            assert_eq!(set_executable("").await, 0);
            assert!(
                lore::will_use_service(),
                "clearing the executable must not turn relaying off: a running \
                 service can still be used without an executable configured"
            );
        });
    }

    /// `lore_link_list_staged` decides at the entry whether to relay, so with
    /// relaying on it goes to the service, which holds the repository, rather
    /// than opening the repository here.
    ///
    /// No service can be reached, and the directory named holds no repository, so
    /// a call that ran here would fail differently.
    #[test]
    #[serial]
    fn the_link_list_staged_entry_point_relays_to_the_service() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-link-list-staged-");
        let missing = settings.path().join("no-such-lore");
        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(set_executable(&missing.to_string_lossy()).await, 0);
        });

        let globals = LoreGlobalArgs {
            repository_path: settings.path().display().to_string().into(),
            ..LoreGlobalArgs::default()
        };

        assert_eq!(
            lore::interface::lore_link_list_staged(
                &globals,
                &lore::link::LoreLinkListStagedArgs {},
                no_callback()
            ),
            unavailable_code(),
            "the entry point must relay the call rather than run it here"
        );
    }

    /// Turning the setting off turns relaying off within the process, for the
    /// same reason.
    #[test]
    #[serial]
    fn turning_the_setting_off_turns_relaying_off_within_the_process() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-setting-off-");

        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(set_executable("/opt/lore/1.9/bin/lore").await, 0);
            assert!(lore::will_use_service());

            assert_eq!(set_use_automatically(false).await, 0);
            assert!(!lore::will_use_service());
        });
    }

    /// `lore_shared_store_list` decides at the entry whether to relay, so with
    /// relaying on it goes to the service rather than reading the registry here.
    ///
    /// No service can be reached, and the registry here is empty, so a call that
    /// ran here would succeed.
    #[test]
    #[serial]
    fn the_shared_store_list_entry_point_relays_to_the_service() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-shared-store-list-");
        let missing = settings.path().join("no-such-lore");
        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(set_executable(&missing.to_string_lossy()).await, 0);
        });

        assert_eq!(
            lore::interface::lore_shared_store_list(
                &globals(),
                &LoreSharedStoreListArgs::default(),
                no_callback()
            ),
            unavailable_code(),
            "the entry point must relay the call rather than run it here"
        );
    }

    /// A relayed call that reaches no service fails with the code that says so,
    /// distinctly from the failures of the work it would have done.
    ///
    /// An embedder deciding what to do about an unreachable service — report it,
    /// tell someone to start one — needs to tell that apart from the call having
    /// run and failed. The executable named here does not exist, so nothing can
    /// be started and nothing can be reached.
    #[test]
    #[serial]
    fn a_relayed_call_with_no_reachable_service_reports_that_distinctly() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-unavailable-");
        let missing = settings.path().join("no-such-lore");

        let status = lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(
                set_executable(&missing.to_string_lossy()).await,
                0,
                "naming an executable that does not exist is a valid setting; \
                 what it names is discovered when one is started"
            );
            assert!(lore::will_use_service());

            // Any verb the dispatch routes will do: what is asserted is where it
            // was sent, and it never arrives anywhere to be carried out.
            lore::revision::info(
                globals(),
                lore::revision::LoreRevisionInfoArgs::default(),
                lore_revision::event::convert_event_callback(no_callback()),
            )
            .await
        });

        assert_eq!(
            status,
            unavailable_code(),
            "an unreachable service must report as one, not as the call having \
             run and failed"
        );
    }

    /// `lore_revision_cherry_pick` decides at the entry whether to relay, so with
    /// relaying on it goes to the service rather than cherry-picking here.
    ///
    /// No service can be reached, and the directory named holds no repository, so
    /// a call that ran here would fail differently.
    #[test]
    #[serial]
    fn the_cherry_pick_entry_point_relays_to_the_service() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-cherry-pick-");
        let missing = settings.path().join("no-such-lore");
        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(set_executable(&missing.to_string_lossy()).await, 0);
        });

        let globals = LoreGlobalArgs {
            repository_path: settings.path().display().to_string().into(),
            offline: 1,
            ..LoreGlobalArgs::default()
        };
        let args = LoreRevisionCherryPickArgs {
            revision: LoreString::from("main@1"),
            message: LoreString::default(),
            no_commit: 0,
            inherit_metadata: LoreArray::default(),
        };

        assert_eq!(
            lore::interface::lore_revision_cherry_pick(&globals, &args, no_callback()),
            unavailable_code(),
            "the entry point must relay the call rather than run it here"
        );
    }

    /// A service that exits instead of listening is reported once it has, rather
    /// than after the whole start timeout.
    ///
    /// The shortened wait is otherwise uncovered: a caller that named a path
    /// which is not a Lore binary would sit out the full timeout to be told only
    /// that nothing started listening.
    #[test]
    #[serial]
    fn a_service_that_exits_instead_of_listening_is_reported_promptly() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-exits-");
        // Safety: the test runs alone in its process, and the runtime is not
        // reading the environment concurrently.
        unsafe { std::env::set_var(EXECUTABLE_VAR, exits_immediately()) };

        let (messages, callback) = capturing();
        let started = Instant::now();
        let status = within_30_s(start(callback));
        let elapsed = started.elapsed();
        let reported = messages
            .lock()
            .expect("the collector lock is not poisoned")
            .join("\n");

        assert_eq!(
            status,
            unavailable_code(),
            "an executable that exits instead of listening starts no service: {reported}"
        );
        assert!(
            elapsed < REPORTED_WITHIN,
            "an exit must be reported without waiting out the start timeout, took {elapsed:.1?}"
        );
        assert!(
            reported.contains("exited"),
            "the failure must separate a service that exited from one that never \
             answered: {reported}"
        );
    }

    /// The failure names the executable it could not start, which is what says
    /// whether the path a caller named is the problem.
    #[test]
    #[serial]
    fn a_service_that_cannot_be_started_names_the_executable() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-missing-");
        let missing = settings.path().join("no-such-lore");
        // Safety: as above.
        unsafe { std::env::set_var(EXECUTABLE_VAR, &missing) };

        let (messages, callback) = capturing();
        let status = within_30_s(start(callback));
        let reported = messages
            .lock()
            .expect("the collector lock is not poisoned")
            .join("\n");

        assert_eq!(
            status,
            unavailable_code(),
            "an executable that does not exist starts no service: {reported}"
        );
        assert!(
            reported.contains("no-such-lore"),
            "the failure must name the executable it could not start: {reported}"
        );
    }

    /// With no executable named, a program that has not said its own executable runs the
    /// service starts none, and the failure names where one can be set.
    #[test]
    #[serial]
    fn a_start_with_none_named_starts_nothing_in_a_program_that_does_not_serve() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-none-named-");
        // Safety: as above.
        unsafe { std::env::remove_var(EXECUTABLE_VAR) };

        let (messages, callback) = capturing();
        let status = within_30_s(start(callback));
        let reported = messages
            .lock()
            .expect("the collector lock is not poisoned")
            .join("\n");

        assert_eq!(
            status,
            unavailable_code(),
            "with none named, nothing is started: {reported}"
        );
        assert!(
            reported.contains("[service] executable"),
            "the failure must name where one can be set: {reported}"
        );
        assert!(!socket_is_accepting(), "no service answers on the socket");
    }

    /// A status with no service running succeeds with running=false, rather than
    /// failing with a connection error. This is the expected behavior when the
    /// service is not started.
    #[test]
    #[serial]
    fn status_without_service_returns_not_running() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-status-none-");

        let status_events: Arc<Mutex<Vec<lore_revision::event::LoreServiceStatusEventData>>> =
            Arc::default();
        let recorder = Arc::clone(&status_events);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::ServiceStatus(data) = event {
                recorder
                    .lock()
                    .expect("the collector lock is not poisoned")
                    .push(data.clone());
            }
        }));

        let exit_code = within_30_s(status(callback));

        assert_eq!(
            exit_code, 0,
            "status with no service running should succeed"
        );

        let events = status_events
            .lock()
            .expect("the collector lock is not poisoned");
        assert_eq!(events.len(), 1, "exactly one ServiceStatus event expected");
        assert_eq!(
            events[0].running, 0,
            "running should be 0 when service is not running"
        );
        assert!(
            events[0].binary_path.is_empty(),
            "binary_path should be empty when not running"
        );
        assert_eq!(
            events[0].uptime_ms, 0,
            "uptime_ms should be 0 when not running"
        );
        assert_eq!(
            events[0].connection_count, 0,
            "connection_count should be 0 when not running"
        );
        assert_eq!(
            events[0].swfs_mount_count, 0,
            "swfs_mount_count should be 0 when not running"
        );
    }

    /// A status of the service running in this process carries every field: it runs, it reads as
    /// embedded, since this program never said it serves from its own executable, it reports
    /// this process's ID and no mount, and the external root is the default location, which can
    /// be used, with no leftovers.
    #[test]
    #[serial]
    fn status_of_a_service_running_here_carries_every_field() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-status-running-");

        let status_events: Arc<Mutex<Vec<lore_revision::event::LoreServiceStatusEventData>>> =
            Arc::default();
        let recorder = Arc::clone(&status_events);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::ServiceStatus(data) = event {
                recorder
                    .lock()
                    .expect("the collector lock is not poisoned")
                    .push(data.clone());
            }
        }));

        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            // The socket answers before the service records that it runs here, and a status
            // asked in between is relayed to the socket instead.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !lore::remote::service_process::service_runs_in_this_process() {
                assert!(Instant::now() < deadline, "the service runs here");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(status(callback).await, 0, "the status succeeds");
            assert_eq!(quit().await, 0);
            service_ended(service).await;
        });

        let events = status_events
            .lock()
            .expect("the collector lock is not poisoned");
        assert_eq!(events.len(), 1, "exactly one ServiceStatus event expected");
        let event = &events[0];
        assert_eq!(event.running, 1);
        assert_eq!(event.embedded, 1, "the service runs inside this program");
        assert_eq!(event.process_id, std::process::id());
        assert!(event.mounted_paths.is_empty());
        assert!(event.mounted_global_data_directories.is_empty());
        assert_eq!(
            event.external_root.as_str(),
            settings
                .path()
                .join("data")
                .join("external")
                .display()
                .to_string()
        );
        assert_eq!(
            event.external_root_state,
            lore::interface::LoreExternalRootState::Available
        );
        assert_eq!(event.external_leftovers, 0);
    }

    /// Turns relaying on toward this process's socket, where a [`Replier`] answers every
    /// request with the move reply, and names an executable that doesn't exist, so no service is
    /// started.
    fn relaying_to_a_move(settings: &TempDir) -> Replier {
        let missing = settings.path().join("no-such-lore");
        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(true).await, 0);
            assert_eq!(set_executable(&missing.to_string_lossy()).await, 0);
        });
        Replier::move_reply(use_a_socket_of_our_own())
    }

    /// An ordinary instance of a local repository at `path`, created in this process.
    fn ordinary_instance(path: &std::path::Path) {
        std::fs::create_dir(path).expect("make the instance's directory");
        let args = lore::repository::LoreRepositoryCreateArgs {
            repository_url: LoreString::default(),
            id: LoreString::default(),
            description: LoreString::default(),
            vfs: lore::repository::LoreVfsType::None,
            use_shared_store: lore_revision::repository::LoreSharedStoreMode::Disabled,
            shared_store_path: LoreString::default(),
        };
        let globals = LoreGlobalArgs {
            repository_path: path.into(),
            offline: 1,
            ..LoreGlobalArgs::default()
        };
        lore::runtime().block_on(async {
            assert_eq!(set_use_automatically(false).await, 0);
            assert_eq!(lore::repository::create(globals, args, None).await, 0);
        });
    }

    /// The arguments of a status that reports the tracked state alone.
    fn plain_status() -> lore::repository::LoreRepositoryStatusArgs {
        lore::repository::LoreRepositoryStatusArgs {
            staged: 0,
            scan: 0,
            check_dirty: 0,
            reset: 0,
            sync_point: 0,
            revision_only: 0,
            count: 0,
            paths: LoreArray::default(),
        }
    }

    /// A relayed call in an ordinary instance that the service socket answers with the move
    /// reply runs in this process with its own callback, through each relayed path: the
    /// synchronous and the asynchronous C API, and the Rust API. Each delivers one `Complete`
    /// and one `End`. [`delivered_asynchronously`] runs the asynchronous call twice. The socket
    /// answers four calls.
    #[test]
    #[serial]
    fn a_call_answered_with_the_move_reply_runs_in_this_process() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-move-reply-runs-");
        let instance = settings.path().join("instance");
        ordinary_instance(&instance);
        let replier = relaying_to_a_move(&settings);
        let globals = LoreGlobalArgs {
            repository_path: instance.as_path().into(),
            offline: 1,
            ..LoreGlobalArgs::default()
        };
        let args = plain_status();
        let ran = vec![
            Delivered::Complete {
                status: 0,
                error_code: 0,
                has_message: false,
                has_trace: false,
            },
            Delivered::End,
        ];

        let calls: [(&str, Delivering<'_>); 3] = [
            (
                "synchronous",
                Box::new(|| {
                    delivered(|callback| {
                        assert_eq!(
                            lore::interface::lore_repository_status(&globals, &args, callback),
                            0
                        );
                    })
                }),
            ),
            (
                "asynchronous",
                Box::new(|| {
                    delivered_asynchronously(
                        lore::interface::lore_repository_status_async,
                        &globals,
                        &args,
                    )
                }),
            ),
            (
                "Rust",
                Box::new(|| {
                    delivered(|callback| {
                        let status = lore::runtime().block_on(lore::repository::status(
                            globals.clone(),
                            args.clone(),
                            lore_revision::event::convert_event_callback(callback),
                        ));
                        assert_eq!(status, 0);
                    })
                }),
            ),
        ];
        for (path, call) in calls {
            assert_eq!(call(), ran, "{path}");
        }
        assert_eq!(
            replier.answered(),
            4,
            "the socket answers the synchronous call, the asynchronous call twice and the Rust call"
        );
    }

    /// A relayed call outside any instance that the service socket answers with the move reply
    /// runs in this process, as it would with no service.
    #[test]
    #[serial]
    fn a_call_outside_an_instance_answered_with_the_move_reply_runs_in_this_process() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-move-reply-outside-");
        let replier = relaying_to_a_move(&settings);

        assert_eq!(
            lore::interface::lore_shared_store_list(
                &globals(),
                &LoreSharedStoreListArgs::default(),
                no_callback()
            ),
            0,
            "the list runs here"
        );
        assert_eq!(replier.answered(), 1, "the call reached the socket");
    }

    /// A relayed listing of the shared stores with their instances, which the service socket
    /// answers with the move reply, runs in this process without asking the socket again.
    #[test]
    #[serial]
    fn a_listing_with_instances_answered_with_the_move_reply_asks_the_socket_once() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-move-reply-listing-");
        let replier = relaying_to_a_move(&settings);

        assert_eq!(
            lore::interface::lore_shared_store_list(
                &globals(),
                &LoreSharedStoreListArgs {
                    include_instances: 1
                },
                no_callback()
            ),
            0,
            "the list runs here"
        );
        assert_eq!(replier.answered(), 1, "the call asked the socket once");
    }

    /// A relayed call at a path that holds no Lore directory, as a virtual instance's mount
    /// point holds none while the service is stopped, fails with `ServiceUnavailable` once the
    /// service socket has answered with the move reply, in place of the open's own failure.
    #[test]
    #[serial]
    fn a_call_without_a_lore_directory_answered_with_the_move_reply_is_unavailable() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-move-reply-no-lore-");
        let replier = relaying_to_a_move(&settings);
        let globals = LoreGlobalArgs {
            repository_path: settings.path().into(),
            ..LoreGlobalArgs::default()
        };

        let mut status = 0;
        let received = delivered(|callback| {
            status = lore::interface::lore_repository_status(&globals, &plain_status(), callback);
        });

        assert_eq!(received, failed_with(unavailable_code()));
        assert_eq!(status, unavailable_code());
        assert_eq!(replier.answered(), 1, "the call reached the socket");
    }

    /// A relayed call that reaches no service reports as a failing command does:
    /// the code on the return value and on one `Complete` carrying the detail,
    /// then `End`.
    #[test]
    #[serial]
    fn a_relayed_call_that_reaches_no_service_completes_with_the_failure() {
        lore_base::own_process!();
        let _settings = relaying_to_no_service("service-api-relay-complete-");

        let mut status = 0;
        let received = delivered(|callback| {
            status = lore::interface::lore_revision_info(
                &globals(),
                &lore::revision::LoreRevisionInfoArgs::default(),
                callback,
            );
        });

        assert_eq!(received, failed_with(unavailable_code()));
        assert_eq!(status, unavailable_code(), "the return value is the status");
    }

    /// The asynchronous entry point returns nothing, so `Complete` is the only
    /// place a relayed call's failure reaches its caller.
    #[test]
    #[serial]
    fn an_asynchronous_relayed_call_that_reaches_no_service_completes_with_the_failure() {
        lore_base::own_process!();
        let _settings = relaying_to_no_service("service-api-relay-complete-async-");

        let received = delivered_asynchronously(
            lore::interface::lore_revision_info_async,
            &globals(),
            &lore::revision::LoreRevisionInfoArgs::default(),
        );

        assert_eq!(received, failed_with(unavailable_code()));
    }

    /// Names the global data directory a child of this binary holds shared access to.
    const HOLD_SHARED_ACCESS_VAR: &str = "LORE_TEST_HOLD_SHARED_ACCESS";

    /// Names how long, in milliseconds, a child of this binary runs before it exits.
    const RUN_FOR_VAR: &str = "LORE_TEST_RUN_FOR_MS";

    /// What a child of this binary prints once it holds shared access.
    const HELD_LINE: &str = "shared access held";

    /// The command that runs `test`, a test of this module, alone in a child of this binary, with
    /// `env` set. Its standard input is empty. Its standard error is discarded. It does not set
    /// standard output. The caller sets it.
    fn child_command(test: &str, env: &[(&str, &std::ffi::OsStr)]) -> std::process::Command {
        let mut command = std::process::Command::new(
            std::env::current_exe().expect("this test binary's path is known"),
        );
        let test = lore_base::test_util::own_process::test_in(module_path!(), test);
        command
            .args(["--exact", test.as_str(), "--nocapture", "--test-threads=1"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        for (name, value) in env {
            command.env(name, value);
        }
        command
    }

    /// A child of this binary running `test` alone, with `env` set. Its standard output is
    /// discarded.
    fn child(test: &str, env: &[(&str, &std::ffi::OsStr)]) -> std::process::Child {
        child_command(test, env)
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("the child starts")
    }

    /// A child that runs for `milliseconds`, then exits.
    fn child_running_for(milliseconds: u64) -> std::process::Child {
        child(
            "a_child_that_runs_for_a_while",
            &[(RUN_FOR_VAR, milliseconds.to_string().as_ref())],
        )
    }

    /// In a child of this binary, runs for as long as [`RUN_FOR_VAR`] says. Run by the harness,
    /// does nothing.
    #[test]
    fn a_child_that_runs_for_a_while() {
        lore_base::own_process!();
        let Some(milliseconds) = std::env::var_os(RUN_FOR_VAR) else {
            return;
        };
        let milliseconds: u64 = milliseconds
            .to_string_lossy()
            .parse()
            .expect("a number of milliseconds");
        std::thread::sleep(Duration::from_millis(milliseconds));
    }

    /// In a child of this binary, holds shared access to the external root of the global data
    /// directory [`HOLD_SHARED_ACCESS_VAR`] names, as a service does, says so, and exits a second
    /// later. Run by the harness, does nothing.
    #[test]
    fn a_child_that_holds_shared_access() {
        lore_base::own_process!();
        let Some(global) = std::env::var_os(HOLD_SHARED_ACCESS_VAR) else {
            return;
        };
        lore_revision::global::external_dir::access::require_shared(std::path::Path::new(&global))
            .expect("the child takes shared access");
        println!("{HELD_LINE}");
        std::thread::sleep(Duration::from_secs(1));
    }

    /// The global data directory of `settings`, which [`machine_settings`] pointed this process
    /// at.
    fn global_data_dir(_settings: &TempDir) -> std::path::PathBuf {
        lore_revision::global::get_global_data_dir().expect("the global data directory is made")
    }

    /// A handle opened while a child runs reads as running until the child exits, then as exited.
    #[test]
    #[serial]
    fn the_process_handle_tells_when_its_process_has_exited() {
        lore_base::own_process!();
        let mut running = child_running_for(2_000);
        let mut handle = lore::service::external_root::ServiceProcess::open(running.id())
            .expect("the handle opens");
        let while_running = handle.has_exited().expect("the handle is read");
        child_exit(&mut running);
        let after = handle.has_exited().expect("the handle is read");

        assert!(!while_running, "the child still runs");
        assert!(after, "the child has exited");
    }

    /// The handle that asks for the process at each check, as one opens where the kernel refuses a
    /// pidfd, tells when its process has exited.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_polling_process_handle_tells_when_its_process_has_exited() {
        lore_base::own_process!();
        let mut running = child_running_for(2_000);
        let mut handle = lore::service::external_root::ServiceProcess::polling(running.id())
            .expect("the handle opens");
        let while_running = handle.has_exited().expect("the handle is read");
        child_exit(&mut running);
        let after = handle.has_exited().expect("the handle is read");

        assert!(!while_running, "the child still runs");
        assert!(after, "the child has exited");
    }

    /// The socket is held as soon as a service gives it up, and refused at once, before the bound,
    /// where it is still held once the stopped service's process has exited.
    #[test]
    #[serial]
    fn the_socket_is_held_once_freed_and_refused_while_another_holds_it() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-occupy-");
        let name = lore::remote::service_socket_name();

        let service = lore::remote::network::UdsListener::new(name).expect("the service listens");
        let stopping = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(service);
        });
        let held = lore::runtime().block_on(async {
            let socket = lore::service::external_root::occupy_socket(
                name,
                None,
                tokio::time::Instant::now() + Duration::from_secs(10),
            )
            .await;
            let held = socket.is_ok();
            if let Ok(socket) = socket {
                socket.release().await;
            }
            held
        });
        stopping.join().expect("the service stops");

        let other = lore::remote::network::UdsListener::new(name).expect("another service listens");
        let mut exited = child_running_for(0);
        child_exit(&mut exited);
        let mut handle = lore::service::external_root::ServiceProcess::open(exited.id())
            .expect("the handle opens");
        let started = Instant::now();
        let refused = lore::runtime().block_on(lore::service::external_root::occupy_socket(
            name,
            Some(&mut handle),
            tokio::time::Instant::now() + Duration::from_secs(30),
        ));
        let waited = started.elapsed();
        drop(other);

        assert!(held, "the socket is held once the service gives it up");
        assert!(
            refused.as_ref().is_err_and(|error| error.is_mounts_busy()),
            "a socket another service holds is refused with MountsBusy"
        );
        assert!(
            waited < Duration::from_secs(10),
            "the refusal came after {waited:?}, not once the process had exited"
        );
    }

    /// Exclusive access is taken once a child holding shared access, as a stopped service does,
    /// has exited, and is refused at the bound while another holder keeps it.
    #[test]
    #[serial]
    fn exclusive_access_waits_for_the_stopped_process_and_refuses_a_holder() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-exclusive-");
        let global = global_data_dir(&settings);
        let mut holder = child_command(
            "a_child_that_holds_shared_access",
            &[(HOLD_SHARED_ACCESS_VAR, global.as_os_str())],
        )
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("the child starts");
        let mut handle = lore::service::external_root::ServiceProcess::open(holder.id())
            .expect("the handle opens");
        let mut output = std::io::BufReader::new(holder.stdout.take().expect("the child's output"));
        let mut line = String::new();
        while !line.contains(HELD_LINE) {
            line.clear();
            let read = std::io::BufRead::read_line(&mut output, &mut line).expect("read the child");
            assert!(read > 0, "the child ended before it held shared access");
        }

        let taken = lore::runtime().block_on(lore::service::external_root::take_exclusive_access(
            &global,
            Some(&mut handle),
            tokio::time::Instant::now() + Duration::from_secs(30),
        ));
        let child_exited = handle.has_exited().expect("the handle is read");
        let taken = taken.map(drop).is_ok();
        child_exit(&mut holder);

        let other =
            lore_base::fs::lock::FSLock::try_acquire_shared_file_lock(global.join("external"))
                .expect("the lock file opens")
                .expect("shared access is free");
        let bound = Duration::from_millis(300);
        let started = Instant::now();
        let refused =
            lore::runtime().block_on(lore::service::external_root::take_exclusive_access(
                &global,
                None,
                tokio::time::Instant::now() + bound,
            ));
        let waited = started.elapsed();
        drop(other);

        assert!(taken, "exclusive access is taken once the child has gone");
        assert!(child_exited, "exclusive access waits for the child to exit");
        assert!(
            refused.as_ref().is_err_and(|error| error.is_mounts_busy()),
            "a holder is refused with MountsBusy"
        );
        assert!(
            waited >= bound,
            "the refusal came after {waited:?}, before the bound"
        );
    }

    /// Exclusive access waits for the stopped service's process as well as for the lock, and is
    /// refused at the bound while the process still runs.
    #[test]
    #[serial]
    fn exclusive_access_is_refused_at_the_bound_while_the_process_runs() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-bound-");
        let global = global_data_dir(&settings);
        let mut running = child_running_for(10_000);
        let mut handle = lore::service::external_root::ServiceProcess::open(running.id())
            .expect("the handle opens");

        let bound = Duration::from_millis(300);
        let started = Instant::now();
        let refused =
            lore::runtime().block_on(lore::service::external_root::take_exclusive_access(
                &global,
                Some(&mut handle),
                tokio::time::Instant::now() + bound,
            ));
        let waited = started.elapsed();
        let _ = running.kill();
        let _ = running.wait();

        assert!(
            refused.as_ref().is_err_and(|error| error.is_mounts_busy()),
            "a process still running at the bound is refused with MountsBusy"
        );
        assert!(
            waited >= bound,
            "the refusal came after {waited:?}, before the bound"
        );
        assert!(
            waited < Duration::from_secs(5),
            "the refusal came after {waited:?}, long past the bound"
        );
    }

    /// A service of another build, which refuses the status, is stopped as `lore service stop`
    /// stops one, the socket is held once it stops answering, and no service is started again.
    #[test]
    #[serial]
    fn a_service_of_another_build_is_stopped_with_no_restart() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-other-build-");
        let global = global_data_dir(&settings);
        let other_build = Replier::other_build(use_a_socket_of_our_own());

        let ended = within_30_s(async {
            let found = lore::service::external_root::find_service()
                .await
                .expect("the status");
            let stopped = lore::service::external_root::stop_for_move(
                &global,
                &settings.path().join("target"),
                found,
                false,
                Duration::from_secs(10),
                std::future::pending(),
            )
            .await;
            match stopped {
                Ok(stopped) => Ok(stopped.end(std::future::pending()).await),
                Err(error) => Err(error.to_string()),
            }
        });
        let answered = other_build.answered();
        drop(other_build);

        assert_eq!(
            ended,
            Ok(lore::service::external_root::Restart::NoneStopped),
            "the service is stopped and none is started again"
        );
        assert_eq!(answered, 2, "the status and the stop reach the service");
    }

    /// The code and message `stop_for_move` refuses with, for the service `replier` stands in
    /// for, and the calls and stops that reached it.
    fn refusal_of_a_move_past(
        settings: &TempDir,
        replier: Replier,
    ) -> (Option<(i32, String)>, usize) {
        let global = global_data_dir(settings);
        let refused = within_30_s(async {
            let found = lore::service::external_root::find_service()
                .await
                .expect("the status");
            lore::service::external_root::stop_for_move(
                &global,
                &settings.path().join("target"),
                found,
                false,
                Duration::from_secs(10),
                std::future::pending(),
            )
            .await
            .err()
            .map(|error| (error.ffi_code(), error.to_string()))
        });
        (refused, replier.answered())
    }

    /// A socket that a move by another build holds, which refuses the status as a service of
    /// another build does, and then the stop, refuses the move with `MountsBusy`.
    #[test]
    #[serial]
    fn a_socket_held_by_a_move_of_another_build_refuses_the_move() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-held-other-build-");
        let held = Replier::held_by_another_build(use_a_socket_of_our_own());

        let (refused, answered) = refusal_of_a_move_past(&settings, held);

        let (code, message) = refused.expect("the move is refused");
        assert_eq!(
            code,
            code_of(lore_base::error::MountsBusy {
                paths: String::new()
            })
        );
        assert!(message.contains("the Lore service socket"), "{message}");
        assert_eq!(answered, 2, "the status and the stop reach the socket");
    }

    /// A service that closes the connection on the status and on the stop, as one of an older
    /// protocol does, can't be stopped, and refuses the move with `MountsBusy`.
    #[test]
    #[serial]
    fn a_service_that_leaves_the_stop_unanswered_refuses_the_move() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-older-protocol-");
        let older = Replier::older_protocol(use_a_socket_of_our_own());

        let (refused, answered) = refusal_of_a_move_past(&settings, older);

        let (code, message) = refused.expect("the move is refused");
        assert_eq!(
            code,
            code_of(lore_base::error::MountsBusy {
                paths: String::new()
            })
        );
        assert!(message.contains("couldn't be asked to stop"), "{message}");
        assert_eq!(answered, 2, "the status and the stop reach the service");
    }

    /// The reply of a service of this build that reports running as process `process_id`, from the
    /// executable `executable`.
    #[cfg(target_family = "unix")]
    fn status_reply(process_id: u32, executable: &std::path::Path) -> Vec<u8> {
        use lore::remote::message::MessageToClient;
        use lore::remote::message::encode_message;

        let status = lore_revision::event::LoreServiceStatusEventData {
            running: 1,
            binary_path: LoreString::from(executable.to_str().expect("UTF-8")),
            uptime_ms: 0,
            connection_count: 0,
            swfs_mount_count: 0,
            external_root: LoreString::default(),
            external_root_state: lore_revision::event::LoreExternalRootState::Available,
            external_leftovers: 0,
            embedded: 0,
            mounted_global_data_directories: LoreArray::default(),
            mounted_paths: LoreArray::default(),
            process_id,
        };
        let mut reply = Vec::new();
        for message in [
            MessageToClient::<LoreEvent>::Event(LoreEvent::ServiceStatus(status)),
            MessageToClient::<LoreEvent>::ApiResult(0),
        ] {
            lore::remote::message::write_payload(&mut reply, &encode_message(&message))
                .expect("frame the reply");
        }
        reply
    }

    /// Runs `run`, and kills `process` once `service` has stopped listening, or after 30 s where it
    /// hasn't: `process` stands for the process of the service `service` stands in for, which exits
    /// only after the service has given up its socket.
    #[cfg(target_family = "unix")]
    fn ending_once_stopped<T>(
        process: &mut std::process::Child,
        service: &Replier,
        run: impl FnOnce() -> T,
    ) -> T {
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(30);
                while !service.has_stopped() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = process.kill();
            });
            run()
        })
    }

    /// An executable at `path` that, run as the service, writes its process ID to `ran` and then
    /// waits `seconds`.
    #[cfg(target_family = "unix")]
    fn fake_service_executable(path: &std::path::Path, ran: &std::path::Path, seconds: u32) {
        use std::os::unix::fs::PermissionsExt;

        std::fs::write(
            path,
            format!(
                "#!/bin/sh\necho $$ > '{}'\nsleep {seconds}\n",
                ran.display()
            ),
        )
        .expect("the executable");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("make it executable");
    }

    /// A cancel while the move waits for the stopped service's process to exit ends the stop at
    /// once and starts the service again from its executable.
    #[cfg(target_family = "unix")]
    #[test]
    #[serial]
    fn a_cancel_while_the_stopped_service_exits_starts_it_again() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-cancel-stop-");
        let global = global_data_dir(&settings);
        let (executable, ran) = (settings.path().join("lore"), settings.path().join("ran"));
        fake_service_executable(&executable, &ran, 0);
        let mut process = std::process::Command::new("sleep")
            .arg("60")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a process that doesn't exit");
        let service = Replier::service(
            use_a_socket_of_our_own(),
            vec![status_reply(process.id(), &executable)],
        );

        let began = Instant::now();
        let stopped = within_30_s(async {
            let found = lore::service::external_root::find_service()
                .await
                .expect("the status");
            tokio::time::timeout(
                Duration::from_secs(15),
                lore::service::external_root::stop_for_move(
                    &global,
                    &settings.path().join("target"),
                    found,
                    false,
                    Duration::from_secs(30),
                    tokio::time::sleep(Duration::from_millis(300)),
                ),
            )
            .await
            .map(|stopped| stopped.err().map(|error| error.is_cancelled()))
        });
        let _ = process.kill();
        let _ = process.wait();
        drop(service);

        let cancelled = stopped
            .expect("the cancel ends the stop")
            .expect("the cancel fails the stop");
        assert!(cancelled, "the cancel fails the stop as cancelled");
        assert!(ran.exists(), "the service is started again");
        assert!(began.elapsed() < Duration::from_secs(15));
    }

    /// A refusal once the service has stopped, here for the shared access another holder keeps to
    /// the external root, gives the socket up and starts the service again.
    #[cfg(target_family = "unix")]
    #[test]
    #[serial]
    fn a_refusal_after_the_stop_starts_the_service_again() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-refused-after-stop-");
        let global = global_data_dir(&settings);
        std::fs::create_dir_all(&global).expect("the global data directory");
        let (executable, ran) = (settings.path().join("lore"), settings.path().join("ran"));
        fake_service_executable(&executable, &ran, 0);
        let mut process = std::process::Command::new("sleep")
            .arg("60")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a process that runs until it is ended");
        let service = Replier::service(
            use_a_socket_of_our_own(),
            vec![status_reply(process.id(), &executable)],
        );
        let shared =
            lore_base::fs::lock::FSLock::try_acquire_shared_file_lock(global.join("external"))
                .expect("attempt")
                .expect("hold shared access");

        let stopped = ending_once_stopped(&mut process, &service, || {
            within_30_s(async {
                let found = lore::service::external_root::find_service()
                    .await
                    .expect("the status");
                lore::service::external_root::stop_for_move(
                    &global,
                    &settings.path().join("target"),
                    found,
                    false,
                    Duration::from_secs(5),
                    std::future::pending(),
                )
                .await
                .err()
                .map(|error| error.ffi_code())
            })
        });
        drop(shared);
        child_exit(&mut process);
        drop(service);

        assert_eq!(
            stopped,
            Some(code_of(lore_base::error::MountsBusy {
                paths: String::new()
            }))
        );
        assert!(ran.exists(), "the service is started again");
        assert!(
            lore::remote::network::UdsListener::claim(lore::remote::service_socket_name())
                .expect("claim the socket")
                .is_some(),
            "the socket is given up"
        );
    }

    /// A cancel while the service starts again ends the wait for it to answer, and the service
    /// it stopped waiting for is kept for collection.
    #[cfg(target_family = "unix")]
    #[test]
    #[serial]
    fn a_cancel_while_the_service_starts_again_ends_the_wait() {
        lore_base::own_process!();
        let (ended, settings) =
            ending_a_stop("service-api-cancel-restart-", |stopped, ran| async move {
                let started = async move {
                    while service_process_id(&ran).is_none() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(15), stopped.end(started)).await
            });

        assert_eq!(
            ended.expect("the cancel ends the wait"),
            lore::service::external_root::Restart::Unawaited
        );
        let started = service_process_id_within_30_s(&settings.path().join("ran"))
            .expect("the service is started again");
        assert!(
            lore::remote::service_process::keeps_started_service(started),
            "the service the cancel stopped waiting for is kept for collection"
        );
    }

    /// A cancel that has come by the time the service is about to start again ends only the wait
    /// for it to answer: the service is started again all the same.
    #[cfg(target_family = "unix")]
    #[test]
    #[serial]
    fn a_cancel_before_the_service_starts_again_ends_only_the_wait() {
        lore_base::own_process!();
        let starting = &*lore::remote::service_process::STARTING;
        let (ended, settings) = ending_a_stop(
            "service-api-cancel-before-restart-",
            |stopped, _| async move {
                let _starting = starting.arm_while_held();
                let mut ending = tokio::spawn(stopped.end(std::future::ready(())));
                until_reached(starting, &mut ending, "the start").await;
                starting.resume();
                tokio::time::timeout(Duration::from_secs(15), ending)
                    .await
                    .map(|ended| ended.expect("the end's task"))
            },
        );

        assert_eq!(
            ended.expect("the cancel ends the wait"),
            lore::service::external_root::Restart::Unawaited
        );
        assert!(
            service_process_id_within_30_s(&settings.path().join("ran")).is_some(),
            "the service is started again"
        );
    }

    /// Runs `end` on the stop a move makes of a stand-in for a service of this build, whose
    /// executable, started again, writes its process ID to the path `end` is given and runs for
    /// 30 s, failing the test where the stop and `end` take more than 30 s together. Answers what
    /// `end` answers, and the settings directory, which holds that path.
    #[cfg(target_family = "unix")]
    fn ending_a_stop<T, Ending: Future<Output = T>>(
        prefix: &str,
        end: impl FnOnce(lore::service::external_root::Stopped, std::path::PathBuf) -> Ending,
    ) -> (T, TempDir) {
        let settings = machine_settings(prefix);
        let global = global_data_dir(&settings);
        let (executable, ran) = (settings.path().join("lore"), settings.path().join("ran"));
        fake_service_executable(&executable, &ran, 30);
        let mut process = std::process::Command::new("sleep")
            .arg("60")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("a process that runs until it is ended");
        let service = Replier::service(
            use_a_socket_of_our_own(),
            vec![status_reply(process.id(), &executable)],
        );

        let ended = ending_once_stopped(&mut process, &service, || {
            within_30_s(async {
                let found = lore::service::external_root::find_service()
                    .await
                    .expect("the status");
                let stopped = lore::service::external_root::stop_for_move(
                    &global,
                    &settings.path().join("target"),
                    found,
                    false,
                    Duration::from_secs(10),
                    std::future::pending(),
                )
                .await
                .expect("the stop");
                end(stopped, ran).await
            })
        });
        child_exit(&mut process);
        drop(service);
        (ended, settings)
    }

    /// The process ID a stand-in service of [`fake_service_executable`] wrote to `ran`, once it has
    /// written all of it.
    #[cfg(target_family = "unix")]
    fn service_process_id(ran: &std::path::Path) -> Option<u32> {
        std::fs::read_to_string(ran)
            .ok()?
            .strip_suffix('\n')?
            .parse()
            .ok()
    }

    /// The process ID a stand-in service of [`fake_service_executable`] writes to `ran`, within
    /// 30 s: the service's process writes it once it runs, after the start that spawned it has
    /// returned.
    #[cfg(target_family = "unix")]
    fn service_process_id_within_30_s(ran: &std::path::Path) -> Option<u32> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(started) = service_process_id(ran) {
                return Some(started);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A dry run cancelled while it measures the root stops measuring and fails, and changes
    /// nothing.
    #[test]
    #[serial]
    fn a_dry_run_cancelled_at_once_fails() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-dry-cancel-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        for file in 0..4000 {
            std::fs::write(
                global.join("external").join(&name).join(file.to_string()),
                "",
            )
            .expect("a file to measure");
        }
        let target = settings.path().join("target");
        let messages: Arc<Mutex<Vec<String>>> = Arc::default();
        let recorder = Arc::clone(&messages);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            let message = match event {
                LoreEvent::Log(data) => data.message.to_string(),
                LoreEvent::Complete(data) => data.error.message.to_string(),
                _ => return,
            };
            recorder
                .lock()
                .expect("the collector lock is not poisoned")
                .push(message);
        }));

        let level = lore_base::log::log_level();
        lore::log::initialize();
        let status =
            lore::runtime().block_on(lore::service::test_util::set_external_directory_until(
                LoreGlobalArgs {
                    dry_run: 1,
                    ..globals()
                },
                lore::service::LoreServiceSetExternalDirectoryArgs {
                    path: LoreString::from(target.to_str().expect("UTF-8")),
                    adopt: 0,
                    abandon: 0,
                },
                callback,
                Box::pin(std::future::ready(())),
            ));
        lore_base::log::set_log_level(level);

        assert_eq!(status, Cancelled.ffi_code());
        let messages = messages.lock().expect("the collector lock is not poisoned");
        assert!(
            !messages
                .iter()
                .any(|message| message.contains("external directories,")),
            "the measuring stops at the cancel: {messages:?}"
        );
    }

    /// A service that answers the hello and then closes the connection without answering the
    /// status, as no service of another build does, fails the reading of the status, rather than
    /// reading as one of another build.
    #[test]
    #[serial]
    fn a_status_closed_without_an_answer_fails() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-status-closed-");
        let service = Replier::service(use_a_socket_of_our_own(), vec![Vec::new()]);

        let found = within_30_s(lore::service::external_root::find_service());
        drop(service);

        assert!(
            matches!(&found, Err(error) if error.is_internal()),
            "{:?}",
            found.map(|found| matches!(
                found,
                lore::service::external_root::FoundService::OtherBuild
            ))
        );
    }

    /// A start that fails is tried once more, and only once.
    #[test]
    fn a_failed_start_is_tried_once_more() {
        lore_base::own_process!();
        let attempts = |results: Vec<bool>| {
            let tried = std::cell::Cell::new(0);
            let result =
                lore::runtime().block_on(lore::service::external_root::start_twice(|| {
                    let attempt = tried.get();
                    tried.set(attempt + 1);
                    let started = results[attempt];
                    async move {
                        if started {
                            Ok(())
                        } else {
                            Err(
                                lore::remote::service_process::ServiceProcessError::internal(
                                    "the start failed",
                                ),
                            )
                        }
                    }
                }));
            (result.is_ok(), tried.get())
        };

        assert_eq!(
            attempts(vec![true]),
            (true, 1),
            "a start that succeeds is tried once"
        );
        assert_eq!(
            attempts(vec![false, true]),
            (true, 2),
            "a failed start is tried again"
        );
        assert_eq!(
            attempts(vec![false, false]),
            (false, 2),
            "a second failure ends the tries"
        );
    }

    /// A start again that fails twice reports that no service started, which the move reports as
    /// a warning rather than a failure.
    #[test]
    #[serial]
    fn a_start_again_that_fails_twice_reports_no_service() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-restart-fails-");

        let started = within_30_s(lore::service::external_root::start_again(
            std::path::Path::new(exits_immediately()),
        ));

        assert!(
            !started,
            "no service starts from an executable that exits at once"
        );
        assert!(!socket_is_accepting(), "no service answers on the socket");
    }

    /// A status event of a service of this build, as a move reads it before the stop.
    fn reported(
        embedded: u8,
        globals: &[&std::path::Path],
        paths: &[&std::path::Path],
    ) -> lore_revision::event::LoreServiceStatusEventData {
        let strings = |paths: &[&std::path::Path]| {
            LoreArray::from_vec(
                paths
                    .iter()
                    .map(|path| LoreString::from(path.to_string_lossy().as_ref()))
                    .collect(),
            )
        };
        lore_revision::event::LoreServiceStatusEventData {
            running: 1,
            binary_path: LoreString::from("lore"),
            uptime_ms: 1,
            connection_count: 0,
            swfs_mount_count: 0,
            external_root: LoreString::default(),
            external_root_state: lore::interface::LoreExternalRootState::Available,
            external_leftovers: 0,
            embedded,
            mounted_global_data_directories: strings(globals),
            mounted_paths: strings(paths),
            process_id: 1,
        }
    }

    /// A move refuses to stop a service that runs inside another program or mounts virtual
    /// instances of another global data directory, and a target inside a virtual instance the
    /// service mounts.
    #[test]
    fn a_reported_service_is_refused_as_its_status_says() {
        lore_base::own_process!();
        use lore::service::external_root::refuse_reported_service;

        let global = std::path::Path::new("/data/global");
        let mounted = std::path::Path::new("/work/virtual");
        let target = std::path::Path::new("/roots/next");

        assert!(
            refuse_reported_service(&reported(0, &[global], &[mounted]), global, target).is_ok(),
            "a service of this global data directory is stopped"
        );
        assert!(
            refuse_reported_service(&reported(1, &[], &[]), global, target)
                .is_err_and(|error| error.is_mounts_busy()),
            "a service inside another program is refused"
        );
        assert!(
            refuse_reported_service(
                &reported(
                    0,
                    &[global, std::path::Path::new("/data/other")],
                    &[mounted]
                ),
                global,
                target
            )
            .is_err_and(|error| error.is_mounts_busy()),
            "a service mounting another global data directory's instances is refused"
        );
        assert!(
            refuse_reported_service(
                &reported(0, &[global], &[mounted]),
                global,
                &mounted.join("root")
            )
            .is_err_and(|error| error.is_invalid_arguments()),
            "a target inside a mounted virtual instance is refused"
        );
    }

    /// Runs `lore service set-external-directory` with `path`, `adopt` and `abandon`, `globals`
    /// and `termination`, and answers its status.
    async fn set_external_directory(
        globals: LoreGlobalArgs,
        path: &str,
        (adopt, abandon): (bool, bool),
        termination: impl Future<Output = ()> + Send + 'static,
    ) -> i32 {
        lore::service::test_util::set_external_directory_until(
            globals,
            lore::service::LoreServiceSetExternalDirectoryArgs {
                path: LoreString::from(path),
                adopt: u8::from(adopt),
                abandon: u8::from(abandon),
            },
            lore_revision::event::convert_event_callback(no_callback()),
            Box::pin(termination),
        )
        .await
    }

    /// The default root of `global`, holding an external directory with a file, whose name it
    /// answers.
    fn default_root_with_an_instance(global: &std::path::Path) -> String {
        let name = lore_revision::instance::InstanceId::generate().text_encoding();
        let directory = global.join("external").join(&name);
        std::fs::create_dir_all(&directory).expect("the external directory");
        std::fs::write(directory.join("file"), "kept").expect("a file");
        name
    }

    fn code_of(error: impl FfiError) -> i32 {
        error.ffi_code()
    }

    /// The command refuses a program that runs the service itself, which it can't stop and start
    /// again, with `MountsBusy`.
    #[test]
    #[serial]
    fn set_external_directory_refuses_a_program_that_runs_the_service() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-embedded-");
        let target = settings.path().join("target");
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let service = run_service_here().await;
            let status = set_external_directory(
                globals(),
                target.to_str().expect("UTF-8"),
                (false, false),
                std::future::pending(),
            )
            .await;
            assert_eq!(quit().await, 0);
            service_ended(service).await;
            assert_eq!(
                status,
                code_of(lore_base::error::MountsBusy {
                    paths: String::new()
                })
            );
        });
        assert!(!target.exists());
    }

    /// The command refuses a program whose service is still starting, after it listens on its
    /// socket and before it serves connections, as one whose service runs, naming the service
    /// this program runs.
    #[test]
    #[serial]
    fn set_external_directory_refuses_a_program_whose_service_is_starting() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-starting-");
        let target = settings.path().join("target");
        lore::runtime().block_on(async {
            let listened = &*lore::service::service_main::LISTENED;
            let _listened = listened.arm_while_held();
            let _stops = StopsTheService;
            let mut service = tokio::spawn(lore::service::test_util::run(
                globals(),
                LoreServiceRunArgs {},
                lore_revision::event::convert_event_callback(no_callback()),
            ));
            until_reached(listened, &mut service, "the listen").await;
            let (messages, callback) = capturing();
            let status = tokio::time::timeout(
                Duration::from_secs(30),
                lore::service::test_util::set_external_directory_until(
                    globals(),
                    lore::service::LoreServiceSetExternalDirectoryArgs {
                        path: LoreString::from(target.to_str().expect("UTF-8")),
                        adopt: 0,
                        abandon: 0,
                    },
                    callback,
                    Box::pin(std::future::pending()),
                ),
            )
            .await;
            listened.resume();
            assert_eq!(quit().await, 0);
            service_ended(service).await;
            let status = status.expect("the command answers while the service starts");
            assert_eq!(
                status,
                code_of(lore_base::error::MountsBusy {
                    paths: String::new()
                })
            );
            let messages = messages.lock().expect("the collector lock is not poisoned");
            assert!(
                messages
                    .iter()
                    .any(|message| message.contains("the Lore service this program runs")),
                "{messages:?}"
            );
        });
        assert!(!target.exists());
    }

    /// Runs a service in this process, holds its start after it listens on its socket and before
    /// it serves connections, and runs `call` there for up to 30 s. Answers the call's outcome,
    /// `None` where it didn't answer in time, and the service's task, once the start goes on.
    async fn in_the_listen_window<T>(
        call: impl Future<Output = T>,
    ) -> (Option<T>, tokio::task::JoinHandle<i32>) {
        let listened = &*lore::service::service_main::LISTENED;
        let _listened = listened.arm_while_held();
        let mut service = tokio::spawn(lore::service::test_util::run(
            globals(),
            LoreServiceRunArgs {},
            lore_revision::event::convert_event_callback(no_callback()),
        ));
        until_reached(listened, &mut service, "the listen").await;
        let answered = tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .ok();
        listened.resume();
        (answered, service)
    }

    /// A start in a program whose service is still starting succeeds at once, as one whose
    /// service runs, and the service then serves.
    #[test]
    #[serial]
    fn a_start_while_this_programs_service_starts_succeeds() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-start-starting-");
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (started, service) = in_the_listen_window(start(None)).await;
            assert_eq!(
                started,
                Some(0),
                "the start answers while the service starts"
            );
            assert_eq!(quit().await, 0);
            assert_eq!(service_ended(service).await, 0);
        });
    }

    /// A status in a program whose service is still starting reports that service, running in
    /// this process, as one whose service runs.
    #[test]
    #[serial]
    fn a_status_while_this_programs_service_starts_reports_it() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-status-starting-");
        let status_events: Arc<Mutex<Vec<lore_revision::event::LoreServiceStatusEventData>>> =
            Arc::default();
        let recorder = Arc::clone(&status_events);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::ServiceStatus(data) = event {
                recorder
                    .lock()
                    .expect("the collector lock is not poisoned")
                    .push(data.clone());
            }
        }));
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (reported, service) = in_the_listen_window(status(callback)).await;
            assert_eq!(quit().await, 0);
            service_ended(service).await;
            assert_eq!(
                reported,
                Some(0),
                "the status answers while the service starts"
            );
        });
        let events = status_events
            .lock()
            .expect("the collector lock is not poisoned");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].running, 1);
        assert_eq!(events[0].process_id, std::process::id());
    }

    /// A stop in a program whose service is still starting is kept, and the service ends once it
    /// has started, with no quit.
    #[test]
    #[serial]
    fn a_stop_while_this_programs_service_starts_ends_it() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-stop-starting-");
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (stopped, service) = in_the_listen_window(stop()).await;
            let ended = tokio::time::timeout(Duration::from_secs(30), service).await;
            if ended.is_err() {
                quit().await;
            }
            assert_eq!(
                stopped,
                Some(0),
                "the stop answers while the service starts"
            );
            assert_eq!(
                ended
                    .expect("the service ends by the stop")
                    .expect("the service task"),
                0
            );
        });
    }

    /// A status in a program whose service start waits on a socket another holds reports no
    /// service of this program.
    #[test]
    #[serial]
    fn a_status_while_this_programs_start_is_refused_the_socket_reports_none_here() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-status-refused-");
        let held = lore::remote::network::UdsListener::claim(lore::remote::service_socket_name())
            .expect("claim the socket")
            .expect("nothing holds it");
        let status_events: Arc<Mutex<Vec<lore_revision::event::LoreServiceStatusEventData>>> =
            Arc::default();
        let recorder = Arc::clone(&status_events);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::ServiceStatus(data) = event {
                recorder
                    .lock()
                    .expect("the collector lock is not poisoned")
                    .push(data.clone());
            }
        }));
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let refused = &*lore::service::service_main::REFUSED;
            let _refused = refused.arm_while_held();
            let mut service = tokio::spawn(lore::service::test_util::run(
                globals(),
                LoreServiceRunArgs {},
                lore_revision::event::convert_event_callback(no_callback()),
            ));
            until_reached(refused, &mut service, "the refused claim").await;
            let reported = tokio::time::timeout(Duration::from_secs(30), status(callback)).await;
            refused.resume();
            assert_eq!(quit().await, 0);
            assert_ne!(service_ended(service).await, 0, "the start is refused");
            assert_eq!(reported.expect("the status answers"), 0);
        });
        drop(held);
        let events = status_events
            .lock()
            .expect("the collector lock is not poisoned");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].running, 0);
    }

    /// Holds `call` where it is about to connect to the service, having found none in this
    /// process, runs a service in this process until it listens, and lets `call` connect, for up
    /// to 30 s. Answers the call's outcome, `None` where it didn't answer in time, and the
    /// service's task.
    async fn racing_this_programs_start<T: Send + 'static>(
        call: impl Future<Output = T> + Send + 'static,
    ) -> (Option<T>, tokio::task::JoinHandle<i32>) {
        let connecting = &*lore::remote::service_process::CONNECTING;
        let _connecting = connecting.arm_while_held();
        let mut call = tokio::spawn(call);
        until_reached(connecting, &mut call, "its connect").await;
        let service = run_service_here().await;
        connecting.resume();
        let answered = tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .ok()
            .map(|joined| joined.expect("the call's task"));
        (answered, service)
    }

    /// Holds `call` where it is about to connect to the service, having found none in this
    /// process, starts a service in this process and holds it once it has claimed the socket,
    /// before it listens, and lets `call` connect, for up to 30 s. Then lets the service go on.
    /// Answers the call's outcome, `None` where it didn't answer in time, and the service's task.
    async fn racing_this_programs_claim<T: Send + 'static>(
        call: impl Future<Output = T> + Send + 'static,
    ) -> (Option<T>, tokio::task::JoinHandle<i32>) {
        let (connecting, claimed) = (
            &*lore::remote::service_process::CONNECTING,
            &*lore::service::service_main::CLAIMED,
        );
        let (_connecting, _claimed) = (connecting.arm_while_held(), claimed.arm_while_held());
        let mut call = tokio::spawn(call);
        until_reached(connecting, &mut call, "its connect").await;
        let mut service = tokio::spawn(lore::service::test_util::run(
            globals(),
            LoreServiceRunArgs {},
            lore_revision::event::convert_event_callback(no_callback()),
        ));
        until_reached(claimed, &mut service, "the claim").await;
        connecting.resume();
        let answered = tokio::time::timeout(Duration::from_secs(30), call)
            .await
            .ok()
            .map(|joined| joined.expect("the call's task"));
        claimed.resume();
        (answered, service)
    }

    /// A start refused a connect while this program's service, begun after the start looked for
    /// one here, has claimed the socket and not yet listens, succeeds, as one that finds it here.
    #[test]
    #[serial]
    fn a_start_racing_this_programs_claim_succeeds() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-start-racing-claim-");
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (started, service) = racing_this_programs_claim(start(None)).await;
            assert_eq!(started, Some(0), "the start answers");
            until_listening().await;
            assert_eq!(quit().await, 0);
            assert_eq!(service_ended(service).await, 0);
        });
    }

    /// A status refused a connect while this program's service, begun after the status looked for
    /// one here, has claimed the socket, reports that service, running in this process.
    #[test]
    #[serial]
    fn a_status_racing_this_programs_claim_reports_it() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-status-racing-claim-");
        let status_events: Arc<Mutex<Vec<lore_revision::event::LoreServiceStatusEventData>>> =
            Arc::default();
        let recorder = Arc::clone(&status_events);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::ServiceStatus(data) = event {
                recorder
                    .lock()
                    .expect("the collector lock is not poisoned")
                    .push(data.clone());
            }
        }));
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (reported, service) = racing_this_programs_claim(status(callback)).await;
            until_listening().await;
            assert_eq!(quit().await, 0);
            service_ended(service).await;
            assert_eq!(reported, Some(0), "the status answers");
        });
        let events = status_events
            .lock()
            .expect("the collector lock is not poisoned");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].running, 1);
        assert_eq!(events[0].process_id, std::process::id());
    }

    /// A stop refused a connect while this program's service, begun after the stop looked for one
    /// here, has claimed the socket, is kept and ends that service once it has started.
    #[test]
    #[serial]
    fn a_stop_racing_this_programs_claim_ends_it() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-stop-racing-claim-");
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (stopped, service) = racing_this_programs_claim(stop()).await;
            let ended = tokio::time::timeout(Duration::from_secs(30), service).await;
            if ended.is_err() {
                quit().await;
            }
            assert_eq!(stopped, Some(0), "the stop answers");
            assert_eq!(
                ended
                    .expect("the service ends by the stop")
                    .expect("the service task"),
                0
            );
        });
    }

    /// The command refuses a program whose service, begun after the command looked for one here,
    /// has claimed the socket and not yet listens, naming the service this program runs.
    #[test]
    #[serial]
    fn set_external_directory_racing_this_programs_claim_is_refused() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-racing-claim-");
        let target = settings.path().join("target");
        let (messages, callback) = capturing();
        let path = LoreString::from(target.to_str().expect("UTF-8"));
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (status, service) =
                racing_this_programs_claim(lore::service::test_util::set_external_directory_until(
                    globals(),
                    lore::service::LoreServiceSetExternalDirectoryArgs {
                        path,
                        adopt: 0,
                        abandon: 0,
                    },
                    callback,
                    Box::pin(std::future::pending()),
                ))
                .await;
            until_listening().await;
            assert_eq!(quit().await, 0);
            service_ended(service).await;
            assert_eq!(
                status,
                Some(code_of(lore_base::error::MountsBusy {
                    paths: String::new()
                }))
            );
        });
        let messages = messages.lock().expect("the collector lock is not poisoned");
        assert!(
            messages
                .iter()
                .any(|message| message.contains("the Lore service this program runs")),
            "{messages:?}"
        );
        assert!(!target.exists());
    }

    /// A start that connects to the service this program began to run after it looked for one
    /// here succeeds, as one that finds it here.
    #[test]
    #[serial]
    fn a_start_racing_this_programs_service_start_succeeds() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-start-racing-");
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (started, service) = racing_this_programs_start(start(None)).await;
            assert_eq!(started, Some(0), "the start answers");
            assert_eq!(quit().await, 0);
            assert_eq!(service_ended(service).await, 0);
        });
    }

    /// A status that connects to the service this program began to run after it looked for one
    /// here reports that service, running in this process.
    #[test]
    #[serial]
    fn a_status_racing_this_programs_service_start_reports_it() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-status-racing-");
        let status_events: Arc<Mutex<Vec<lore_revision::event::LoreServiceStatusEventData>>> =
            Arc::default();
        let recorder = Arc::clone(&status_events);
        let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::ServiceStatus(data) = event {
                recorder
                    .lock()
                    .expect("the collector lock is not poisoned")
                    .push(data.clone());
            }
        }));
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (reported, service) = racing_this_programs_start(status(callback)).await;
            assert_eq!(quit().await, 0);
            service_ended(service).await;
            assert_eq!(reported, Some(0), "the status answers");
        });
        let events = status_events
            .lock()
            .expect("the collector lock is not poisoned");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].running, 1);
        assert_eq!(events[0].process_id, std::process::id());
    }

    /// A stop that connects to the service this program began to run after it looked for one
    /// here ends that service.
    #[test]
    #[serial]
    fn a_stop_racing_this_programs_service_start_ends_it() {
        lore_base::own_process!();
        let _settings = machine_settings("service-api-stop-racing-");
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (stopped, service) = racing_this_programs_start(stop()).await;
            let ended = tokio::time::timeout(Duration::from_secs(30), service).await;
            if ended.is_err() {
                quit().await;
            }
            assert_eq!(stopped, Some(0), "the stop answers");
            assert_eq!(
                ended
                    .expect("the service ends by the stop")
                    .expect("the service task"),
                0
            );
        });
    }

    /// The command refuses a program whose service began to run after the command looked for one
    /// here, naming the service this program runs.
    #[test]
    #[serial]
    fn set_external_directory_racing_this_programs_service_start_is_refused() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-racing-");
        let target = settings.path().join("target");
        let (messages, callback) = capturing();
        let path = LoreString::from(target.to_str().expect("UTF-8"));
        lore::runtime().block_on(async {
            let _stops = StopsTheService;
            let (status, service) =
                racing_this_programs_start(lore::service::test_util::set_external_directory_until(
                    globals(),
                    lore::service::LoreServiceSetExternalDirectoryArgs {
                        path,
                        adopt: 0,
                        abandon: 0,
                    },
                    callback,
                    Box::pin(std::future::pending()),
                ))
                .await;
            assert_eq!(quit().await, 0);
            service_ended(service).await;
            assert_eq!(
                status,
                Some(code_of(lore_base::error::MountsBusy {
                    paths: String::new()
                }))
            );
        });
        let messages = messages.lock().expect("the collector lock is not poisoned");
        assert!(
            messages
                .iter()
                .any(|message| message.contains("the Lore service this program runs")),
            "{messages:?}"
        );
        assert!(!target.exists());
    }

    /// A dry run checks and reports, and changes nothing.
    #[test]
    #[serial]
    fn a_dry_run_of_set_external_directory_changes_nothing() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-dry-run-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let target = settings.path().join("target");
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..globals()
        };

        let status = lore::runtime().block_on(set_external_directory(
            dry_run,
            target.to_str().expect("UTF-8"),
            (false, false),
            std::future::pending(),
        ));

        assert_eq!(status, 0);
        assert!(!target.exists());
        assert!(!global.join("external-root").exists());
        assert!(!global.join("external.move").exists());
        assert!(global.join("external").join(name).join("file").exists());
    }

    /// A dry run of a move that copies to a volume without the room for it is refused with
    /// `InvalidArguments`, as the move would be before anything stops, and changes nothing.
    #[test]
    #[serial]
    fn a_dry_run_of_a_copy_to_a_full_volume_is_refused() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-dry-run-full-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let target = settings.path().join("target");
        let _full = lore_revision::test_util::override_moves(
            &global,
            lore_revision::test_util::MoveOverride::CopyToFullVolume,
        );
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..globals()
        };

        let status = lore::runtime().block_on(set_external_directory(
            dry_run,
            target.to_str().expect("UTF-8"),
            (false, false),
            std::future::pending(),
        ));

        assert_eq!(
            status,
            code_of(lore_base::error::InvalidArguments {
                reason: String::new()
            })
        );
        assert!(!target.exists());
        assert!(global.join("external").join(name).join("file").exists());
    }

    /// A dry run of a first move by copy refuses a default root another user owns, as the move
    /// would before anything stops, and changes nothing. Runs as root, which can give the root away.
    #[cfg(target_family = "unix")]
    #[test]
    #[serial]
    fn a_dry_run_of_a_first_copy_refuses_a_root_another_user_owns() {
        lore_base::own_process!();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            return;
        }
        let settings = machine_settings("service-api-set-external-dry-run-owner-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        std::os::unix::fs::chown(global.join("external"), Some(4321), None).expect("chown");
        let target = settings.path().join("target");
        let _copying = lore_revision::test_util::override_moves(
            &global,
            lore_revision::test_util::MoveOverride::Copy,
        );
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..globals()
        };

        let status = lore::runtime().block_on(set_external_directory(
            dry_run,
            target.to_str().expect("UTF-8"),
            (false, false),
            std::future::pending(),
        ));

        assert_ne!(status, 0);
        assert!(!target.exists());
        assert!(global.join("external").join(name).join("file").exists());
    }

    /// A dry run while another move holds the service socket is refused with `MountsBusy`, as the
    /// move would be.
    #[test]
    #[serial]
    fn a_dry_run_while_another_move_holds_the_socket_is_refused() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-dry-run-held-");
        let global = global_data_dir(&settings);
        default_root_with_an_instance(&global);
        let target = settings.path().join("target");
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..globals()
        };

        let status = lore::runtime().block_on(async {
            let socket = lore::service::external_root::occupy_socket(
                lore::remote::service_socket_name(),
                None,
                tokio::time::Instant::now() + Duration::from_secs(10),
            )
            .await
            .expect("the socket is free to hold");
            let status = set_external_directory(
                dry_run,
                target.to_str().expect("UTF-8"),
                (false, false),
                std::future::pending(),
            )
            .await;
            socket.release().await;
            status
        });

        assert_eq!(
            status,
            code_of(lore_base::error::MountsBusy {
                paths: String::new()
            })
        );
        assert!(!target.exists());
    }

    /// A dry run of `--adopt` refuses a link or a junction to the root, which names the root
    /// without being one, with `InvalidArguments`.
    #[test]
    #[serial]
    fn a_dry_run_adopt_of_a_link_to_the_root_is_refused() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-adopt-link-");
        let global = global_data_dir(&settings);
        default_root_with_an_instance(&global);
        let (root, link) = (settings.path().join("root"), settings.path().join("link"));
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..globals()
        };

        let status = lore::runtime().block_on(async {
            let moved = set_external_directory(
                globals(),
                root.to_str().expect("UTF-8"),
                (false, false),
                std::future::pending(),
            )
            .await;
            assert_eq!(moved, 0);
            #[cfg(target_family = "unix")]
            std::os::unix::fs::symlink(&root, &link).expect("the link");
            #[cfg(target_family = "windows")]
            lore_io::junction::create_junction(&root, &link).expect("the junction");
            set_external_directory(
                dry_run,
                link.to_str().expect("UTF-8"),
                (true, false),
                std::future::pending(),
            )
            .await
        });

        assert_eq!(
            status,
            code_of(lore_base::error::InvalidArguments {
                reason: String::new()
            })
        );
    }

    /// `--abandon` is refused with `InvalidArguments` while `external-root` is missing, and while
    /// the root it names is available.
    #[test]
    #[serial]
    fn an_abandon_of_no_setting_or_an_available_root_is_refused() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-abandon-refused-");
        let global = global_data_dir(&settings);
        default_root_with_an_instance(&global);
        let target = settings.path().join("target");
        let abandon = || {
            lore::runtime().block_on(set_external_directory(
                globals(),
                target.to_str().expect("UTF-8"),
                (false, true),
                std::future::pending(),
            ))
        };
        let refused = code_of(lore_base::error::InvalidArguments {
            reason: String::new(),
        });

        assert_eq!(abandon(), refused, "no setting");
        let id = lore_revision::global::external_dir::setting::RootId::generate();
        lore::runtime().block_on(async {
            lore_revision::global::external_dir::marker::Marker {
                id,
                generation: std::num::NonZeroU64::MIN,
            }
            .save(&global.join("external"))
            .await
            .expect("the marker");
            lore_revision::global::external_dir::setting::Setting {
                path: String::new(),
                id,
                generation: std::num::NonZeroU64::MIN,
            }
            .save(&global)
            .await
            .expect("the setting");
        });
        assert_eq!(abandon(), refused, "an available root");
        assert!(!target.exists());
    }

    /// `--adopt` with `--abandon` is refused with `InvalidArguments`.
    #[test]
    #[serial]
    fn adopt_with_abandon_is_refused() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-both-");

        let status = lore::runtime().block_on(set_external_directory(
            globals(),
            settings.path().join("target").to_str().expect("UTF-8"),
            (true, true),
            std::future::pending(),
        ));

        assert_eq!(
            status,
            code_of(lore_base::error::InvalidArguments {
                reason: String::new()
            })
        );
    }

    /// A relative path resolves against the caller's working directory, and the root moves there,
    /// with no service running.
    #[test]
    #[serial]
    fn a_relative_target_resolves_against_the_caller() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-relative-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let caller = settings.path().join("caller");
        std::fs::create_dir(&caller).expect("the caller's directory");
        let at_caller = LoreGlobalArgs {
            working_directory: LoreString::from(caller.to_str().expect("UTF-8")),
            ..globals()
        };

        let status = lore::runtime().block_on(set_external_directory(
            at_caller,
            "moved",
            (false, false),
            std::future::pending(),
        ));

        assert_eq!(status, 0);
        assert!(caller.join("moved").join(&name).join("file").exists());
        assert!(
            !socket_is_accepting(),
            "no service was running, so none starts"
        );
    }

    /// A relative path that steps up resolves to a path with no `.` or `..` left, which the
    /// setting names.
    #[test]
    #[serial]
    fn a_relative_target_that_steps_up_is_set_without_its_steps() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-step-up-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let caller = settings.path().join("caller");
        std::fs::create_dir(&caller).expect("the caller's directory");
        let at_caller = LoreGlobalArgs {
            working_directory: LoreString::from(caller.to_str().expect("UTF-8")),
            ..globals()
        };

        let status = lore::runtime().block_on(set_external_directory(
            at_caller,
            &format!(
                "..{}.{}moved",
                std::path::MAIN_SEPARATOR,
                std::path::MAIN_SEPARATOR
            ),
            (false, false),
            std::future::pending(),
        ));

        assert_eq!(status, 0);
        let moved = settings.path().join("moved");
        assert!(moved.join(&name).join("file").exists());
        let setting = lore_revision::global::external_dir::setting::Setting::load(&global)
            .expect("read the setting")
            .expect("the setting");
        assert_eq!(setting.path, moved.display().to_string());
    }

    /// A cancel while the final switch waits for a held store undoes the move.
    #[test]
    #[serial]
    fn a_cancelled_set_external_directory_undoes_the_move() {
        lore_base::own_process!();
        use lore_revision::test_util::MoveStep;

        let settings = machine_settings("service-api-set-external-cancel-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let remote = "lore://set-external-directory.invalid/repository";
        let stores = settings.path().join("stores");
        let dot_lore = global.join("external").join(&name).join(".lore");
        std::fs::create_dir_all(&dot_lore).expect("the external directory's .lore");
        std::fs::write(
            dot_lore.join("config.toml"),
            format!(
                "remote_url = \"{remote}\"\n[shared_store_to_use]\nuse_shared_store = true\n\
                 shared_store_path = {stores:?}\n"
            ),
        )
        .expect("the config");
        let store = stores
            .join(lore_revision::shared_store::shared_store_subdir_for_remote(
                remote,
            ))
            .join(lore_revision::shared_store::SHARED_STORE_DIR);
        let lock_file = store.join("immutable").join("lock");
        std::fs::create_dir_all(store.join("immutable")).expect("the store");
        std::fs::create_dir_all(store.join("mutable")).expect("the store");
        let target = settings.path().join("target");

        let status = lore::runtime().block_on(async {
            let (reached, mut steps) = tokio::sync::mpsc::unbounded_channel::<(
                MoveStep,
                tokio::sync::oneshot::Sender<bool>,
            )>();
            let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
            let answering = tokio::spawn(async move {
                let mut held = None;
                let mut cancel = Some(cancel);
                while let Some((step, answer)) = steps.recv().await {
                    if step
                        == MoveStep::Phase(
                            lore_revision::global::external_dir::record::MovePhase::Identify,
                        )
                    {
                        held = lore_base::fs::lock::FSLock::try_acquire_exact_path(&lock_file)
                            .await
                            .expect("look at the flock");
                        assert!(held.is_some(), "the store is free to hold");
                        if let Some(cancel) = cancel.take() {
                            let _ = cancel.send(());
                        }
                    }
                    let _ = answer.send(true);
                }
                drop(held);
            });
            let status = lore_revision::test_util::step_moves(
                reached,
                set_external_directory(
                    globals(),
                    target.to_str().expect("UTF-8"),
                    (false, false),
                    async {
                        let _ = cancelled.await;
                    },
                ),
            )
            .await;
            answering.abort();
            status
        });

        assert_eq!(status, Cancelled.ffi_code(), "the cancelled move fails");
        assert!(!target.exists());
        assert!(!global.join("external.move").exists());
        assert!(global.join("external").join(name).join("file").exists());
    }

    /// The move of the external root `lore_service_set_external_directory` makes to `target`, or
    /// with `adopt` or `abandon` its adopt or abandon of `target`, carrying `token`, with its
    /// status.
    async fn set_external_directory_with_token(
        target: &std::path::Path,
        (adopt, abandon): (bool, bool),
        token: u32,
    ) -> i32 {
        lore::service::set_external_directory(
            LoreGlobalArgs {
                cancel_token: token,
                ..globals()
            },
            lore::service::LoreServiceSetExternalDirectoryArgs {
                path: LoreString::from(target.to_str().expect("UTF-8")),
                adopt: u8::from(adopt),
                abandon: u8::from(abandon),
            },
            lore_revision::event::convert_event_callback(no_callback()),
        )
        .await
    }

    /// Asserts that the external root of `global` is where it was, at its default location with
    /// the external directory `name`, and that nothing is at `target` or recorded as a move.
    fn assert_root_unmoved(global: &std::path::Path, name: &str, target: &std::path::Path) {
        assert!(!target.exists(), "nothing at the target");
        assert!(!global.join("external.move").exists(), "no move recorded");
        assert_eq!(
            lore_revision::global::external_dir::resolve::resolve_in(global.to_path_buf())
                .availability,
            lore_revision::global::external_dir::resolve::Availability::Available(
                global.join("external")
            ),
            "the root is where it was"
        );
        assert!(
            global.join("external").join(name).join("file").exists(),
            "the root keeps its files"
        );
    }

    /// The C API's move of an external root that uses no shared store stops at each place it
    /// checks, before it stops the service and in the move before its final switch, with nothing
    /// changed, and the same move made again with no token moves the root.
    #[test]
    fn set_external_directory_stops_at_each_check_with_nothing_changed() {
        lore_base::own_process!();
        use lore_base::cancellation::test_util::end_sweep;
        use lore_base::cancellation::test_util::start_sweep;
        use lore_base::cancellation::test_util::start_sweep_at;

        let token = lore::cancel::create();
        let within = lore::cancel::find(token).expect("the token exists");
        let counted = {
            let settings = machine_settings("service-api-set-external-sweep-");
            let global = global_data_dir(&settings);
            let name = default_root_with_an_instance(&global);
            let target = settings.path().join("target");
            let counting = start_sweep(&within, 0);
            let status = lore::runtime().block_on(set_external_directory_with_token(
                &target,
                (false, false),
                token,
            ));
            end_sweep(&counting);
            assert_eq!(status, 0, "the counted move succeeds");
            assert!(target.join(&name).join("file").exists(), "the root moved");
            counting.sites()
        };
        let mut sites: Vec<_> = counted.clone();
        sites.sort_by_key(|site| site.to_string());
        sites.dedup_by_key(|site| site.to_string());
        assert_eq!(
            sites
                .iter()
                .map(|site| site.file().replace('\\', "/"))
                .collect::<Vec<_>>(),
            [
                vec!["lore-revision/src/global/external_dir/moving.rs"; 2],
                vec!["lore/src/service/set_external_directory.rs"; 3],
            ]
            .concat(),
            "the move checks where it is documented to: {counted:?}"
        );
        for site in sites {
            let settings = machine_settings("service-api-set-external-sweep-");
            let global = global_data_dir(&settings);
            let name = default_root_with_an_instance(&global);
            let target = settings.path().join("target");
            let sweep = start_sweep_at(&within, site);
            let status = lore::runtime().block_on(set_external_directory_with_token(
                &target,
                (false, false),
                token,
            ));
            end_sweep(&sweep);
            assert_eq!(sweep.stopped_at(), Some(site), "stopped at {site}");
            assert_eq!(status, Cancelled.ffi_code(), "stopped at {site}");
            assert_root_unmoved(&global, &name, &target);
            let again = lore::runtime().block_on(set_external_directory_with_token(
                &target,
                (false, false),
                0,
            ));
            assert_eq!(again, 0, "the move made again after a stop at {site}");
            assert!(target.join(&name).join("file").exists(), "the root moved");
        }
        lore::cancel::destroy(token);
    }

    /// Runs the C API's move of the external root to `target`, or with `adopt` or
    /// `abandon` its adopt or abandon of `target`, carrying `token`, cancelling the token where it
    /// reaches `at`.
    fn set_external_directory_cancelled_at(
        target: &std::path::Path,
        (adopt, abandon): (bool, bool),
        token: u32,
        at: lore_revision::test_util::MoveStep,
    ) -> i32 {
        lore::runtime().block_on(async {
            let (reached, mut steps) = tokio::sync::mpsc::unbounded_channel::<(
                lore_revision::test_util::MoveStep,
                tokio::sync::oneshot::Sender<bool>,
            )>();
            let answering = tokio::spawn(async move {
                while let Some((step, answer)) = steps.recv().await {
                    if step == at {
                        lore::cancel::cancel(token);
                    }
                    let _ = answer.send(true);
                }
            });
            let status = lore_revision::test_util::step_moves(
                reached,
                set_external_directory_with_token(target, (adopt, abandon), token),
            )
            .await;
            answering.abort();
            status
        })
    }

    /// A cancel during the copy of the C API's move of the external root stops the copy and
    /// undoes the move: the root stays where it was, and the call completes as cancelled.
    #[test]
    fn set_external_directory_cancelled_during_the_copy_undoes_the_move() {
        lore_base::own_process!();
        use lore_revision::global::external_dir::record::MovePhase;
        use lore_revision::test_util::MoveOverride;
        use lore_revision::test_util::MoveStep;

        let settings = machine_settings("service-api-set-external-copy-cancel-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let target = settings.path().join("target");
        let _copying = lore_revision::test_util::override_moves(&global, MoveOverride::CopyHeld);
        let token = lore::cancel::create();

        let status = set_external_directory_cancelled_at(
            &target,
            (false, false),
            token,
            MoveStep::Phase(MovePhase::Copy),
        );
        lore::cancel::destroy(token);

        assert_eq!(status, Cancelled.ffi_code());
        assert_root_unmoved(&global, &name, &target);
    }

    /// A cancel made once the C API's move of an external root that uses no shared store has taken
    /// the locks of its final switch undoes the move: the root stays where it was, and the call
    /// completes as cancelled.
    #[test]
    fn set_external_directory_cancelled_as_its_final_switch_begins_undoes_the_move() {
        lore_base::own_process!();
        use lore_revision::test_util::MoveStep;

        let settings = machine_settings("service-api-set-external-switch-locked-cancel-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let target = settings.path().join("target");
        let token = lore::cancel::create();

        let status = set_external_directory_cancelled_at(
            &target,
            (false, false),
            token,
            MoveStep::SwitchLocked,
        );
        lore::cancel::destroy(token);

        assert_eq!(status, Cancelled.ffi_code());
        assert_root_unmoved(&global, &name, &target);
    }

    /// A cancel once the C API's move of the external root reaches its final switch lets the move
    /// finish, and the call reports success.
    #[test]
    fn set_external_directory_cancelled_in_the_final_switch_finishes() {
        lore_base::own_process!();
        use lore_revision::global::external_dir::record::MovePhase;
        use lore_revision::test_util::MoveStep;

        let settings = machine_settings("service-api-set-external-switch-cancel-");
        let global = global_data_dir(&settings);
        let name = default_root_with_an_instance(&global);
        let target = settings.path().join("target");
        let token = lore::cancel::create();

        let status = set_external_directory_cancelled_at(
            &target,
            (false, false),
            token,
            MoveStep::Phase(MovePhase::Switch),
        );
        lore::cancel::destroy(token);

        assert_eq!(status, 0, "the move finishes");
        assert!(target.join(&name).join("file").exists(), "the root moved");
        assert!(!global.join("external.move").exists(), "no move recorded");
    }

    /// A cancel made once the C API's abandon of an unavailable external root is ready to write
    /// fails it: the call completes as cancelled, with no move recorded, the setting as it was and
    /// nothing at its target, and the abandon made again with no token points the setting at the
    /// target.
    #[test]
    fn set_external_directory_abandon_cancelled_before_it_writes_changes_nothing() {
        lore_base::own_process!();
        use lore_revision::global::external_dir::setting::Setting;
        use lore_revision::test_util::MoveStep;

        let settings = machine_settings("service-api-set-external-abandon-cancel-");
        let global = global_data_dir(&settings);
        default_root_with_an_instance(&global);
        let root = settings.path().join("root");
        let moved =
            lore::runtime().block_on(set_external_directory_with_token(&root, (false, false), 0));
        assert_eq!(moved, 0, "the first move");
        std::fs::rename(&root, settings.path().join("away")).expect("lose the volume");
        let setting = Setting::load(&global).expect("read the setting");
        let target = settings.path().join("new");
        let token = lore::cancel::create();

        let status = set_external_directory_cancelled_at(
            &target,
            (false, true),
            token,
            MoveStep::TakeoverLocked,
        );
        lore::cancel::destroy(token);

        assert_eq!(status, Cancelled.ffi_code());
        assert!(!global.join("external.move").exists(), "no move recorded");
        assert_eq!(
            Setting::load(&global).expect("read the setting"),
            setting,
            "the setting as it was"
        );
        assert!(!target.exists(), "nothing at the target");
        let again =
            lore::runtime().block_on(set_external_directory_with_token(&target, (false, true), 0));
        assert_eq!(again, 0, "the abandon made again");
        assert_eq!(
            Setting::load(&global)
                .expect("read the setting")
                .expect("the setting")
                .path,
            target.display().to_string()
        );
    }

    /// On Windows, with no service running, the configured service executable is probed, and one
    /// that doesn't run the command's subcommand refuses the move, in a dry run too.
    #[cfg(target_os = "windows")]
    #[test]
    #[serial]
    fn a_configured_executable_without_the_subcommand_refuses_the_move() {
        lore_base::own_process!();
        let settings = machine_settings("service-api-set-external-probe-");
        let global = global_data_dir(&settings);
        default_root_with_an_instance(&global);
        let system_root = std::env::var("SystemRoot").expect("SystemRoot");
        let older = std::path::Path::new(&system_root)
            .join("System32")
            .join("whoami.exe");
        // Safety: the test runs alone in its process, and the runtime is not reading the
        // environment concurrently.
        unsafe { std::env::set_var(EXECUTABLE_VAR, &older) };
        let dry_run = LoreGlobalArgs {
            dry_run: 1,
            ..globals()
        };

        let status = lore::runtime().block_on(set_external_directory(
            dry_run,
            settings.path().join("target").to_str().expect("UTF-8"),
            (false, false),
            std::future::pending(),
        ));
        // Safety: as above.
        unsafe { std::env::remove_var(EXECUTABLE_VAR) };

        assert_ne!(status, 0, "an executable without the subcommand is refused");
    }
}
