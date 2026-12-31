// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::time::Duration;

use lore_base::error::Cancelled;
use lore_base::error::InvalidArguments;
use lore_base::log::LoreLogLevel;
use lore_base::test_util::TempDir;
use lore_error_set::FfiError;
use lore_proto::lore::lock::v1;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreArray;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::interface::LoreString;
use lore_revision::lock::UNAUTHENTICATED_USER;
use lore_revision::lock::causal_client::ORIGINAL_LOCK_SERVICE_WARNING;
use lore_revision::lock::file::acquire::LoreLockFileNotAcquiredReason;
use lore_revision::lore::RepositoryId;
use lore_transport::EnvironmentConfig;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::lock_server::HELD_UNTIL;
use lore_transport::test_util::lock_server::ScriptedLockServer;
use lore_transport::test_util::lock_server::lock_store_unavailable;
use lore_transport::test_util::revision_server::ScriptedRevisionServer;
use lore_transport::types::EnvironmentServerConfig;
use tonic::Status;

use crate::call::test_support::recording_callback;

mod moves;
mod release_owner;
mod release_view;
mod renew;

/// The authentication address of the remote of a test that runs against an authenticating server.
const AUTH_URL: &str = "ucs-auth://auth.invalid";

/// The address the remote of a test serves its locks at, which isn't the remote's own.
const LOCK_URL: &str = "test-locks://locks.invalid";

/// The access token of the user whose ID is `alice` and whose display name is `Alice`:
/// `{"iss":"lore","sub":"alice","name":"Alice","exp":2000000000,"aud":["example.com"]}`. A remote
/// that names no user service has a display name resolved from it.
const ALICE_TOKEN: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJsb3JlIiwic3ViIjoiYWxpY2UiLCJuYW1lIjoiQWxpY2UiLCJleHAiOjIwMDAwMDAwMDAsImF1ZCI6WyJleGFtcGxlLmNvbSJdfQ.signature";

/// The global arguments of an online call on the instance at `root`, which carries its own access
/// token, so that its connection to a remote that advertises [`AUTH_URL`] exchanges nothing.
fn online(root: &std::path::Path) -> LoreGlobalArgs {
    LoreGlobalArgs {
        access_token: LoreString::from_str("test-access-token"),
        ..crate::check_sweep::online_globals_with_token(root, 0)
    }
}

/// The files each test locks.
const PATHS: [&str; 2] = ["dir0/file0.txt", "dir1/file1.txt"];

/// An instance at `root` of a repository of its own holding a committed file at each of
/// [`PATHS`], whose remote advertises `config`, and [`AUTH_URL`] where `authenticated`, serves the
/// lock services of `server` for the repository at [`LOCK_URL`] alone, and holds no metadata of a
/// branch.
async fn instance_locking(
    root: &std::path::Path,
    config: EnvironmentServerConfig,
    server: &Arc<ScriptedLockServer>,
    authenticated: bool,
) {
    instance_holding_its_remote(root, config, server, authenticated)
        .await
        .release();
}

/// [`instance_locking`], whose remote holds the answer to each environment request, so that a
/// connection waits, until the test releases the protocol it answers.
async fn instance_holding_its_remote(
    root: &std::path::Path,
    config: EnvironmentServerConfig,
    server: &Arc<ScriptedLockServer>,
    authenticated: bool,
) -> Arc<HeldProtocol> {
    let repository = RepositoryId::from(uuid::Uuid::now_v7());
    crate::call::new_local_repository_of(root, repository).await;
    for path in PATHS {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a directory")).expect("make a directory");
        std::fs::write(path, "content").expect("write a file");
    }
    crate::check_sweep::stage_and_commit(root, "files").await;
    let revision = ScriptedRevisionServer::new(Default::default())
        .revision()
        .await;
    let protocol = HeldProtocol::holding_environment()
        .serving_revision(move || revision.clone())
        .serving_locks(
            EnvironmentConfig {
                endpoint: Some(lore_transport::types::Endpoint {
                    auth_url: authenticated.then(|| AUTH_URL.to_string()),
                    lock_url: Some(LOCK_URL.to_string()),
                    ..Default::default()
                }),
                config: Some(config),
                ..EnvironmentConfig::default()
            },
            vec![(repository, server.lock(repository).await)],
        )
        .serving_unnamed_locks(vec![(
            repository,
            server.lock_as(repository, UNAUTHENTICATED_USER).await,
        )]);
    let protocol = Arc::new(protocol);
    crate::check_sweep::name_the_remote(root, protocol.clone());
    protocol
}

/// Acquires the locks on [`PATHS`] in the instance at `root`, answering the call's status and the
/// events it delivered.
async fn acquire(root: &std::path::Path) -> (i32, Vec<LoreEvent>) {
    acquire_paths(root, named_paths(root)).await
}

/// Acquires the locks on `paths` in the instance at `root`, answering the call's status and the
/// events it delivered.
async fn acquire_paths(
    root: &std::path::Path,
    paths: LoreArray<LoreString>,
) -> (i32, Vec<LoreEvent>) {
    let (events, callback) = recording_callback();
    let status = lore::lock::file_acquire(
        online(root),
        lore::lock::LoreLockFileAcquireArgs {
            paths,
            branch: LoreString::default(),
            partial: 0,
            override_indeterminate: 0,
            owner: LoreString::default(),
            branch_from: LoreString::default(),
        },
        callback,
    )
    .await;
    let events = events.lock().expect("the events").clone();
    (status, events)
}

/// How many times `events` warn that the command uses the original lock service.
fn fallback_warnings(events: &[LoreEvent]) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(event, LoreEvent::Log(log)
                if log.level == LoreLogLevel::Warn
                    && log.message.as_str() == ORIGINAL_LOCK_SERVICE_WARNING)
        })
        .count()
}

/// The paths `events` report acquired.
fn acquired(events: &[LoreEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileAcquire(data) => Some(data.path.to_string()),
            _ => None,
        })
        .collect()
}

/// Against a server that doesn't serve causal locks, an acquisition takes the original lock
/// service and warns once for the command, though a failed batch has it release what the others
/// took.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_without_causal_locks_warns_once_for_the_command() {
    // Log lines reach a call's callback only once the library's log dispatch is installed.
    lore::log::initialize();
    let root = TempDir::new("lore-lock-fallback-");
    let server = ScriptedLockServer::new();
    server.refuse_legacy_locks_past(
        1,
        Status::permission_denied("the test allows no more locks"),
    );
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            max_lock_batch: Some(1),
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let (status, events) = acquire(root.path()).await;

    assert_ne!(status, 0);
    assert_eq!(server.legacy_requests(), (2, 1));
    assert!(server.legacy_held().is_empty());
    assert_eq!(fallback_warnings(&events), 1);
    assert!(server.acquisitions().is_empty());
}

/// An acquisition through the original lock service for a user named by a display name asks for
/// the locks under that user's ID, as a query for the same name does.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_acquisition_for_a_named_user_asks_under_the_users_id() {
    let root = TempDir::new("lore-lock-original-owner-");
    let server = ScriptedLockServer::new();
    instance_locking(
        root.path(),
        EnvironmentServerConfig::default(),
        &server,
        false,
    )
    .await;

    let (_events, callback) = recording_callback();
    let status = lore::lock::file_acquire(
        LoreGlobalArgs {
            access_token: LoreString::from_str(ALICE_TOKEN),
            ..online(root.path())
        },
        lore::lock::LoreLockFileAcquireArgs {
            paths: named_paths(root.path()),
            branch: LoreString::default(),
            partial: 0,
            override_indeterminate: 0,
            owner: LoreString::from("Alice"),
            branch_from: LoreString::default(),
        },
        callback,
    )
    .await;

    assert_eq!(status, 0);
    assert_eq!(server.legacy_owners(), ["alice"]);
    assert_eq!(server.legacy_held(), PATHS);
}

