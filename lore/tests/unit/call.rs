// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::error::RepositoryNotFound;
use lore_revision::repository::RepositoryError;

pub(crate) mod test_support;

use std::sync::Mutex;

use lore::call::*;
use lore_base::error::NotFound;
use lore_error_set::Location;
use lore_error_set::prelude::*;
use lore_revision::interface::LoreGlobalArgs;
use test_support::completes;
use test_support::recording_callback;
use test_support::take_recorded;

// A concrete `#[error_set]` error for the wrapper closures. Its `NotFound`
// variant wraps `lore_base::error::NotFound`, which carries error code 79, so
// the failure path has a known non-internal code to assert against.
#[error_set]
enum SampleError {
    NotFound,
}

#[tokio::test]
async fn failing_op_completes_with_error_code() {
    let (sink, callback) = recording_callback();
    let status = no_repository_call(
        LoreGlobalArgs::default(),
        callback,
        (),
        "failing_op",
        |()| async move { Err::<(), SampleError>(NotFound.into()) },
    )
    .await;

    let events = take_recorded(&sink);

    // Exactly one `Complete` event.
    let completes = completes(&events);
    assert_eq!(completes.len(), 1, "exactly one Complete event");

    // The status holds the error code (79 for `NotFound`) and the detail is
    // populated with that code and the error's message.
    let data = &completes[0];
    let expected_code = SampleError::from(NotFound).ffi_code();
    // The synchronous return equals the error code, matching `Complete.status`.
    assert_eq!(status, expected_code);
    assert_eq!(data.status, expected_code);
    assert_eq!(data.error.error_code, expected_code);
    assert_eq!(
        data.error.message.as_str(),
        SampleError::from(NotFound).to_string()
    );
}

#[tokio::test]
async fn succeeding_op_completes_with_status_zero_and_empty_detail() {
    let (sink, callback) = recording_callback();
    let status = no_repository_call(
        LoreGlobalArgs::default(),
        callback,
        (),
        "succeeding_op",
        |()| async move { Ok::<(), SampleError>(()) },
    )
    .await;

    assert_eq!(status, 0);

    let events = take_recorded(&sink);
    let completes = completes(&events);
    assert_eq!(completes.len(), 1, "exactly one Complete event");

    let data = &completes[0];
    assert_eq!(data.status, 0);
    assert_eq!(data.error.error_code, 0);
    assert!(data.error.message.is_empty());
    assert!(data.error.trace_locations.is_empty());
}

#[tokio::test]
async fn missing_repository_completes_with_real_ffi_code() {
    // A path with no repository fails in `prepare_repository_call` before
    // any command runs. The failure must report the real
    // repository-not-found error code (45), not the old flat `1`.
    let temp = std::env::temp_dir().join(format!(
        "lore-missing-repo-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let globals = LoreGlobalArgs {
        repository_path: temp.display().to_string().into(),
        ..LoreGlobalArgs::default()
    };

    let (sink, callback) = recording_callback();
    let status = repository_call_read(
        globals,
        callback,
        (),
        "missing_repo",
        |_repo, ()| async move { Ok::<(), SampleError>(()) },
    )
    .await;

    let events = take_recorded(&sink);
    let completes = completes(&events);
    assert_eq!(completes.len(), 1, "exactly one Complete event");

    let expected_code = RepositoryError::from(RepositoryNotFound {
        repository: temp.display().to_string(),
    })
    .ffi_code();
    assert_ne!(expected_code, 1, "must report a real code, not the flat 1");
    assert_ne!(expected_code, 0);

    let data = &completes[0];
    // status, the synchronous return, and the detail all carry the real code.
    assert_eq!(status, expected_code);
    assert_eq!(data.status, expected_code);
    assert_eq!(data.error.error_code, expected_code);
    assert!(
        !data.error.message.is_empty(),
        "the detail must carry the error message"
    );
}

#[tokio::test]
async fn failing_op_lets_consumer_read_trace_locations() {
    let (sink, callback) = recording_callback();
    let _status = no_repository_call(
        LoreGlobalArgs::default(),
        callback,
        (),
        "trace_op",
        |()| async move {
            // Add a known trace entry so the consumer can read it back from
            // the `Complete` detail.
            let mut err: SampleError = NotFound.into();
            err.push_trace(Location::with_context(
                "src/trace_op.rs",
                7,
                3,
                std::sync::Arc::from("running trace op"),
            ));
            Err::<(), SampleError>(err)
        },
    )
    .await;

    let events = take_recorded(&sink);
    let data = completes(&events)
        .into_iter()
        .next()
        .expect("a Complete event must be emitted");

    // The pushed location is reconstructable from the trace; with
    // `track-locations` on, the `From` conversion prepends its own caller
    // location, so the entry we pushed is the last one.
    let locations = data.error.trace_locations.as_slice();
    assert!(
        !locations.is_empty(),
        "trace must carry at least one location"
    );
    let last = locations.last().unwrap();
    assert_eq!(last.file.as_str(), "src/trace_op.rs");
    assert_eq!(last.line, 7);
    assert_eq!(last.column, 3);
    assert_eq!(last.context.as_str(), "running trace op");
}

/// A new local repository at `root`, as `lore repository create` leaves it.
pub(crate) async fn new_local_repository(root: &std::path::Path) {
    lore_base::runtime::LORE_CONTEXT
        .scope(setup_execution(LoreGlobalArgs::default(), None), async {
            let token = lore_revision::repository::RepositoryWriteToken::acquire(root).await;
            lore_revision::repository::create_local(
                root,
                &token,
                lore_revision::lore::RepositoryId::from(uuid::Uuid::now_v7()),
                lore_base::types::Context::from(uuid::Uuid::now_v7()),
                lore_revision::branch::DEFAULT_DEFAULT_NAME.to_string(),
                lore_revision::repository::RepositoryConfig::default(),
                false,
            )
            .await
            .expect("create a repository");
        })
        .await;
}

fn globals_at(root: &std::path::Path) -> LoreGlobalArgs {
    LoreGlobalArgs {
        repository_path: root.display().to_string().into(),
        ..LoreGlobalArgs::default()
    }
}

/// A plan that answers `None` ends the call with status 0, running neither the command nor the
/// finish.
#[tokio::test]
async fn an_exclusive_call_whose_plan_answers_none_succeeds_without_running_command_or_finish() {
    let root = lore_base::test_util::TempDir::new("lore-call-exclusive-none-");
    new_local_repository(&root).await;
    let ran = Arc::new(Mutex::new(Vec::new()));
    let (command_ran, finish_ran) = (ran.clone(), ran.clone());

    let status = repository_call_exclusive_planned(
        globals_at(&root),
        None,
        (),
        "exclusive_none",
        |_repository, ()| async move { Ok::<Option<()>, SampleError>(None) },
        async move |_repository, _token, _plan: &()| {
            command_ran.lock().unwrap().push("command");
            Ok::<(), SampleError>(())
        },
        move |()| async move { finish_ran.lock().unwrap().push("finish") },
    )
    .await;

    assert_eq!(status, 0);
    assert!(ran.lock().unwrap().is_empty());
}

/// A plan that fails ends the call with its error code, running neither the command nor the
/// finish, as there is no plan to finish.
#[tokio::test]
async fn an_exclusive_call_whose_plan_fails_reports_its_code_without_command_or_finish() {
    let root = lore_base::test_util::TempDir::new("lore-call-exclusive-plan-fails-");
    new_local_repository(&root).await;
    let ran = Arc::new(Mutex::new(Vec::new()));
    let (command_ran, finish_ran) = (ran.clone(), ran.clone());

    let status = repository_call_exclusive_planned(
        globals_at(&root),
        None,
        (),
        "exclusive_plan_fails",
        |_repository, ()| async move { Err::<Option<()>, SampleError>(NotFound.into()) },
        async move |_repository, _token, _plan: &()| {
            command_ran.lock().unwrap().push("command");
            Ok::<(), SampleError>(())
        },
        move |()| async move { finish_ran.lock().unwrap().push("finish") },
    )
    .await;

    assert_eq!(status, SampleError::from(NotFound).ffi_code());
    assert!(ran.lock().unwrap().is_empty());
}

/// The finish runs after the command whether the command succeeds or fails, without the write
/// token, and the call reports the command's error code.
#[tokio::test]
async fn an_exclusive_call_finishes_after_its_command_whatever_it_returns() {
    for fails in [false, true] {
        let root = lore_base::test_util::TempDir::new("lore-call-exclusive-finish-");
        new_local_repository(&root).await;
        let ran = Arc::new(Mutex::new(Vec::new()));
        let (command_ran, finish_ran) = (ran.clone(), ran.clone());
        let token_path = root.to_path_buf();

        let status = repository_call_exclusive_planned(
            globals_at(&root),
            None,
            (),
            "exclusive_finish",
            |_repository, ()| async move { Ok::<Option<u32>, SampleError>(Some(7)) },
            async move |_repository, _token, plan: &u32| {
                assert_eq!(*plan, 7);
                command_ran.lock().unwrap().push("command");
                if fails {
                    Err(SampleError::from(NotFound))
                } else {
                    Ok(())
                }
            },
            move |plan| async move {
                assert_eq!(plan, 7);
                // The write token is free by the time the finish runs, but for the flush that ends
                // the command, which the timeout outlasts.
                let token = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    lore_revision::repository::RepositoryWriteToken::acquire(&token_path),
                )
                .await;
                finish_ran.lock().unwrap().push(if token.is_ok() {
                    "finish"
                } else {
                    "finish while the write token was held"
                });
            },
        )
        .await;

        let expected = if fails {
            SampleError::from(NotFound).ffi_code()
        } else {
            0
        };
        assert_eq!(status, expected, "fails: {fails}");
        assert_eq!(
            *ran.lock().unwrap(),
            vec!["command", "finish"],
            "fails: {fails}"
        );
    }
}