/// An acquisition through the original lock service whose batch fails, where a batch that
/// succeeds names a path held before the call, releases nothing: the remote's answer leaves the
/// path out as held already, and the call took no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_original_acquisition_keeps_a_lock_held_before_it_in_a_batch_that_succeeded() {
    let root = TempDir::new("lore-lock-original-held-");
    let server = ScriptedLockServer::new();
    server.hold_legacy(PATHS[1]);
    server.refuse_legacy_locks_of(
        PATHS[0],
        Status::permission_denied("the test refuses this lock"),
    );
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            max_lock_batch: Some(1),
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let (status, _) = acquire(root.path()).await;

    assert_eq!(status, LoreErrorCode::NotAuthorized as i32);
    assert_eq!(server.legacy_held(), [PATHS[1]]);
    assert_eq!(server.legacy_requests(), (2, 0));
}

/// An acquisition through the original lock service whose batch fails, and whose release of the
/// locks the other batches took releases one batch and fails another, reports the lock it released
/// as released and the lock it couldn't release not acquired as unknown, and fails with the failed
/// batch's code.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_original_acquisition_whose_release_fails_in_part_reports_the_rest_unknown() {
    let root = TempDir::new("lore-lock-original-release-in-part-");
    let server = ScriptedLockServer::new();
    let third = "dir2/file2.txt";
    server.refuse_legacy_locks_of(
        PATHS[0],
        Status::permission_denied("the test refuses this lock"),
    );
    server.fail_legacy_unlocks_of(third, Status::internal("the release fails"));
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            max_lock_batch: Some(1),
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;
    let third_path = root.path().join(third);
    std::fs::create_dir_all(third_path.parent().expect("a directory")).expect("make a directory");
    std::fs::write(&third_path, "content").expect("write a file");
    crate::check_sweep::stage_and_commit(root.path(), "a third file").await;
    let paths = LoreArray::from(
        [PATHS[0], PATHS[1], third]
            .iter()
            .map(|path| LoreString::from(root.path().join(path).to_string_lossy().as_ref()))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );

    let (status, events) = acquire_paths(root.path(), paths).await;

    assert_eq!(status, LoreErrorCode::NotAuthorized as i32);
    let released: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileRelease(data) => Some(data.path.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(released, [PATHS[1]]);
    let unknown: Vec<(String, u8, LoreErrorCode)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) => {
                Some((data.path.to_string(), data.reason, data.error_code))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        unknown,
        [(
            third.to_string(),
            LoreLockFileNotAcquiredReason::Unknown as u8,
            LoreErrorCode::NotAuthorized
        )]
    );
    assert_eq!(server.legacy_held(), [third]);
}

/// Against a server that serves causal locks, an acquisition opens one transaction on the
/// instance's branch and revision, sends each file and confirms, and reports each
/// file acquired, with no warning about the original lock service.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_with_causal_locks_runs_one_transaction() {
    let root = TempDir::new("lore-lock-causal-");
    let server = ScriptedLockServer::new();
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            causal_locks: true,
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let (status, events) = acquire(root.path()).await;

    assert_eq!(status, 0);
    assert_eq!(fallback_warnings(&events), 0);
    let mut reported = acquired(&events);
    reported.sort();
    assert_eq!(reported, PATHS);
    let acquisitions = server.acquisitions();
    assert_eq!(acquisitions.len(), 1);
    let acquisition = &acquisitions[0];
    assert_eq!(acquisition.entries.len(), PATHS.len());
    assert!(acquisition.ended_entries && acquisition.confirmed);
    assert_eq!(server.legacy_requests(), (0, 0));
}

/// Acquires the locks on `paths` in the instance at `root` under a cancel token of its own,
/// cancelled once `cancel_when` holds, and answers the call's status.
async fn acquire_cancelled_when(
    root: &std::path::Path,
    paths: LoreArray<LoreString>,
    cancel_when: impl FnMut() -> bool,
) -> i32 {
    acquire_cancelled_reporting(root, paths, cancel_when)
        .await
        .0
}

/// [`acquire_cancelled_when`], with the events the call sent.
async fn acquire_cancelled_reporting(
    root: &std::path::Path,
    paths: LoreArray<LoreString>,
    cancel_when: impl FnMut() -> bool,
) -> (i32, Vec<LoreEvent>) {
    let token = lore::interface::lore_cancel_token_create();
    let (events, callback) = recording_callback();
    let acquisition = lore::lock::file_acquire(
        LoreGlobalArgs {
            cancel_token: token,
            ..online(root)
        },
        lore::lock::LoreLockFileAcquireArgs {
            paths,
            branch: LoreString::default(),
            partial: 0,
            override_indeterminate: 0,
            owner: LoreString::default(),
            branch_from: LoreString::default(),
        },
        callback,
    );
    let cancel = async {
        assert!(
            crate::check_sweep::until(cancel_when).await,
            "the call reaches the point it is cancelled at"
        );
        lore::interface::lore_cancel(token);
    };
    let (status, ()) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(acquisition, cancel)
    })
    .await
    .expect("the acquisition completes once cancelled");
    lore::interface::lore_cancel_token_destroy(token);
    let events = events.lock().expect("the events").clone();
    (status, events)
}

/// An acquisition through the original lock service whose one batch the remote refuses, cancelled
/// while it retries its other, throttled batch, completes as cancelled, not as the refusal that
/// ended first.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_acquisition_refused_and_then_cancelled_completes_as_cancelled() {
    let root = TempDir::new("lore-lock-original-refused-cancelled-");
    let server = ScriptedLockServer::new();
    server.refuse_legacy_locks_of(
        PATHS[0],
        Status::permission_denied("the test refuses this lock"),
    );
    server.refuse_legacy_locks_of(
        PATHS[1],
        Status::resource_exhausted("the test throttles this lock"),
    );
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            max_lock_batch: Some(1),
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let status = acquire_cancelled_when(root.path(), named_paths(root.path()), || {
        server.legacy_requests().0 >= 3
    })
    .await;

    assert_eq!(status, Cancelled.ffi_code());
}

/// An acquisition through the original lock service cancelled while it retries a throttled batch
/// completes as cancelled and releases the lock the other batch took, though the remote throttles
/// its release too, and keeps the lock held before the command on the throttled batch's path.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_acquisition_cancelled_while_it_retries_releases_what_it_took() {
    let root = TempDir::new("lore-lock-original-cancel-");
    let server = ScriptedLockServer::new();
    server.hold_legacy(PATHS[1]);
    server.refuse_legacy_locks_of(
        PATHS[1],
        Status::resource_exhausted("the test throttles this lock"),
    );
    server.fail_next_legacy_unlock(Status::resource_exhausted("the test throttles this unlock"));
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            max_lock_batch: Some(1),
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let status = acquire_cancelled_when(root.path(), named_paths(root.path()), || {
        server.legacy_requests().0 >= 2 && server.legacy_held().len() == PATHS.len()
    })
    .await;

    assert_eq!(status, Cancelled.ffi_code());
    assert_eq!(server.legacy_held(), [PATHS[1]]);
    assert_eq!(
        server.legacy_requests().1,
        2,
        "the taken lock is released, after the throttled unlock is sent again"
    );
}