/// A read command on the same instance in the same process, which takes no write token, waits
/// until an exclusive command is done, rather than sharing its hold of the lock.
#[tokio::test]
async fn a_read_call_waits_for_an_exclusive_call_on_the_same_instance() {
    let root = lore_base::test_util::TempDir::new("lore-call-exclusive-wait-");
    new_local_repository(&root).await;
    let order = Arc::new(Mutex::new(Vec::new()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());

    let exclusive = {
        let (order, release, globals) = (order.clone(), release.clone(), globals_at(&root));
        lore_base::lore_spawn!(async move {
            repository_call_exclusive_planned(
                globals,
                None,
                (),
                "exclusive_holder",
                |_repository, ()| async move { Ok::<Option<()>, SampleError>(Some(())) },
                async move |_repository, _token, _plan: &()| {
                    let _ = started_tx.send(());
                    release.notified().await;
                    order.lock().unwrap().push("exclusive");
                    Ok::<(), SampleError>(())
                },
                |()| async {},
            )
            .await
        })
    };
    started_rx.await.expect("the exclusive command starts");
    let read = {
        let (order, globals) = (order.clone(), globals_at(&root));
        lore_base::lore_spawn!(async move {
            repository_call_read(globals, None, (), "waiting_reader", |_r, ()| async move {
                order.lock().unwrap().push("read");
                Ok::<(), SampleError>(())
            })
            .await
        })
    };
    // Long enough for a read that did not wait to have run. A wait cannot be polled for, since
    // it is the absence of progress.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(order.lock().unwrap().is_empty(), "the read waits");

    release.notify_one();
    assert_eq!(exclusive.await.expect("join"), 0);
    assert_eq!(read.await.expect("join"), 0);
    assert_eq!(*order.lock().unwrap(), vec!["exclusive", "read"]);
}

/// The finish runs where the instance cannot be opened for the command, which then never runs,
/// without the write token, and the call reports the open's failure.
#[tokio::test]
async fn an_exclusive_call_finishes_where_the_instance_cannot_be_opened() {
    let root = lore_base::test_util::TempDir::new("lore-call-exclusive-unopenable-");
    new_local_repository(&root).await;
    let ran = Arc::new(Mutex::new(Vec::new()));
    let (command_ran, finish_ran) = (ran.clone(), ran.clone());
    let dot = root.join(".lore");
    let token_path = root.to_path_buf();

    let status = repository_call_exclusive_planned(
        globals_at(&root),
        None,
        (),
        "exclusive_unopenable",
        move |_repository, ()| async move {
            // Unopenable from here on: the instance has no repository ID.
            std::fs::remove_file(dot.join("id")).expect("remove the repository ID");
            Ok::<Option<()>, SampleError>(Some(()))
        },
        async move |_repository, _token, _plan: &()| {
            command_ran.lock().unwrap().push("command");
            Ok::<(), SampleError>(())
        },
        move |()| async move {
            // The write token is free by the time the finish runs.
            let token = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                lore_revision::repository::RepositoryWriteToken::acquire(&token_path),
            )
            .await;
            finish_ran.lock().unwrap().push(if token.is_ok() {
                "finish"
            } else {
                "finish while the write token was held"
            });
        },
    )
    .await;

    assert_eq!(
        status, -1,
        "the open fails as internal, with no repository ID to read"
    );
    assert_eq!(*ran.lock().unwrap(), vec!["finish"]);
}

/// An instance whose instance file is missing is planned for: the call first recovers its ID as a
/// write command does, so the plan, which opens the instance without its stores, gets it.
#[tokio::test]
async fn an_exclusive_call_plans_for_an_instance_missing_its_instance_file() {
    let root = lore_base::test_util::TempDir::new("lore-call-exclusive-no-instance-file-");
    new_local_repository(&root).await;
    std::fs::remove_file(root.join(".lore").join("instance")).expect("remove the instance file");
    let planned = Arc::new(Mutex::new(None));
    let seen = planned.clone();

    let status = repository_call_exclusive_planned(
        globals_at(&root),
        None,
        (),
        "exclusive_no_instance_file",
        move |repository, ()| async move {
            *seen.lock().unwrap() = Some(repository.instance_id);
            Ok::<Option<()>, SampleError>(None)
        },
        async move |_repository, _token, _plan: &()| Ok::<(), SampleError>(()),
        move |()| async move {},
    )
    .await;

    assert_eq!(status, 0);
    let planned = planned.lock().unwrap().expect("the plan runs");
    assert!(!planned.is_zero(), "the plan sees the recovered ID");
    assert!(root.join(".lore").join("instance").is_file());
}

/// A repository call at a path inside a FUSE mount whose external directory can't be examined
/// fails before any command runs, delivering one `Complete` that carries the error, for a read
/// call and a write call alike. The instance's external directory, in the binary's sandbox, has
/// mode `0o000`, so its lookup fails with a permission error and touches no other test's.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_call_inside_a_mount_with_an_unknown_external_directory_completes_with_its_error() {
    use std::os::unix::fs::PermissionsExt;

    use lore_revision::fs::fuse::discover::test_util::fuse_lore_entry;
    use lore_revision::fs::fuse::discover::test_util::plant_table;
    use lore_revision::instance::InstanceId;

    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let instance_id = InstanceId::generate();
    let external = lore_revision::global::get_global_data_dir()
        .expect("the sandbox's global data directory")
        .join("external")
        .join(instance_id.text_encoding());
    std::fs::create_dir_all(&external).expect("make the external directory");
    std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o000))
        .expect("make it unreadable");
    let mount = lore_base::test_util::TempDir::new("lore-call-unknown-external-");
    let _planted = plant_table(mount.path(), fuse_lore_entry(mount.path(), instance_id));
    let globals = || LoreGlobalArgs {
        repository_path: mount.path().join("sub").display().to_string().into(),
        ..LoreGlobalArgs::default()
    };

    let (read_sink, read_callback) = recording_callback();
    let read = repository_call_read(
        globals(),
        read_callback,
        (),
        "unknown_read",
        |_, ()| async { Ok::<(), SampleError>(()) },
    )
    .await;
    let (write_sink, write_callback) = recording_callback();
    let write = repository_call_write(
        globals(),
        write_callback,
        (),
        "unknown_write",
        |_, _, ()| async { Ok::<(), SampleError>(()) },
    )
    .await;

    std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o700))
        .expect("make it readable again");
    std::fs::remove_dir(&external).expect("remove the external directory");
    for (status, sink) in [(read, read_sink), (write, write_sink)] {
        let events = take_recorded(&sink);
        let completes = completes(&events);
        assert_eq!(completes.len(), 1, "exactly one Complete event");
        assert_eq!(
            status, -1,
            "the lookup's internal error, not a missing repository"
        );
        assert_eq!(completes[0].status, status);
        assert_eq!(completes[0].error.error_code, status);
    }
}

/// Stores a fragment in `repository`'s immutable store, which its next flush writes.
async fn store_a_fragment(repository: &lore_revision::repository::RepositoryContext) {
    let payload = bytes::Bytes::from_static(b"a payload the call's flush syncs");
    let address = lore_base::types::Address {
        hash: lore_storage::hash::hash_slice(&payload),
        context: lore_base::types::Context::default(),
    };
    let fragment = lore_base::types::Fragment {
        flags: 0,
        size_payload: payload.len() as u32,
        size_content: payload.len() as u64,
    };
    repository
        .immutable_store()
        .put(repository.id, address, fragment, Some(payload), false)
        .await
        .expect("the fragment is stored");
}

/// Stores a fragment in `repository`'s immutable store, and makes the next packfile sync on this
/// thread fail, so the flush that writes the fragment fails.
async fn store_a_fragment_whose_sync_fails(
    repository: &lore_revision::repository::RepositoryContext,
) -> Result<(), SampleError> {
    store_a_fragment(repository).await;
    lore_storage::test_util::fail_packfile_syncs(1);
    Ok(())
}

/// Stores a fragment in `repository`'s immutable store and fails with `NotFound`, after making
/// the next packfile sync on this thread fail where `flush_fails`.
async fn fail_after_storing_a_fragment(
    repository: &lore_revision::repository::RepositoryContext,
    flush_fails: bool,
) -> Result<(), SampleError> {
    store_a_fragment(repository).await;
    if flush_fails {
        lore_storage::test_util::fail_packfile_syncs(1);
    }
    Err(NotFound.into())
}

/// A read, write or planned exclusive call with `no_background_flush` writes what it held back
/// before it completes, and completes with that write's error when it fails. Without the option
/// the same failure, in the flush that follows the call, leaves the call's result alone.
#[tokio::test]
async fn a_call_holding_back_its_index_writes_fails_when_their_write_fails() {
    for held in [true, false] {
        for wrapper in ["read", "write", "exclusive"] {
            let root = lore_base::test_util::TempDir::new("lore-call-held-back-");
            new_local_repository(&root).await;
            let globals = LoreGlobalArgs {
                no_background_flush: u8::from(held),
                sync_data: 1,
                ..globals_at(&root)
            };

            let status =
                match wrapper {
                    "read" => {
                        repository_call_read(
                            globals,
                            None,
                            (),
                            "held_back",
                            |repository, ()| async move {
                                store_a_fragment_whose_sync_fails(&repository).await
                            },
                        )
                        .await
                    }
                    "write" => {
                        repository_call_write(
                            globals,
                            None,
                            (),
                            "held_back",
                            |repository, _token, ()| async move {
                                store_a_fragment_whose_sync_fails(&repository).await
                            },
                        )
                        .await
                    }
                    _ => repository_call_exclusive_planned(
                        globals,
                        None,
                        (),
                        "held_back",
                        |_repository, ()| async move { Ok::<Option<()>, SampleError>(Some(())) },
                        async move |repository, _token, _plan: &()| {
                            store_a_fragment_whose_sync_fails(&repository).await
                        },
                        move |()| async move {},
                    )
                    .await,
                };

            assert_eq!(
                status != 0,
                held,
                "{wrapper} call, held {held}: the call's status {status}"
            );
            lore_storage::test_util::fail_packfile_syncs(0);
        }
    }
}