/// An acquisition through the original lock service cancelled while it retries a throttled batch,
/// whose release of the lock the other batch took then fails, still completes as cancelled, and
/// reports that lock not acquired as unknown, as it may remain held.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_acquisition_cancelled_whose_release_fails_completes_as_cancelled() {
    let root = TempDir::new("lore-lock-original-cancel-release-");
    let server = ScriptedLockServer::new();
    server.hold_legacy(PATHS[1]);
    server.refuse_legacy_locks_of(
        PATHS[1],
        Status::resource_exhausted("the test throttles this lock"),
    );
    server.fail_legacy_unlocks(Status::internal("the release fails"));
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            max_lock_batch: Some(1),
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let (status, events) =
        acquire_cancelled_reporting(root.path(), named_paths(root.path()), || {
            server.legacy_requests().0 >= 2 && server.legacy_held().len() == PATHS.len()
        })
        .await;

    assert_eq!(status, Cancelled.ffi_code());
    let unknown: Vec<(String, u8, LoreErrorCode)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) => {
                Some((data.path.to_string(), data.reason, data.error_code))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        unknown,
        [(
            PATHS[0].to_string(),
            LoreLockFileNotAcquiredReason::Unknown as u8,
            LoreErrorCode::Cancelled
        )]
    );
}

/// An acquisition cancelled while it waits for its connection to the remote completes as
/// cancelled, though it names no path to lock.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_cancelled_while_it_connects_completes_as_cancelled() {
    let root = TempDir::new("lore-lock-connect-cancel-");
    let server = ScriptedLockServer::new();
    let protocol = instance_holding_its_remote(
        root.path(),
        EnvironmentServerConfig::default(),
        &server,
        false,
    )
    .await;

    let status = acquire_cancelled_when(root.path(), LoreArray::default(), || {
        protocol.environment_requests() > 0
    })
    .await;
    protocol.release();

    assert_eq!(status, Cancelled.ffi_code());
}

/// A file the causal lock service denies is reported through `LockFileNotAcquired`, with its
/// reason, its error code and the holder, and the call fails with that code.
#[tokio::test(flavor = "multi_thread")]
async fn a_denied_file_is_reported_not_acquired_with_its_reason() {
    let root = TempDir::new("lore-lock-denied-");
    let server = ScriptedLockServer::new();
    let holder = lore_revision::lore::BranchId::from(uuid::Uuid::now_v7());
    server.answer_others(v1::EntryResult {
        outcome: v1::Outcome::Contention as i32,
        holder: holder.into(),
        holder_owner: String::from("someone"),
        ..v1::EntryResult::default()
    });
    instance_locking(
        root.path(),
        EnvironmentServerConfig {
            causal_locks: true,
            ..EnvironmentServerConfig::default()
        },
        &server,
        false,
    )
    .await;

    let (status, events) = acquire(root.path()).await;

    assert_eq!(status, LoreErrorCode::LockContention as i32);
    assert!(acquired(&events).is_empty());
    let mut denied: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) => {
                assert_eq!(data.reason, LoreLockFileNotAcquiredReason::Contention as u8);
                assert_eq!(data.error_code, LoreErrorCode::LockContention);
                assert_eq!(data.holder_branch, holder);
                assert_eq!(data.holder.as_str(), "someone");
                Some(data.path.to_string())
            }
            _ => None,
        })
        .collect();
    denied.sort();
    assert_eq!(denied, PATHS);
    assert!(!server.acquisitions()[0].confirmed);
}

/// The paths of [`PATHS`] in the instance at `root`, as a call names them.
fn named_paths(root: &std::path::Path) -> LoreArray<LoreString> {
    paths_in(root, &PATHS)
}

/// `paths` in the instance at `root`, as a call names them.
fn paths_in(root: &std::path::Path, paths: &[&str]) -> LoreArray<LoreString> {
    LoreArray::from(
        paths
            .iter()
            .map(|path| LoreString::from(root.join(path).to_string_lossy().as_ref()))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    )
}

/// A lock server that records every caller as the one user a server without authentication does.
fn unauthenticating_server() -> Arc<ScriptedLockServer> {
    let server = ScriptedLockServer::new();
    server.serve_as(UNAUTHENTICATED_USER);
    server
}

/// Creates the branch `name` in the instance `globals` name, and answers the events the create
/// delivered.
async fn create(globals: LoreGlobalArgs, name: &str) -> Vec<LoreEvent> {
    let (events, callback) = recording_callback();
    let status = lore::branch::create(
        globals,
        lore::branch::LoreBranchCreateArgs {
            branch: LoreString::from(name),
            category: LoreString::default(),
            id: LoreString::default(),
            scope: LoreString::default(),
        },
        callback,
    )
    .await;
    assert_eq!(status, 0, "create {name}");
    events.lock().expect("the events").clone()
}

/// The file of [`PATHS`] the view of an instance of [`instance_with_a_view`] keeps.
const INSIDE: &str = PATHS[0];

/// The file of [`PATHS`] that view leaves out, with the directory that holds it.
const OUTSIDE: &str = PATHS[1];

/// An instance at `root` that holds the lock of each of [`PATHS`], and whose view then leaves out
/// the directory of [`OUTSIDE`]. Its remote serves the causal lock service where `causal`, and the
/// original one alone otherwise, from `server`.
async fn instance_with_a_view(
    root: &std::path::Path,
    server: &Arc<ScriptedLockServer>,
    causal: bool,
) {
    let config = EnvironmentServerConfig {
        causal_locks: causal,
        ..EnvironmentServerConfig::default()
    };
    instance_locking(root, config, server, false).await;
    assert_eq!(acquire(root).await.0, 0);
    assert_eq!(held(server), PATHS.len());
    std::fs::write(root.join(".lore").join("view"), "/dir1/\n").expect("write the view");
}

/// Ignore rules that name every `.log` file, none of which the revision holds, and [`INSIDE`], which
/// it does.
const RULES: &str = "*.log\n/dir0/file0.txt\n";

/// A rule that names a directory alone.
const RULES_NAMING_A_DIRECTORY: &str = "build/\n";

/// Rules that ignore every file but the `.txt` files, by including each directory again.
const RULES_LISTING_WHAT_TO_KEEP: &str = "*\n!*/\n!*.txt\n";

/// [`instance_with_a_view`], whose ignore file holds `rules`.
async fn instance_ignoring(
    root: &std::path::Path,
    server: &Arc<ScriptedLockServer>,
    causal: bool,
    rules: &str,
) {
    instance_with_a_view(root, server, causal).await;
    std::fs::write(root.join(".loreignore"), rules).expect("write the ignore file");
}

/// How many of the locks `server` granted, through either service, it holds.
fn held(server: &ScriptedLockServer) -> usize {
    let causal = server
        .acquisitions()
        .iter()
        .flat_map(|acquired| {
            acquired
                .entries
                .iter()
                .filter(|entry| server.holder(acquired.repository, &entry.file_id).is_some())
        })
        .count();
    causal + server.legacy_held().len()
}

/// An instance at `root` whose remote serves causal locks from `server`, and advertises
/// [`AUTH_URL`] where `authenticated`, holding the lock of each of [`PATHS`].
async fn instance_holding(
    root: &std::path::Path,
    server: &Arc<ScriptedLockServer>,
    authenticated: bool,
) {
    instance_locking(
        root,
        EnvironmentServerConfig {
            causal_locks: true,
            ..EnvironmentServerConfig::default()
        },
        server,
        authenticated,
    )
    .await;
    assert_eq!(acquire(root).await.0, 0);
}

/// Releases, forced and as `dry_run` says, the locks on `paths` in the instance at `root`, or with
/// none, every lock of `holder` where it isn't empty and otherwise of the branch. Answers the
/// call's status, the total its release report gives, and the paths it reports, sorted.
async fn force_release(
    root: &std::path::Path,
    paths: LoreArray<LoreString>,
    holder: &str,
    dry_run: bool,
) -> (i32, Vec<u64>, Vec<String>) {
    force_release_with(
        root,
        lore::lock::LoreLockFileReleaseArgs {
            paths,
            branch: LoreString::default(),
            owner: LoreString::default(),
            owner_id: LoreString::default(),
            holder: LoreString::from(holder),
        },
        dry_run,
    )
    .await
}