/// Runs a `wrapper` call, read, write or planned exclusive, with `no_background_flush`, whose
/// command fails after storing a fragment, and checks that the call writes what it held back
/// before it completes, and completes with the command's error. Where `flush_fails`, that write
/// fails, which the check sees in the packfile sync it failed. The flush is held at its packfile
/// sync for long enough for a call that did not wait for it to complete meanwhile: a wait cannot
/// be polled for, since it is the absence of progress. Each case runs in a test of its own, as the
/// storage test points it arms are the thread's, and the flush a call leaves to run after it
/// could take those of a later case.
async fn assert_a_failing_holding_call_writes_before_completing(wrapper: &str, flush_fails: bool) {
    let root = lore_base::test_util::TempDir::new("lore-call-held-back-failed-command-");
    new_local_repository(&root).await;
    let globals = LoreGlobalArgs {
        no_background_flush: 1,
        sync_data: 1,
        ..globals_at(&root)
    };
    let order = Arc::new(Mutex::new(Vec::new()));
    let completed = order.clone();
    let callback: lore::interface::LoreEventCallback =
        Some(Box::new(move |event: &lore_revision::event::LoreEvent| {
            if matches!(event, lore_revision::event::LoreEvent::Complete(_)) {
                completed.lock().unwrap().push("complete");
            }
        }));
    let pause = lore_storage::test_util::pause_at(lore_storage::test_util::PausePoint::Syncing);

    let call = async {
        match wrapper {
            "read" => {
                repository_call_read(
                    globals,
                    callback,
                    (),
                    "held_back_failed_command",
                    |repository, ()| async move {
                        fail_after_storing_a_fragment(&repository, flush_fails).await
                    },
                )
                .await
            }
            "write" => {
                repository_call_write(
                    globals,
                    callback,
                    (),
                    "held_back_failed_command",
                    |repository, _token, ()| async move {
                        fail_after_storing_a_fragment(&repository, flush_fails).await
                    },
                )
                .await
            }
            _ => {
                repository_call_exclusive_planned(
                    globals,
                    callback,
                    (),
                    "held_back_failed_command",
                    |_repository, ()| async move { Ok::<Option<()>, SampleError>(Some(())) },
                    async move |repository, _token, _plan: &()| {
                        fail_after_storing_a_fragment(&repository, flush_fails).await
                    },
                    move |()| async move {},
                )
                .await
            }
        }
    };
    let flush = async {
        let reached =
            tokio::time::timeout(std::time::Duration::from_secs(10), pause.reached.notified())
                .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if reached.is_ok() {
            order.lock().unwrap().push("flush");
        }
        pause.resume.notify_one();
    };
    let (status, ()) = tokio::join!(call, flush);

    assert_eq!(
        *order.lock().unwrap(),
        vec!["flush", "complete"],
        "{wrapper} call, flush fails {flush_fails}"
    );
    assert_eq!(
        status,
        SampleError::from(NotFound).ffi_code(),
        "{wrapper} call, flush fails {flush_fails}"
    );
    if flush_fails {
        assert_eq!(
            lore_storage::test_util::packfile_sync_failures_left(),
            0,
            "{wrapper} call: the write held back fails"
        );
    }
}

/// As [`assert_a_failing_holding_call_writes_before_completing`] describes, for a read call.
#[tokio::test]
async fn a_failing_read_call_writes_what_it_held_back_before_completing() {
    assert_a_failing_holding_call_writes_before_completing("read", false).await;
}

/// As [`assert_a_failing_holding_call_writes_before_completing`] describes, for a read call whose
/// held-back write fails.
#[tokio::test]
async fn a_failing_read_call_reports_its_error_when_its_held_back_write_fails() {
    assert_a_failing_holding_call_writes_before_completing("read", true).await;
}

/// As [`assert_a_failing_holding_call_writes_before_completing`] describes, for a write call.
#[tokio::test]
async fn a_failing_write_call_writes_what_it_held_back_before_completing() {
    assert_a_failing_holding_call_writes_before_completing("write", false).await;
}

/// As [`assert_a_failing_holding_call_writes_before_completing`] describes, for a write call whose
/// held-back write fails.
#[tokio::test]
async fn a_failing_write_call_reports_its_error_when_its_held_back_write_fails() {
    assert_a_failing_holding_call_writes_before_completing("write", true).await;
}

/// As [`assert_a_failing_holding_call_writes_before_completing`] describes, for a planned
/// exclusive call.
#[tokio::test]
async fn a_failing_planned_exclusive_call_writes_what_it_held_back_before_completing() {
    assert_a_failing_holding_call_writes_before_completing("exclusive", false).await;
}

/// As [`assert_a_failing_holding_call_writes_before_completing`] describes, for a planned
/// exclusive call whose held-back write fails.
#[tokio::test]
async fn a_failing_planned_exclusive_call_reports_its_error_when_its_held_back_write_fails() {
    assert_a_failing_holding_call_writes_before_completing("exclusive", true).await;
}

/// `globals_at(root)` with `no_block`.
fn no_block_globals_at(root: &std::path::Path) -> LoreGlobalArgs {
    LoreGlobalArgs {
        no_block: 1,
        ..globals_at(root)
    }
}

/// The code a call made with `no_block` completes with where the instance is busy.
fn would_block() -> i32 {
    lore_base::error::LoreErrorCode::WouldBlock as i32
}

/// The status `call` completes with, bounded by five seconds, and the events it sent, checking
/// that the status agrees with the code of its one `Complete` event.
async fn completes_promptly(
    sink: &Mutex<Vec<lore_revision::event::LoreEvent>>,
    call: impl std::future::Future<Output = i32>,
) -> (i32, test_support::Recorded) {
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), call)
        .await
        .expect("the call completes without waiting");
    let events = take_recorded(sink);
    let completes = completes(&events);
    assert_eq!(completes.len(), 1, "exactly one Complete event: {events:?}");
    assert_eq!(completes[0].status, status);
    assert_eq!(completes[0].error.error_code, status);
    (status, events)
}

/// Takes the lock of the immutable store in the Lore directory of the instance at `root` through a
/// lock file of the test's own, as another process takes it, once whatever holds it lets go.
pub(crate) async fn hold_immutable_store_elsewhere(
    root: &std::path::Path,
) -> lore_base::fs::lock::FSLock {
    hold_immutable_store_in_elsewhere(&root.join(".lore")).await
}

/// [`hold_immutable_store_elsewhere`] for the immutable store `directory` holds, the Lore
/// directory of an instance or a shared store's directory.
pub(crate) async fn hold_immutable_store_in_elsewhere(
    directory: &std::path::Path,
) -> lore_base::fs::lock::FSLock {
    let lock = directory.join("immutable").join("lock");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        lore_base::fs::lock::FSLock::acquire_exact_path(&lock),
    )
    .await
    .expect("the instance's creation lets the store go")
    .expect("takes the store's lock")
}

/// A write call made with `no_block`, on an instance whose write token another command of
/// the process holds, completes with `WouldBlock` at once rather than waiting, without running its
/// command.
#[tokio::test]
async fn a_no_block_write_completes_with_would_block_while_another_command_holds_the_write_token() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-token-");
    new_local_repository(&root).await;
    let held = lore_revision::repository::RepositoryWriteToken::acquire(&root).await;
    let ran = Arc::new(Mutex::new(false));
    let command_ran = ran.clone();

    let (sink, callback) = recording_callback();
    let write = repository_call_write(
        no_block_globals_at(&root),
        callback,
        (),
        "no_block_write",
        move |_repository, _token, ()| async move {
            *command_ran.lock().unwrap() = true;
            Ok::<(), SampleError>(())
        },
    );

    assert_eq!(completes_promptly(&sink, write).await.0, would_block());
    assert!(!*ran.lock().unwrap(), "the command doesn't run");
    drop(held);
}

/// A read call made with `no_block` completes with `WouldBlock` at once while another
/// process holds the instance's immutable store, and runs once that process lets go.
#[tokio::test]
async fn a_no_block_read_completes_with_would_block_while_another_process_holds_the_store() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-store-");
    new_local_repository(&root).await;
    let read = |callback| {
        repository_call_read(
            no_block_globals_at(&root),
            callback,
            (),
            "no_block_read",
            |_repository, ()| async { Ok::<(), SampleError>(()) },
        )
    };

    let other = hold_immutable_store_elsewhere(&root).await;
    let (sink, callback) = recording_callback();
    assert_eq!(
        completes_promptly(&sink, read(callback)).await.0,
        would_block()
    );
    drop(other);

    let (sink, callback) = recording_callback();
    assert_eq!(completes_promptly(&sink, read(callback)).await.0, 0);
}

/// A read call made with `no_block` takes no hold on the instance's immutable store while its open
/// looks up the identity it runs as: another process takes the store meanwhile, and the read then
/// completes with `WouldBlock`, finding the store busy where its open takes the store's lock.
#[tokio::test]
async fn a_no_block_read_tries_the_store_only_once_it_has_looked_up_its_identity() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-identity-");
    new_local_repository(&root).await;
    let (reached, mut looking_up) = tokio::sync::mpsc::unbounded_channel();
    let resume = Arc::new(tokio::sync::Notify::new());
    let (sink, callback) = recording_callback();
    let read = repository_call_read(
        no_block_globals_at(&root),
        callback,
        (),
        "no_block_read",
        |_repository, ()| async { Ok::<(), SampleError>(()) },
    );

    let ((status, _), other) = tokio::join!(
        completes_promptly(
            &sink,
            lore_revision::test_util::hold_identity_lookups(reached, resume.clone(), read)
        ),
        async {
            looking_up
                .recv()
                .await
                .expect("the read looks up its identity");
            let other = hold_immutable_store_elsewhere(&root).await;
            resume.notify_one();
            other
        }
    );

    assert_eq!(status, would_block());
    drop(other);
}

/// Runs `call`, made with `no_block`, while a read call holds the instance at `root` open
/// in this process, and answers the status it completes with.
async fn status_while_a_read_runs(
    root: &std::path::Path,
    sink: &Mutex<Vec<lore_revision::event::LoreEvent>>,
    call: impl std::future::Future<Output = i32>,
) -> i32 {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let release = Arc::new(tokio::sync::Notify::new());
    let running = {
        let (release, globals) = (release.clone(), globals_at(root));
        lore_base::lore_spawn!(async move {
            repository_call_read(globals, None, (), "running_read", |_r, ()| async move {
                let _ = started_tx.send(());
                release.notified().await;
                Ok::<(), SampleError>(())
            })
            .await
        })
    };
    started_rx.await.expect("the read starts");

    let (status, _) = completes_promptly(sink, call).await;

    release.notify_one();
    assert_eq!(running.await.expect("join"), 0);
    status
}

/// A read call made with `no_block` runs while another read call of the process holds
/// the instance open, rather than finding it busy.
#[tokio::test]
async fn a_no_block_read_runs_while_another_read_runs_in_the_process() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-beside-read-");
    new_local_repository(&root).await;
    let (sink, callback) = recording_callback();
    let read = repository_call_read(
        no_block_globals_at(&root),
        callback,
        (),
        "no_block_read",
        |_repository, ()| async { Ok::<(), SampleError>(()) },
    );

    assert_eq!(status_while_a_read_runs(&root, &sink, read).await, 0);
}

/// A read call made with `no_block` and `in_memory` set runs while another process holds the
/// instance's immutable store, as a call with stores in memory takes no store's lock.
#[tokio::test]
async fn a_no_block_read_in_memory_runs_while_another_process_holds_the_store() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-read-in-memory-");
    new_local_repository(&root).await;
    let other = hold_immutable_store_elsewhere(&root).await;

    let (sink, callback) = recording_callback();
    let read = repository_call_read(
        LoreGlobalArgs {
            in_memory: 1,
            ..no_block_globals_at(&root)
        },
        callback,
        (),
        "no_block_read_in_memory",
        |_repository, ()| async { Ok::<(), SampleError>(()) },
    );

    assert_eq!(completes_promptly(&sink, read).await.0, 0);
    drop(other);
}