/// [`force_release`] with the release's arguments `args`.
async fn force_release_with(
    root: &std::path::Path,
    args: lore::lock::LoreLockFileReleaseArgs,
    dry_run: bool,
) -> (i32, Vec<u64>, Vec<String>) {
    let globals = LoreGlobalArgs {
        force: 1,
        dry_run: u8::from(dry_run),
        ..online(root)
    };
    let mut release = file_release(globals, args).await;
    release.released.sort();
    let totals = release.reports.iter().map(|(count, _)| *count).collect();
    (release.status, totals, release.released)
}

/// What a release delivered: its status, its reports, and the paths it reports, in order.
#[derive(Debug, PartialEq)]
struct Release {
    status: i32,
    /// The count of each release report, and whether it says that no lock was found.
    reports: Vec<(u64, u8)>,
    released: Vec<String>,
    /// The paths a filter left out, each with the filter's reason.
    left_out: Vec<(String, u8)>,
}

/// Releases locks as `globals` and `args` say.
async fn file_release(
    globals: LoreGlobalArgs,
    args: lore::lock::LoreLockFileReleaseArgs,
) -> Release {
    let (events, callback) = recording_callback();
    let mut release = Release {
        status: lore::lock::file_release(globals, args, callback).await,
        reports: Vec::new(),
        released: Vec::new(),
        left_out: Vec::new(),
    };
    for event in events.lock().expect("the events").iter() {
        match event {
            LoreEvent::LockFileReleaseBegin(data) => {
                release.reports.push((data.count, data.not_found));
            }
            LoreEvent::LockFileRelease(data) => release.released.push(data.path.to_string()),
            LoreEvent::FilterExclude(data) => {
                release.left_out.push((data.path.to_string(), data.reason));
            }
            _ => {}
        }
    }
    release
}

/// Releases the locks on `paths` in the instance at `root`, forced as `force` says.
async fn release(root: &std::path::Path, force: bool, paths: &[&str]) -> Release {
    release_with(online(root), root, force, paths).await
}

/// [`release`] with the global arguments `globals`.
async fn release_with(
    globals: LoreGlobalArgs,
    root: &std::path::Path,
    force: bool,
    paths: &[&str],
) -> Release {
    file_release(
        LoreGlobalArgs {
            force: u8::from(force),
            ..globals
        },
        lore::lock::LoreLockFileReleaseArgs {
            paths: paths_in(root, paths),
            branch: LoreString::default(),
            owner: LoreString::default(),
            owner_id: LoreString::default(),
            holder: LoreString::default(),
        },
    )
    .await
}

/// The original lock service of `server`, which takes `batch` resources in a request, in the
/// instance at `root` it is made for, and holds the locks on `held` alone.
async fn instance_with_original_locks(
    root: &std::path::Path,
    server: &Arc<ScriptedLockServer>,
    batch: usize,
    held: &[&str],
) {
    for path in held {
        server.hold_legacy(path);
    }
    let config = EnvironmentServerConfig {
        max_lock_batch: Some(batch),
        ..EnvironmentServerConfig::default()
    };
    instance_locking(root, config, server, false).await;
}

/// Through the original lock service, a release that names a file whose lock isn't held releases
/// the lock on the other and reports that one alone, whichever is named first, forced or not, with
/// both files in one request or each in its own.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_reports_the_lock_released_beside_a_file_without_one() {
    for batch in [PATHS.len(), 1] {
        for force in [false, true] {
            for (held, named) in [
                (PATHS[0], PATHS),
                (PATHS[1], PATHS),
                (PATHS[0], [PATHS[1], PATHS[0]]),
            ] {
                let root = TempDir::new("lore-lock-original-release-missing-");
                let server = ScriptedLockServer::new();
                instance_with_original_locks(root.path(), &server, batch, &[held]).await;

                let released = release(root.path(), force, &named).await;

                let case = format!("batch {batch}, force {force}, held {held}, named {named:?}");
                let expected = Release {
                    status: 0,
                    reports: vec![(1, 0)],
                    released: vec![held.to_string()],
                    left_out: Vec::new(),
                };
                assert_eq!(released, expected, "{case}");
                assert!(server.legacy_held().is_empty(), "{case}");
                assert_eq!(
                    server.legacy_requests().1,
                    PATHS.len().div_ceil(batch),
                    "{case}"
                );
            }
        }
    }
}

/// Through the original lock service, a release of files none of which has a lock succeeds and
/// reports that it found none, with the files in one request or each in its own.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_of_files_without_a_lock_reports_none_found() {
    for batch in [PATHS.len(), 1] {
        let root = TempDir::new("lore-lock-original-release-none-");
        let server = ScriptedLockServer::new();
        instance_with_original_locks(root.path(), &server, batch, &[]).await;

        let released = release(root.path(), false, &PATHS).await;

        let expected = Release {
            status: 0,
            reports: vec![(0, 1)],
            released: Vec::new(),
            left_out: Vec::new(),
        };
        assert_eq!(released, expected, "batch {batch}");
    }
}

/// Through the original lock service, a release whose request for one file is refused, as another
/// user holds its lock, and whose request for the other finds no lock, fails with the refusal and
/// doesn't report that no lock was found, since one was kept.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_that_keeps_a_lock_does_not_report_none_found() {
    let root = TempDir::new("lore-lock-original-release-kept-");
    let server = ScriptedLockServer::new();
    server.fail_legacy_unlocks_of(
        PATHS[0],
        Status::failed_precondition("another user holds the lock"),
    );
    instance_with_original_locks(root.path(), &server, 1, &[PATHS[0]]).await;

    let released = release(root.path(), false, &PATHS).await;

    let expected = Release {
        status: LoreErrorCode::Internal as i32,
        reports: Vec::new(),
        released: Vec::new(),
        left_out: Vec::new(),
    };
    assert_eq!(released, expected);
    assert_eq!(server.legacy_held(), [PATHS[0]]);
}

/// Through the original lock service, a release that released the locks but whose answer was lost,
/// as its connection dropped or the server's lock store became unavailable, fails with that failure
/// and doesn't report that no lock was found, though the request sent again finds none.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_whose_answer_is_lost_does_not_report_none_found() {
    for (status, code) in [
        (lock_store_unavailable(), LoreErrorCode::Unavailable),
        (
            Status::unavailable("going away"),
            LoreErrorCode::Disconnected,
        ),
    ] {
        let root = TempDir::new("lore-lock-original-release-lost-");
        let server = ScriptedLockServer::new();
        server.lose_next_legacy_unlock_answer(status);
        instance_with_original_locks(root.path(), &server, PATHS.len(), &PATHS).await;

        let released = release(root.path(), false, &PATHS).await;

        let expected = Release {
            status: code as i32,
            reports: Vec::new(),
            released: Vec::new(),
            left_out: Vec::new(),
        };
        assert_eq!(released, expected);
        assert!(server.legacy_held().is_empty());
        assert_eq!(server.legacy_requests().1, 2, "the request is sent again");
    }
}

/// Through the original lock service, a release whose first request failed and released nothing, as
/// its connection dropped or the server's lock store was unavailable, reports the locks that the
/// request sent again releases.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_reports_what_a_request_sent_again_releases() {
    for status in [lock_store_unavailable(), Status::unavailable("going away")] {
        let root = TempDir::new("lore-lock-original-release-again-");
        let server = ScriptedLockServer::new();
        server.fail_next_legacy_unlock(status);
        instance_with_original_locks(root.path(), &server, PATHS.len(), &PATHS).await;

        let released = release(root.path(), false, &PATHS).await;

        let expected = Release {
            status: 0,
            reports: vec![(PATHS.len() as u64, 0)],
            released: PATHS.iter().map(ToString::to_string).collect(),
            left_out: Vec::new(),
        };
        assert_eq!(released, expected);
        assert!(server.legacy_held().is_empty());
        assert_eq!(server.legacy_requests().1, 2, "the request is sent again");
    }
}