/// A write call made with `no_block` runs while a read call of the process holds the
/// instance open, as a read takes no write token.
#[tokio::test]
async fn a_no_block_write_runs_while_a_read_runs_in_the_process() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-write-beside-read-");
    new_local_repository(&root).await;
    let (sink, callback) = recording_callback();
    let write = repository_call_write(
        no_block_globals_at(&root),
        callback,
        (),
        "no_block_write",
        |_repository, _token, ()| async { Ok::<(), SampleError>(()) },
    );

    assert_eq!(status_while_a_read_runs(&root, &sink, write).await, 0);
}

/// Opens a storage handle under `globals` with `args`, bounded as [`completes_promptly`] bounds a
/// call, closes any handle it opened, and answers the status it completed with.
async fn storage_open_status(
    globals: LoreGlobalArgs,
    args: lore::storage::open::LoreStorageOpenArgs,
) -> i32 {
    let (sink, callback) = recording_callback();
    let open = lore::storage::open::open(globals.clone(), args, callback);
    let (status, events) = completes_promptly(&sink, open).await;
    if let Some(handle_id) = test_support::opened_handle_id(&events) {
        let closed = lore::storage::close::close(
            globals,
            lore::storage::close::LoreStorageCloseArgs {
                handle: lore::storage::handle::LoreStore { handle_id },
                ..Default::default()
            },
            None,
        )
        .await;
        assert_eq!(closed, 0, "closing the handle");
    }
    status
}

/// A storage open made with `no_block` that names an instance completes with `WouldBlock` at once
/// while another process holds the instance's immutable store, whatever the call's global
/// `in_memory`, which a storage open doesn't read.
#[tokio::test]
async fn a_no_block_storage_open_completes_with_would_block_while_another_process_holds_the_store()
{
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-storage-");
    new_local_repository(&root).await;
    let other = hold_immutable_store_elsewhere(&root).await;

    for in_memory in [0, 1] {
        let status = storage_open_status(
            LoreGlobalArgs {
                in_memory,
                ..no_block_globals_at(&root)
            },
            lore::storage::open::LoreStorageOpenArgs {
                repository_path: root.display().to_string().into(),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(
            status,
            would_block(),
            "with the global `in_memory` at {in_memory}"
        );
    }
    drop(other);
}

/// A storage open made with `no_block` and `in_memory` set takes no hold on a store: an
/// open of fresh stores in memory succeeds, and one that also names an instance whose immutable
/// store another process holds fails for its arguments, as without `no_block`, rather than with
/// `WouldBlock`.
#[tokio::test]
async fn a_no_block_storage_open_in_memory_takes_no_hold() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-storage-in-memory-");
    new_local_repository(&root).await;
    let other = hold_immutable_store_elsewhere(&root).await;

    let fresh = storage_open_status(
        no_block_globals_at(&root),
        lore::storage::open::LoreStorageOpenArgs {
            in_memory: 1,
            ..Default::default()
        },
    )
    .await;
    let naming_an_instance = storage_open_status(
        no_block_globals_at(&root),
        lore::storage::open::LoreStorageOpenArgs {
            repository_path: root.display().to_string().into(),
            in_memory: 1,
            ..Default::default()
        },
    )
    .await;

    assert_eq!(fresh, 0);
    assert_eq!(
        naming_an_instance,
        lore_base::error::LoreErrorCode::InvalidArguments as i32
    );
    drop(other);
}

/// A storage open made with `no_block` with global flags it refuses, `local` with `remote` or
/// `remote` without a remote config, completes with `InvalidArguments` while another process holds
/// the instance's immutable store, as it does at once without `no_block`, rather than with
/// `WouldBlock`.
#[tokio::test]
async fn a_no_block_storage_open_refuses_its_flags_before_it_tries_the_store() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-storage-flags-");
    new_local_repository(&root).await;
    let other = hold_immutable_store_elsewhere(&root).await;
    let open_args = || lore::storage::open::LoreStorageOpenArgs {
        repository_path: root.display().to_string().into(),
        ..Default::default()
    };

    for local in [1, 0] {
        let flagged = |globals: LoreGlobalArgs| LoreGlobalArgs {
            local,
            remote: 1,
            ..globals
        };
        let refused = storage_open_status(flagged(globals_at(&root)), open_args()).await;
        let refused_without_waiting =
            storage_open_status(flagged(no_block_globals_at(&root)), open_args()).await;

        assert_eq!(
            refused,
            lore_base::error::LoreErrorCode::InvalidArguments as i32,
            "with `local` at {local}"
        );
        assert_eq!(refused_without_waiting, refused, "with `local` at {local}");
    }
    drop(other);
}

/// `repository info` with the global `local` flag and `no_block` completes with
/// `WouldBlock` at once while another process holds the instance's immutable store, and reads the
/// instance's info once the store is free. The instance is created as `lore repository create`
/// creates one offline, which stores the repository's metadata the info reports.
#[tokio::test]
async fn a_no_block_local_repository_info_completes_with_would_block_while_the_store_is_held() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-info-");
    let created = lore::repository::create(
        LoreGlobalArgs {
            offline: 1,
            ..globals_at(&root)
        },
        lore::repository::LoreRepositoryCreateArgs {
            repository_url: "no-block-info".into(),
            description: Default::default(),
            id: Default::default(),
            vfs: Default::default(),
            use_shared_store: lore_revision::repository::LoreSharedStoreMode::Disabled,
            shared_store_path: Default::default(),
        },
        None,
    )
    .await;
    assert_eq!(created, 0, "creating the repository offline");
    let other = hold_immutable_store_elsewhere(&root).await;
    let info = |callback| {
        lore::repository::info(
            LoreGlobalArgs {
                local: 1,
                offline: 1,
                ..no_block_globals_at(&root)
            },
            lore::repository::LoreRepositoryInfoArgs {
                repository_url: Default::default(),
            },
            callback,
        )
    };

    let (sink, callback) = recording_callback();
    assert_eq!(
        completes_promptly(&sink, info(callback)).await.0,
        would_block()
    );
    drop(other);

    let (sink, callback) = recording_callback();
    let (status, events) = completes_promptly(&sink, info(callback)).await;
    let repository = lore_revision::repository::read_id_from_file(root.join(".lore").join("id"))
        .expect("read the repository ID");
    let read: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            lore_revision::event::LoreEvent::RepositoryData(data) => Some(data.id),
            _ => None,
        })
        .collect();
    assert_eq!(status, 0);
    assert_eq!(read, [repository]);
}

/// A write call made with `no_block` that finds the instance's immutable store busy releases the
/// write token before it completes, so a write started from its `Complete` event finds it free.
#[tokio::test]
async fn a_no_block_write_refused_at_the_store_releases_the_write_token_before_completing() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-token-release-");
    new_local_repository(&root).await;
    let other = hold_immutable_store_elsewhere(&root).await;
    let token_free = Arc::new(Mutex::new(None));
    let seen = token_free.clone();
    let path = root.to_path_buf();
    let callback: lore::interface::LoreEventCallback =
        Some(Box::new(move |event: &lore_revision::event::LoreEvent| {
            if matches!(event, lore_revision::event::LoreEvent::Complete(_)) {
                *seen.lock().unwrap() = Some(
                    lore_revision::repository::RepositoryWriteToken::try_acquire(&path).is_some(),
                );
            }
        }));

    let status = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        repository_call_write(
            no_block_globals_at(&root),
            callback,
            (),
            "no_block_write",
            |_repository, _token, ()| async { Ok::<(), SampleError>(()) },
        ),
    )
    .await
    .expect("the call completes without waiting");

    assert_eq!(status, would_block());
    assert_eq!(*token_free.lock().unwrap(), Some(true));
    drop(other);
}

/// A call made with `no_block` on an instance whose config names a shared store that isn't there
/// completes with the code the same call completes with without `no_block`, the open's: a storage
/// open, and a read, which finds no shared store.
#[tokio::test]
async fn a_no_block_call_naming_a_missing_shared_store_fails_as_without_no_block() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-missing-shared-");
    new_local_repository(&root).await;
    let nowhere = lore_base::test_util::TempDir::new("lore-call-no-block-no-shared-store-");
    let config = root.join(".lore").join("config.toml");
    let naming = format!(
        "remote_url = \"lore://127.0.0.1:41337\"\n{}\n[shared_store_to_use]\nuse_shared_store = \
         true\nshared_store_path = {:?}\n",
        std::fs::read_to_string(&config).expect("read the config"),
        nowhere.path()
    );
    std::fs::write(&config, naming).expect("name a shared store that isn't there");
    let offline = |globals: LoreGlobalArgs| LoreGlobalArgs {
        offline: 1,
        ..globals
    };
    let open_args = || lore::storage::open::LoreStorageOpenArgs {
        repository_path: root.display().to_string().into(),
        ..Default::default()
    };
    let read = |globals, callback| {
        repository_call_read(globals, callback, (), "read", |_repository, ()| async {
            Ok::<(), SampleError>(())
        })
    };

    let opened = storage_open_status(offline(globals_at(&root)), open_args()).await;
    let opened_without_waiting =
        storage_open_status(offline(no_block_globals_at(&root)), open_args()).await;
    let (sink, callback) = recording_callback();
    let (read_status, _) =
        completes_promptly(&sink, read(offline(globals_at(&root)), callback)).await;
    let (sink, callback) = recording_callback();
    let (read_without_waiting, _) =
        completes_promptly(&sink, read(offline(no_block_globals_at(&root)), callback)).await;

    assert_ne!(opened, 0, "the storage open fails");
    assert_eq!(opened_without_waiting, opened);
    assert_eq!(
        read_status,
        lore_base::error::LoreErrorCode::SharedStoreNotFound as i32
    );
    assert_eq!(read_without_waiting, read_status);
}

/// An exclusive call ignores `no_block`: while another process holds the instance's
/// immutable store, it waits for it, taking the store's gate to wait at its flock, and succeeds
/// once that process lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exclusive_call_ignores_the_no_block_option() {
    let root = lore_base::test_util::TempDir::new("lore-call-no-block-exclusive-");
    new_local_repository(&root).await;
    let store = lore_storage::local::store_lock::StoreLock::new(
        root.join(".lore").join("immutable"),
        false,
    )
    .expect("the store's lock");
    let other = hold_immutable_store_elsewhere(&root).await;

    let call = {
        let globals = no_block_globals_at(&root);
        lore_base::lore_spawn!(async move {
            repository_call_exclusive_planned(
                globals,
                None,
                (),
                "exclusive_no_block",
                |_repository, ()| async move { Ok::<Option<()>, SampleError>(Some(())) },
                async move |_repository, _token, _plan: &()| Ok::<(), SampleError>(()),
                |()| async {},
            )
            .await
        })
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while !store.gate_is_taken() && !call.is_finished() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    let waiting = store.gate_is_taken() && !call.is_finished();
    drop(other);

    assert!(waiting, "the call waits at the store's flock");
    assert_eq!(call.await.expect("join"), 0);
}

/// The size of the future of a read call on `args`, built and not polled.
fn read_call_size<A: std::fmt::Debug>(args: A) -> usize {
    let call = repository_call_read(
        LoreGlobalArgs::default(),
        None,
        args,
        "size",
        |_repository, _args: A| async { Ok::<(), SampleError>(()) },
    );
    size_of_val(&call)
}

/// A read call holds its arguments once, so a larger argument grows its future by that
/// argument's size, not by twice it.
#[test]
fn a_read_call_holds_its_arguments_once() {
    let unit = read_call_size(());
    let large = read_call_size([0u8; 1024]);
    assert!(
        large - unit < 2 * 1024,
        "1024 bytes of arguments grow the future from {unit} to {large} bytes"
    );
}

mod quiet {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use lore::call::armed;
    use lore::call::no_repository_call;
    use lore_base::cancellation::check_cancelled;
    use lore_base::lore_spawn;
    use lore_base::lore_spawn_blocking;
    use lore_base::types::RepositoryId;
    use lore_revision::event::LoreEvent;
    use lore_revision::interface::LoreGlobalArgs;
    use lore_revision::notification::LoreNotificationSubscribedEventData;
    use tokio::sync::oneshot;