/// Through the original lock service, a release whose request for one file is refused and whose
/// request for the other releases its lock reports that lock.
#[tokio::test(flavor = "multi_thread")]
async fn an_original_release_reports_what_it_released_beside_a_refused_request() {
    let root = TempDir::new("lore-lock-original-release-in-part-");
    let server = ScriptedLockServer::new();
    server.fail_legacy_unlocks_of(
        PATHS[0],
        Status::failed_precondition("another user holds the lock"),
    );
    instance_with_original_locks(root.path(), &server, 1, &PATHS).await;

    let released = release(root.path(), false, &PATHS).await;

    let expected = Release {
        status: 0,
        reports: vec![(1, 0)],
        released: vec![PATHS[1].to_string()],
        left_out: Vec::new(),
    };
    assert_eq!(released, expected);
    assert_eq!(server.legacy_held(), [PATHS[0]]);
}

/// A forced release through the causal lock service reads every message the server answers,
/// here one for each file, and reports each file released, with their total.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_reports_every_batch_the_server_sends() {
    let root = TempDir::new("lore-lock-force-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;

    let (status, totals, released) =
        force_release(root.path(), named_paths(root.path()), "", false).await;

    assert_eq!(status, 0);
    assert_eq!(totals, [PATHS.len() as u64]);
    assert_eq!(released, PATHS);
}

/// Against a server with authentication, a forced release that names no path releases every lock
/// the branch holds, whoever it is held for, through `ForceRelease` rather than `Release`, which
/// releases only the caller's.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_the_branch_releases_whoever_holds_its_locks() {
    let root = TempDir::new("lore-lock-force-branch-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, true).await;

    let (status, totals, released) =
        force_release(root.path(), LoreArray::default(), "", false).await;

    assert_eq!(status, 0);
    assert_eq!(totals, [PATHS.len() as u64]);
    assert_eq!(released, PATHS);
    assert!(server.releases().is_empty());
    assert_eq!(server.force_releases(), 1);
}

/// A forced release by a user with neither `Owner` nor `Admin` of locks they hold goes through
/// `Release`, which needs only that the caller holds them, never through `ForceRelease`, with paths
/// or without.
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_users_forced_release_of_their_own_locks_goes_through_release() {
    for paths in [true, false] {
        let root = TempDir::new("lore-lock-force-own-");
        let server = ScriptedLockServer::new();
        server.serve_as("test-identity");
        server.refuse_force_release();
        instance_holding(root.path(), &server, false).await;
        let named = if paths {
            named_paths(root.path())
        } else {
            LoreArray::default()
        };

        let (status, totals, released) = force_release(root.path(), named, "", false).await;

        assert_eq!(status, 0, "with paths: {paths}");
        assert_eq!(totals, [PATHS.len() as u64]);
        assert_eq!(released, PATHS);
        assert_eq!(server.force_releases(), 0);
        assert_eq!(server.releases().len(), 1);
    }
}

/// Against a server with authentication, a forced release of a lock another user holds goes
/// through `ForceRelease`, which a user with neither `Owner` nor `Admin` is refused, and the lock
/// stays held; the caller's own lock is still released through `Release`, and reported, with paths
/// or without.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_another_users_lock_still_needs_owner_or_admin() {
    for paths in [true, false] {
        let root = TempDir::new("lore-lock-force-other-");
        let server = ScriptedLockServer::new();
        server.serve_as("test-identity");
        server.refuse_force_release();
        instance_holding(root.path(), &server, true).await;
        let acquisition = &server.acquisitions()[0];
        let repository = acquisition.repository;
        let other = acquisition.entries[0].file_id.clone();
        let own = acquisition.entries[1].file_id.clone();
        let branch = server.holder(repository, &other).expect("the lock is held");
        server.hold_for(repository, other.clone(), branch, "someone");
        let named = if paths {
            named_paths(root.path())
        } else {
            LoreArray::default()
        };

        let (status, _totals, released) = force_release(root.path(), named, "", false).await;

        assert_eq!(
            status,
            LoreErrorCode::NotAuthorized as i32,
            "with paths: {paths}"
        );
        assert_eq!(server.force_releases(), 1);
        assert_eq!(server.releases().len(), 1);
        assert!(server.holder(repository, &other).is_some());
        assert!(server.holder(repository, &own).is_none());
        assert_eq!(released.len(), 1);
    }
}

/// A forced release of the branch sends the lock another user holds to `ForceRelease` in the scope
/// the query answered it in: where the instance records no scope for the branch and the server
/// holds its locks in another scope than the default one, the lock is released and reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_the_branch_releases_in_the_scope_the_query_answered() {
    let root = TempDir::new("lore-lock-force-scope-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    instance_holding(root.path(), &server, true).await;
    let acquisition = &server.acquisitions()[0];
    let repository = acquisition.repository;
    let other = acquisition.entries[0].file_id.clone();
    let branch = server.holder(repository, &other).expect("the lock is held");
    server.hold_for(repository, other.clone(), branch, "someone");
    server.serve_scope(bytes::Bytes::from_static(&[0x5c; 16]));

    let (status, _totals, released) =
        force_release(root.path(), LoreArray::default(), "", false).await;

    assert_eq!(status, 0);
    assert!(server.holder(repository, &other).is_none());
    assert_eq!(released.len(), PATHS.len());
}

/// Against a server that authenticates, an acquisition whose confirm fails reads back the locks on
/// its files, and reports a file the branch then holds for another user not acquired, and the file
/// it holds for the caller acquired: the command compares each holder with the caller's user id.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_confirm_reports_a_lock_another_user_holds_on_the_branch_not_acquired() {
    let root = TempDir::new("lore-lock-confirm-other-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    instance_holding(root.path(), &server, true).await;
    let acquisition = &server.acquisitions()[0];
    let repository = acquisition.repository;
    let other = acquisition.entries[0].file_id.clone();
    let branch = server.holder(repository, &other).expect("the lock is held");
    server.hold_for(repository, other, branch, "someone");
    server.confirm_with(
        repository,
        lore_transport::test_util::lock_server::ConfirmReply::DropAfterHolding,
    );

    let (status, events) = acquire(root.path()).await;

    assert_eq!(status, LoreErrorCode::Disconnected as i32);
    assert_eq!(acquired(&events).len(), 1);
    let not_acquired: Vec<u8> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) => Some(data.reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        not_acquired,
        [LoreLockFileNotAcquiredReason::Cancelled as u8]
    );
}

/// A forced release of the caller's own lock that changes hands between the read of its holder
/// and the `Release` leaves the lock held: the server answers it not released, the release report
/// leaves its path out, and no `ForceRelease` follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_a_lock_that_changed_hands_leaves_it_held_and_unreported() {
    let root = TempDir::new("lore-lock-force-handed-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    instance_holding(root.path(), &server, false).await;
    let acquisition = &server.acquisitions()[0];
    let repository = acquisition.repository;
    let handed = acquisition.entries[0].file_id.clone();
    let branch = bytes::Bytes::from_static(&[7; 16]);
    server.hand_over_at_release(handed.clone(), branch.clone(), "someone");

    let (status, totals, released) =
        force_release(root.path(), named_paths(root.path()), "", false).await;

    assert_eq!(status, 0);
    assert_eq!(totals, [PATHS.len() as u64 - 1]);
    assert_eq!(released.len(), PATHS.len() - 1);
    assert!(released.iter().all(|path| PATHS.contains(&path.as_str())));
    assert_eq!(server.holder(repository, &handed), Some(branch));
    assert_eq!(server.force_releases(), 0);
}