    /// Runs a call whose command starts work with `start` and returns at once, and answers
    /// whether `ended` was set by the time the call completed.
    async fn ended_at_completion(start: impl FnOnce(Arc<AtomicBool>) + Send + 'static) -> bool {
        let ended = Arc::new(AtomicBool::new(false));
        let started = ended.clone();
        let status = no_repository_call(
            LoreGlobalArgs::default(),
            None,
            (),
            "quiet",
            move |()| async move {
                start(started);
                Ok::<(), lore_revision::repository::RepositoryError>(())
            },
        )
        .await;
        assert_eq!(status, 0);
        ended.load(Ordering::Acquire)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_that_outlives_the_command_holds_its_completion_back() {
        let ended = ended_at_completion(|ended| {
            drop(lore_spawn!(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                ended.store(true, Ordering::Release);
            }));
        })
        .await;
        assert!(ended, "the call completes once its task has ended");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_blocking_task_that_outlives_the_command_holds_its_completion_back() {
        let ended = ended_at_completion(|ended| {
            drop(lore_spawn_blocking!(move || {
                std::thread::sleep(Duration::from_millis(50));
                ended.store(true, Ordering::Release);
            }));
        })
        .await;
        assert!(ended, "the call completes once its blocking task has ended");
    }

    /// Spawns a task that sets its flag after a moment, when dropped.
    struct SpawnsWhenDropped(Option<Arc<AtomicBool>>);

    impl Drop for SpawnsWhenDropped {
        fn drop(&mut self) {
            if let Some(ended) = self.0.take() {
                drop(lore_spawn!(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    ended.store(true, Ordering::Release);
                }));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_spawned_as_an_aborted_task_is_destroyed_holds_the_completion_back() {
        let ended = ended_at_completion(|ended| {
            let dropped = SpawnsWhenDropped(Some(ended));
            lore_spawn!(async move {
                let _dropped = dropped;
                std::future::pending::<()>().await;
            })
            .abort();
        })
        .await;
        assert!(
            ended,
            "the task spawned as the aborted task's future is destroyed is counted"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_outside_the_call_does_not_hold_its_completion_back() {
        let (release, released) = oneshot::channel::<()>();
        let ended = ended_at_completion(move |ended| {
            drop(lore_base::runtime::outside_call(|| {
                lore_spawn!(async move {
                    drop(released.await);
                    ended.store(true, Ordering::Release);
                })
            }));
        })
        .await;
        assert!(!ended, "the call completes while the task still runs");
        drop(release);
    }

    /// A task an armed call spawns under `outside_call` takes neither the call's cancellation nor
    /// its callback: once the call's token is cancelled, the command's own check reports the
    /// cancel, while the task's checks pass, before the call ends and after it, and the event the
    /// task sends while the call runs does not reach the call's callback.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_outside_the_call_is_not_reached_by_the_call() {
        let token = lore::cancel::create();
        let (events, callback) = super::recording_callback();
        let (cancelled, on_cancel) = oneshot::channel::<()>();
        let (sent, on_sent) = oneshot::channel::<bool>();
        let (ended, on_end) = oneshot::channel::<()>();
        let (handed, task) = oneshot::channel();
        let command_cancelled = Arc::new(AtomicBool::new(false));
        let seen = command_cancelled.clone();
        let status = armed(no_repository_call(
            LoreGlobalArgs {
                cancel_token: token,
                ..LoreGlobalArgs::default()
            },
            callback,
            (),
            "outside_call",
            move |()| async move {
                let outside = lore_base::runtime::outside_call(|| {
                    lore_spawn!(async move {
                        on_cancel.await.expect("the command cancels");
                        let passed_during = check_cancelled().is_ok();
                        LoreEvent::NotificationSubscribed(LoreNotificationSubscribedEventData {
                            repository: RepositoryId::default(),
                        })
                        .send();
                        sent.send(passed_during).expect("the command waits");
                        on_end.await.expect("the test lets the task go on");
                        check_cancelled().is_ok()
                    })
                });
                lore::cancel::cancel(token);
                seen.store(check_cancelled().is_err(), Ordering::Release);
                cancelled.send(()).expect("the task waits");
                let passed_during = on_sent.await.expect("the task sends");
                handed
                    .send((outside, passed_during))
                    .unwrap_or_else(|_| panic!("the test waits for the task"));
                Ok::<(), lore_revision::repository::RepositoryError>(())
            },
        ))
        .await;
        let (outside, passed_during) = task.await.expect("the command hands over the task");
        ended.send(()).expect("the task waits for the call's end");
        let passed_after = outside.await.expect("join the task");
        lore::cancel::destroy(token);

        assert_eq!(status, 0, "the command finished its work");
        assert!(
            command_cancelled.load(Ordering::Acquire),
            "the command sees the call's cancel"
        );
        assert!(passed_during, "the task's check passes while the call runs");
        assert!(passed_after, "the task's check passes after the call ends");
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event, LoreEvent::NotificationSubscribed(_))),
            "the task's event does not reach the call's callback"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_task_past_completion_does_not_hold_the_completion_back() {
        let (release, released) = oneshot::channel::<()>();
        let ended = ended_at_completion(move |ended| {
            drop(lore_base::runtime::past_completion(|| {
                lore_spawn!(async move {
                    drop(released.await);
                    ended.store(true, Ordering::Release);
                })
            }));
        })
        .await;
        assert!(!ended, "the call completes while the task still runs");
        drop(release);
    }
}

/// Whether the context of a call on the instance at `root`, run as `arm` runs it, carries a
/// cancellation.
async fn carries_a_cancellation<F: Future<Output = bool>>(
    root: &std::path::Path,
    arm: impl FnOnce(std::pin::Pin<Box<dyn Future<Output = bool> + Send>>) -> F,
) -> bool {
    let globals = globals_at(root);
    arm(Box::pin(async move {
        lore_base::runtime::LORE_CONTEXT
            .scope(setup_execution(globals, None), async {
                lore_base::cancellation::current_cancellation().is_some()
            })
            .await
    }))
    .await
}

/// A call armed on ordinary instances alone carries the call's cancellation on an ordinary
/// instance and none on an instance whose config names a VFS, where a call armed everywhere carries
/// one.
#[tokio::test]
async fn a_call_armed_on_ordinary_instances_takes_no_cancel_on_a_virtual_instance() {
    let root = lore_base::test_util::TempDir::new("lore-call-armed-ordinary-");
    new_local_repository(&root).await;
    let ordinary = carries_a_cancellation(&root, armed_on_ordinary_instance).await;
    let config = root.join(".lore").join("config.toml");
    let held = std::fs::read_to_string(&config).expect("read the config");
    std::fs::write(&config, format!("{held}\n[vfs]\nvfs_type = \"Fuse\"\n")).expect("name a VFS");
    let on_a_virtual_instance = carries_a_cancellation(&root, armed_on_ordinary_instance).await;
    let armed_everywhere = carries_a_cancellation(&root, armed).await;

    assert_eq!(
        (ordinary, on_a_virtual_instance, armed_everywhere),
        (true, false, true)
    );
}