/// A forced release of the branch that names no path, of locks other users hold, leaves held a
/// listed lock that another branch of the scope takes as the `ForceRelease` arrives, and leaves it
/// out of the release report; the branch's other lock is released and reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_the_branch_leaves_a_lock_that_moved_to_another_branch() {
    let root = TempDir::new("lore-lock-force-branch-moved-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    instance_holding(root.path(), &server, true).await;
    let acquisition = &server.acquisitions()[0];
    let repository = acquisition.repository;
    let moved = acquisition.entries[0].file_id.clone();
    let kept = acquisition.entries[1].file_id.clone();
    let branch = server.holder(repository, &moved).expect("the lock is held");
    server.hold_for(repository, moved.clone(), branch.clone(), "someone");
    server.hold_for(repository, kept.clone(), branch, "someone");
    let elsewhere = bytes::Bytes::from_static(&[0x7b; 16]);
    server.hand_over_at_force_release(0, moved.clone(), elsewhere.clone(), "someone");

    let (status, totals, released) =
        force_release(root.path(), LoreArray::default(), "", false).await;

    assert_eq!(status, 0);
    assert_eq!(server.force_releases(), 1);
    assert_eq!(server.holder(repository, &moved), Some(elsewhere));
    assert!(server.holder(repository, &kept).is_none());
    assert_eq!(totals, [1]);
    assert_eq!(released.len(), 1);
}

/// A forced release for one user, named by `owner_id`, of the locks on named files or of every lock
/// the branch holds for that user, leaves held one that passes to another user as the
/// `ForceRelease` arrives, and leaves it out of the release report; the user's other lock is
/// released and reported.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_a_users_locks_leaves_a_lock_that_passed_to_another_user() {
    for paths in [true, false] {
        let root = TempDir::new("lore-lock-force-owner-passed-");
        let server = ScriptedLockServer::new();
        server.serve_as("test-identity");
        instance_holding(root.path(), &server, true).await;
        let acquisition = &server.acquisitions()[0];
        let repository = acquisition.repository;
        let passed = acquisition.entries[0].file_id.clone();
        let kept = acquisition.entries[1].file_id.clone();
        let branch = server
            .holder(repository, &passed)
            .expect("the lock is held");
        server.hold_for(repository, passed.clone(), branch.clone(), "someone");
        server.hold_for(repository, kept.clone(), branch.clone(), "someone");
        server.hand_over_at_force_release(0, passed.clone(), branch.clone(), "another");

        let (status, totals, released) = force_release_with(
            root.path(),
            lore::lock::LoreLockFileReleaseArgs {
                paths: if paths {
                    named_paths(root.path())
                } else {
                    LoreArray::default()
                },
                branch: LoreString::default(),
                owner: LoreString::default(),
                owner_id: LoreString::from("someone"),
                holder: LoreString::default(),
            },
            false,
        )
        .await;

        assert_eq!(status, 0, "with paths: {paths}");
        assert_eq!(server.force_releases(), 1);
        assert_eq!(server.holder(repository, &passed), Some(branch));
        assert_eq!(
            server.owner(repository, &passed).as_deref(),
            Some("another")
        );
        assert!(server.holder(repository, &kept).is_none());
        assert_eq!(totals, [1]);
        assert_eq!(released.len(), 1);
    }
}

/// Against a server without authentication, which records every caller as one user, a forced
/// release sends every lock through `Release`, whichever user the server lists it for, and none
/// through `ForceRelease`, with paths or without.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_without_authentication_sends_every_lock_through_release() {
    for paths in [true, false] {
        let root = TempDir::new("lore-lock-force-unauthenticated-");
        let server = ScriptedLockServer::new();
        server.serve_as("test-identity");
        server.refuse_force_release();
        instance_holding(root.path(), &server, false).await;
        let acquisition = &server.acquisitions()[0];
        let repository = acquisition.repository;
        let other = acquisition.entries[0].file_id.clone();
        let own = acquisition.entries[1].file_id.clone();
        let branch = server.holder(repository, &other).expect("the lock is held");
        server.hold_for(repository, other.clone(), branch, "someone");
        let named = if paths {
            named_paths(root.path())
        } else {
            LoreArray::default()
        };

        let (status, _totals, _released) = force_release(root.path(), named, "", false).await;

        assert_eq!(status, 0, "with paths: {paths}");
        assert_eq!(server.force_releases(), 0);
        let mut sent: Vec<bytes::Bytes> = server
            .releases()
            .into_iter()
            .flat_map(|(_, request)| request.entries.into_iter().map(|entry| entry.file_id))
            .collect();
        sent.sort();
        let mut both = vec![own.clone(), other.clone()];
        both.sort();
        assert_eq!(sent, both);
        assert!(server.holder(repository, &own).is_none());
    }
}

/// A forced release of paths whose locks the caller holds on different branches releases each
/// through `Release` on the branch that holds it, one stream a branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_releases_the_callers_locks_on_each_holder_branch() {
    let root = TempDir::new("lore-lock-force-branches-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    server.refuse_force_release();
    instance_holding(root.path(), &server, false).await;
    let acquisition = &server.acquisitions()[0];
    let repository = acquisition.repository;
    let moved = acquisition.entries[0].file_id.clone();
    let elsewhere = bytes::Bytes::from_static(&[0x7b; 16]);
    server.hold(repository, moved.clone(), elsewhere.clone());

    let (status, totals, released) =
        force_release(root.path(), named_paths(root.path()), "", false).await;

    assert_eq!(status, 0);
    assert_eq!(totals, [PATHS.len() as u64]);
    assert_eq!(released, PATHS);
    let mut branches: Vec<bytes::Bytes> = server
        .releases()
        .into_iter()
        .map(|(_, release)| release.branch)
        .collect();
    branches.sort();
    let mut expected = vec![elsewhere, acquisition.open.branch.clone()];
    expected.sort();
    assert_eq!(branches, expected);
    assert_eq!(server.force_releases(), 0);
}

/// A forced release leaves alone a path with no lock, sending it to neither `Release` nor
/// `ForceRelease`, and reports only the locks it released.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_leaves_a_path_with_no_lock_alone() {
    let root = TempDir::new("lore-lock-force-unlocked-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    server.refuse_force_release();
    instance_holding(root.path(), &server, false).await;
    let first = LoreArray::from(
        vec![LoreString::from(
            root.path().join(PATHS[0]).to_string_lossy().as_ref(),
        )]
        .into_boxed_slice(),
    );
    assert_eq!(force_release(root.path(), first, "", false).await.0, 0);

    let (status, totals, released) =
        force_release(root.path(), named_paths(root.path()), "", false).await;

    assert_eq!(status, 0);
    assert_eq!(totals, [1]);
    assert_eq!(released, [PATHS[1]]);
    let releases = server.releases();
    assert_eq!(releases.len(), 2);
    assert_eq!(releases[1].1.entries.len(), 1);
    assert_eq!(server.force_releases(), 0);
}

/// A forced release whose read of the paths' locks fails releases nothing and fails as the read
/// did.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_whose_status_read_fails_releases_nothing() {
    let root = TempDir::new("lore-lock-force-status-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-identity");
    instance_holding(root.path(), &server, false).await;
    server.fail_status();

    let (status, _totals, released) =
        force_release(root.path(), named_paths(root.path()), "", false).await;

    assert_eq!(status, LoreErrorCode::Disconnected as i32);
    assert!(released.is_empty());
    assert!(server.releases().is_empty());
    assert_eq!(server.force_releases(), 0);
}

/// How a lock request fails where the server's lock store is unavailable and where its connection
/// drops, each with the code the call completes with.
fn store_failures() -> [(Status, LoreErrorCode); 2] {
    [
        (lock_store_unavailable(), LoreErrorCode::Unavailable),
        (
            Status::unavailable("going away"),
            LoreErrorCode::Disconnected,
        ),
    ]
}

/// Each lock call that both lock services serve, and that fails because the server's lock store is
/// unavailable, completes with `LORE_ERROR_CODE_UNAVAILABLE`, which the command line exits with, and
/// one the server fails with a bare `UNAVAILABLE` with `LORE_ERROR_CODE_DISCONNECTED`.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_call_whose_store_is_unavailable_completes_as_unavailable() {
    for causal_locks in [true, false] {
        let root = TempDir::new("lore-lock-store-unavailable-");
        let server = ScriptedLockServer::new();
        instance_locking(
            root.path(),
            EnvironmentServerConfig {
                causal_locks,
                ..EnvironmentServerConfig::default()
            },
            &server,
            false,
        )
        .await;
        for (failure, code) in store_failures() {
            server.fail_requests(failure);

            let (acquired, events) = acquire(root.path()).await;
            let (_events, callback) = recording_callback();
            let status = lore::lock::file_status(
                online(root.path()),
                lore::lock::LoreLockFileStatusArgs {
                    paths: named_paths(root.path()),
                    branch: LoreString::default(),
                },
                callback,
            )
            .await;
            let (_events, callback) = recording_callback();
            let query = lore::lock::file_query(
                online(root.path()),
                lore::lock::LoreLockFileQueryArgs {
                    branch: LoreString::default(),
                    owner: LoreString::default(),
                    path: LoreString::default(),
                },
                callback,
            )
            .await;
            let (_events, callback) = recording_callback();
            let release = lore::lock::file_release(
                online(root.path()),
                lore::lock::LoreLockFileReleaseArgs {
                    paths: named_paths(root.path()),
                    branch: LoreString::default(),
                    owner: LoreString::default(),
                    owner_id: LoreString::default(),
                    holder: LoreString::default(),
                },
                callback,
            )
            .await;
            let forced = force_release(root.path(), LoreArray::default(), "", false)
                .await
                .0;

            assert_eq!(
                [acquired, status, query, release, forced],
                [code as i32; 5],
                "causal locks: {causal_locks}"
            );
            assert!(events.iter().all(|event| match event {
                LoreEvent::LockFileNotAcquired(data) => data.error_code == code,
                _ => true,
            }));
        }
    }
}

/// A dry run of a forced release of every lock a user holds reports the locks it would release,
/// and releases none.
#[tokio::test(flavor = "multi_thread")]
async fn a_dry_run_release_of_a_holder_reports_the_locks_it_would_release() {
    let root = TempDir::new("lore-lock-force-holder-");
    let server = ScriptedLockServer::new();
    server.serve_as("test-user");
    instance_holding(root.path(), &server, false).await;

    let (status, totals, released) =
        force_release(root.path(), LoreArray::default(), "test-user", true).await;

    assert_eq!(status, 0);
    assert_eq!(totals, [PATHS.len() as u64]);
    assert_eq!(released, PATHS);
    assert_eq!(server.force_releases(), 0);
}

/// `lore lock status` asks about every file in one `Status` request of the route's scope, and
/// reports each lock held.
#[tokio::test(flavor = "multi_thread")]
async fn a_status_asks_about_every_file_in_one_request() {
    let root = TempDir::new("lore-lock-status-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;

    let (events, callback) = recording_callback();
    let status = lore::lock::file_status(
        online(root.path()),
        lore::lock::LoreLockFileStatusArgs {
            paths: named_paths(root.path()),
            branch: LoreString::default(),
        },
        callback,
    )
    .await;
    let events = events.lock().expect("the events").clone();

    assert_eq!(status, 0);
    let statuses = server.statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].1.file_ids.len(), PATHS.len());
    let mut held: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileStatus(data) => Some(data.path.to_string()),
            _ => None,
        })
        .collect();
    held.sort();
    assert_eq!(held, PATHS);
}

/// A forced release with no path releases the locks the branch holds for the user `owner_id`
/// names, which is what it asks the server to list.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_the_branch_takes_the_owner_id() {
    let root = TempDir::new("lore-lock-force-owner-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;

    let (_events, callback) = recording_callback();
    let status = lore::lock::file_release(
        LoreGlobalArgs {
            force: 1,
            ..online(root.path())
        },
        lore::lock::LoreLockFileReleaseArgs {
            paths: LoreArray::default(),
            branch: LoreString::default(),
            owner: LoreString::default(),
            owner_id: LoreString::from("alice"),
            holder: LoreString::default(),
        },
        callback,
    )
    .await;

    assert_eq!(status, 0);
    let owners: Vec<String> = server
        .queries()
        .into_iter()
        .map(|query| query.owner)
        .collect();
    assert_eq!(owners, ["alice"]);
}

/// A release of a path the instance's revision doesn't hold fails as file not found, asking the
/// server nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_of_a_path_not_in_the_revision_is_file_not_found() {
    let root = TempDir::new("lore-lock-release-missing-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;

    let (_events, callback) = recording_callback();
    let status = lore::lock::file_release(
        online(root.path()),
        lore::lock::LoreLockFileReleaseArgs {
            paths: LoreArray::from(
                vec![LoreString::from(
                    root.path()
                        .join("dir0/missing.txt")
                        .to_string_lossy()
                        .as_ref(),
                )]
                .into_boxed_slice(),
            ),
            branch: LoreString::default(),
            owner: LoreString::default(),
            owner_id: LoreString::default(),
            holder: LoreString::default(),
        },
        callback,
    )
    .await;

    assert_eq!(status, LoreErrorCode::FileNotFound as i32);
    assert!(server.releases().is_empty());
}

/// Queries the lock on the first of [`PATHS`] in the instance at `root`, held by `branch` or, where
/// empty, by any branch. Answers the path and the expiry of each lock reported.
async fn query_first_path(root: &std::path::Path, branch: &str) -> Vec<(String, u64)> {
    let (events, callback) = recording_callback();
    let status = lore::lock::file_query(
        online(root),
        lore::lock::LoreLockFileQueryArgs {
            branch: LoreString::from(branch),
            owner: LoreString::default(),
            path: LoreString::from(root.join(PATHS[0]).to_string_lossy().as_ref()),
        },
        callback,
    )
    .await;
    assert_eq!(status, 0);
    let events = events.lock().expect("the events").clone();
    events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileQuery(data) => Some((data.path.to_string(), data.expires_at)),
            _ => None,
        })
        .collect()
}

/// A query of one path reports the lock on its file and when it expires, read through one `Status`
/// stream, and reports nothing where the file is only reserved.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_of_a_path_reports_the_held_lock_on_its_file() {
    let root = TempDir::new("lore-lock-query-path-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;

    assert_eq!(
        query_first_path(root.path(), "").await,
        [(PATHS[0].to_owned(), HELD_UNTIL)]
    );
    assert_eq!(server.statuses().len(), 1);

    for entry in &server.acquisitions()[0].entries {
        server.report_unconfirmed(entry.file_id.clone());
    }
    assert_eq!(query_first_path(root.path(), "").await, []);
}

/// A forced release of every lock a user holds releases each, through one owner-wide
/// `ForceRelease`, and reports each file with their total.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_a_holder_releases_every_lock_of_the_user() {
    let root = TempDir::new("lore-lock-force-holder-real-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;

    let (status, totals, released) =
        force_release(root.path(), LoreArray::default(), "test-user", false).await;

    assert_eq!(status, 0);
    assert_eq!(totals, [PATHS.len() as u64]);
    assert_eq!(released, PATHS);
    assert_eq!(server.force_releases(), 1);
    assert!(server.releases().is_empty());
}

/// A forced release of every lock a user holds refuses a branch, an owner or an owner id beside the
/// holder with `InvalidArguments`, before any release request, so no lock changes.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_of_a_holder_refuses_another_selector() {
    let root = TempDir::new("lore-lock-force-holder-selector-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;

    for (branch, owner, owner_id) in [
        ("feature", "", ""),
        ("", "someone", ""),
        ("", "", "0193a1e0-0000-7000-8000-000000000000"),
    ] {
        let (status, totals, released) = force_release_with(
            root.path(),
            lore::lock::LoreLockFileReleaseArgs {
                paths: LoreArray::default(),
                branch: LoreString::from(branch),
                owner: LoreString::from(owner),
                owner_id: LoreString::from(owner_id),
                holder: LoreString::from("test-user"),
            },
            false,
        )
        .await;
        assert_eq!(
            status,
            InvalidArguments {
                reason: String::new()
            }
            .ffi_code(),
            "{branch:?} {owner:?} {owner_id:?}"
        );
        assert!(totals.is_empty() && released.is_empty());
    }
    assert_eq!(server.force_releases(), 0);
    assert!(server.releases().is_empty());
}

/// A query of one path on a branch reports the lock only where that branch holds it.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_of_a_path_on_a_branch_reports_only_that_branch_s_lock() {
    let root = TempDir::new("lore-lock-query-branch-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;
    let branch = lore_revision::branch::DEFAULT_DEFAULT_NAME;

    assert_eq!(
        query_first_path(root.path(), branch).await,
        [(PATHS[0].to_owned(), HELD_UNTIL)]
    );
    let acquisition = &server.acquisitions()[0];
    for entry in &acquisition.entries {
        server.hold(
            acquisition.repository,
            entry.file_id.clone(),
            bytes::Bytes::from_static(&[7; 16]),
        );
    }
    assert_eq!(query_first_path(root.path(), branch).await, []);
}

/// A query without a branch lists the locks of the current branch's scope, and one with a branch
/// those that branch holds, each with when it expires.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_without_a_branch_lists_the_current_branch_s_scope() {
    let root = TempDir::new("lore-lock-query-scope-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;
    for branch in ["", lore_revision::branch::DEFAULT_DEFAULT_NAME] {
        let (events, callback) = recording_callback();
        let status = lore::lock::file_query(
            online(root.path()),
            lore::lock::LoreLockFileQueryArgs {
                branch: LoreString::from(branch),
                owner: LoreString::default(),
                path: LoreString::default(),
            },
            callback,
        )
        .await;
        assert_eq!(status, 0, "branch {branch:?}");
        let expiries: Vec<u64> = events
            .lock()
            .expect("the events")
            .iter()
            .filter_map(|event| match event {
                LoreEvent::LockFileQuery(data) => Some(data.expires_at),
                _ => None,
            })
            .collect();
        assert_eq!(expiries, [HELD_UNTIL; PATHS.len()], "branch {branch:?}");
    }
    let repository = server.acquisitions()[0].repository;
    let queries = server.queries();
    assert_eq!(queries.len(), 2);
    assert!(queries[0].branch.is_empty());
    assert_eq!(
        queries[0].scope_id.as_ref(),
        lore_revision::scope::default_scope_id(repository).as_ref()
    );
    assert!(!queries[1].branch.is_empty());
    assert!(queries[1].scope_id.is_empty());
}

/// A listed lock on a file the instance's revision doesn't hold is named by its file id.
#[tokio::test(flavor = "multi_thread")]
async fn a_listed_lock_on_a_file_the_revision_does_not_hold_is_named_by_its_id() {
    let root = TempDir::new("lore-lock-query-unknown-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;
    let acquisition = &server.acquisitions()[0];
    let branch = server
        .holder(acquisition.repository, &acquisition.entries[0].file_id)
        .expect("the lock is held");
    let unknown = lore_base::types::Context::from(uuid::Uuid::now_v7());
    server.hold(acquisition.repository, bytes::Bytes::from(unknown), branch);
    let (events, callback) = recording_callback();
    let status = lore::lock::file_query(
        online(root.path()),
        lore::lock::LoreLockFileQueryArgs {
            branch: LoreString::default(),
            owner: LoreString::default(),
            path: LoreString::default(),
        },
        callback,
    )
    .await;
    assert_eq!(status, 0);
    let mut listed: Vec<String> = events
        .lock()
        .expect("the events")
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileQuery(data) => Some(data.path.to_string()),
            _ => None,
        })
        .collect();
    listed.sort();
    let mut expected: Vec<String> = PATHS.iter().map(|path| (*path).to_owned()).collect();
    expected.push(format!("file {unknown}"));
    expected.sort();
    assert_eq!(listed, expected);
}

/// `holder` is refused as invalid arguments without `--force`, with paths, and against a server
/// that doesn't serve causal locks, and releases nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_holder_release_is_refused_outside_its_form() {
    let root = TempDir::new("lore-lock-holder-refused-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;
    let release = |root: std::path::PathBuf, force: u8, paths: LoreArray<LoreString>| async move {
        let (_events, callback) = recording_callback();
        lore::lock::file_release(
            LoreGlobalArgs {
                force,
                ..online(&root)
            },
            lore::lock::LoreLockFileReleaseArgs {
                paths,
                branch: LoreString::default(),
                owner: LoreString::default(),
                owner_id: LoreString::default(),
                holder: LoreString::from("test-user"),
            },
            callback,
        )
        .await
    };
    let invalid = LoreErrorCode::InvalidArguments as i32;
    assert_eq!(
        release(root.path().to_path_buf(), 0, LoreArray::default()).await,
        invalid
    );
    assert_eq!(
        release(root.path().to_path_buf(), 1, named_paths(root.path())).await,
        invalid
    );
    assert_eq!(server.force_releases(), 0);

    let original = TempDir::new("lore-lock-holder-original-");
    let original_server = ScriptedLockServer::new();
    instance_locking(
        original.path(),
        EnvironmentServerConfig::default(),
        &original_server,
        false,
    )
    .await;
    assert_eq!(
        release(original.path().to_path_buf(), 1, LoreArray::default()).await,
        invalid
    );
    assert_eq!(original_server.legacy_requests(), (0, 0));
}

/// A release through the causal lock service reports only the files whose locks the branch held,
/// matched by file id, and reports that none was released where it held none.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_reports_only_the_locks_it_released() {
    let root = TempDir::new("lore-lock-release-");
    let server = ScriptedLockServer::new();
    instance_holding(root.path(), &server, false).await;
    let acquisition = &server.acquisitions()[0];
    let other = acquisition.entries.iter().find(|entry| {
        acquisition
            .entries
            .first()
            .is_some_and(|first| first.file_id != entry.file_id)
    });
    let held_elsewhere = other.expect("a second file").file_id.clone();
    server.hold(
        acquisition.repository,
        held_elsewhere.clone(),
        bytes::Bytes::from_static(&[7; 16]),
    );
    let release = |root: std::path::PathBuf| async move {
        let args = lore::lock::LoreLockFileReleaseArgs {
            paths: named_paths(&root),
            branch: LoreString::default(),
            owner: LoreString::default(),
            owner_id: LoreString::default(),
            holder: LoreString::default(),
        };
        let release = file_release(online(&root), args).await;
        assert_eq!(release.status, 0);
        (release.reports, release.released)
    };

    let (begins, released) = release(root.path().to_path_buf()).await;
    assert_eq!(begins, [(1, 0)]);
    assert_eq!(released.len(), 1);
    assert!(
        server
            .holder(acquisition.repository, &held_elsewhere)
            .is_some()
    );

    let (begins, released) = release(root.path().to_path_buf()).await;
    assert_eq!(begins, [(0, 1)]);
    assert!(released.is_empty());
}
