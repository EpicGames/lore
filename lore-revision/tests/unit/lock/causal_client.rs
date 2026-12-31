// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::BranchId;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_proto::lore::lock::v1;
use lore_revision::event::LoreErrorCode;
use lore_revision::event::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::lock::UNAUTHENTICATED_USER;
use lore_revision::lock::causal_client::OwnLocks;
use lore_revision::lock::causal_client::acquisition::AcquirePolicy;
use lore_revision::lock::causal_client::acquisition::NamedBranch;
use lore_revision::lock::causal_client::denial;
use lore_revision::lock::causal_client::route::LockEntry;
use lore_revision::lock::causal_client::route::NoEntry;
use lore_revision::lock::causal_client::route::OwningRepository;
use lore_revision::lock::causal_client::route::Routes;
use lore_revision::lock::causal_client::route::in_file_order;
use lore_revision::lock::file::acquire::AcquireError;
use lore_revision::lock::file::acquire::LoreLockFileNotAcquiredReason as Reason;
use lore_revision::lore::RepositoryId;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::RepositoryContext;
use lore_revision::revision::DEFAULT_HISTORY_WALK_CONCURRENCY;
use lore_revision::scope::default_scope_id;
use lore_revision::state::State;
use lore_transport::Connection;
use lore_transport::EnvironmentConfig;
use lore_transport::Lock;
use lore_transport::ProtocolError;
use lore_transport::test_util::held_protocol::HeldProtocol;
use lore_transport::test_util::lock_server::ConfirmReply;
use lore_transport::test_util::lock_server::RENEWED_UNTIL;
use lore_transport::test_util::lock_server::ScriptedLockServer;
use lore_transport::test_util::lock_server::entry_cap_refusal;
use lore_transport::test_util::lock_server::lock_store_unavailable;

use super::causal_client_route::file_id;
use super::causal_client_route::repository;
use crate::fs::filesystem_provider::setup_test_execution;
use crate::fs::filesystem_provider::test_store_create;
use crate::helper::in_memory;
use crate::paged_remote::counted_stores_over;

/// `count` file ids, in ascending order compared as bytes, the order an acquisition takes them.
fn files(count: usize) -> Vec<Context> {
    let mut files: Vec<Context> = (0..count).map(|_| file_id()).collect();
    files.sort_by_key(|file| <[u8; 16]>::from(*file));
    files
}

/// A route in `repository` on `branch` for a file of each id of `files`, given in file-id order,
/// the `n`th named `f<n>`.
fn route_of(
    repository: &Arc<RepositoryContext>,
    branch: BranchId,
    files: &[Context],
) -> OwningRepository {
    OwningRepository {
        repository: repository.clone(),
        revision: Hash::from_u64(7),
        branch,
        scope: default_scope_id(repository.id),
        entries: entries(
            files
                .iter()
                .enumerate()
                .map(|(at, file)| (*file, at as u32 + 1, format!("f{at}"))),
        ),
    }
}

/// The entries of `files`, each a file id, node and path, in file-id order.
fn entries(files: impl Iterator<Item = (Context, u32, String)>) -> Vec<LockEntry> {
    let mut entries: Vec<LockEntry> = files
        .map(|(file_id, node_id, path)| LockEntry {
            file_id,
            node_id,
            path,
        })
        .collect();
    in_file_order(&mut entries);
    entries
}

/// The routes of one repository on its own branch, for `files`.
fn one_route(repository: &Arc<RepositoryContext>, files: &[Context]) -> Routes {
    Routes {
        repositories: vec![route_of(repository, in_memory::branch_id(), files)],
        no_entry: Vec::new(),
    }
}

/// The lock services `server` serves for each of `routes`, as an acquisition asks for them.
async fn locks_for(
    server: &Arc<ScriptedLockServer>,
    routes: &[OwningRepository],
) -> Vec<(RepositoryId, Arc<dyn Lock>)> {
    let mut locks = Vec::new();
    for route in routes {
        locks.push((route.repository.id, server.lock(route.repository.id).await));
    }
    locks
}

/// A function connecting each repository to its lock service in `locks`.
fn connecting(
    locks: &[(RepositoryId, Arc<dyn Lock>)],
) -> impl Fn(RepositoryId) -> std::future::Ready<Result<Arc<dyn Lock>, ProtocolError>> + '_ {
    move |repository| {
        std::future::ready(
            locks
                .iter()
                .find(|(served, _)| *served == repository)
                .map(|(_, lock)| lock.clone())
                .ok_or_else(|| ProtocolError::internal("no lock service for the repository")),
        )
    }
}

/// Whether `condition` comes to hold within ten seconds.
async fn eventually(condition: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !condition() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    true
}

fn denied(outcome: v1::Outcome) -> v1::EntryResult {
    v1::EntryResult {
        outcome: outcome as i32,
        ..v1::EntryResult::default()
    }
}

fn already_held() -> v1::EntryResult {
    v1::EntryResult {
        already_held: true,
        ..v1::EntryResult::default()
    }
}

/// The own locks of a caller the server records as `user`.
fn named(user: &str) -> OwnLocks {
    OwnLocks {
        user: String::from(user),
        unauthenticated: false,
    }
}

/// A policy that keeps what is granted, of a caller whose server records every caller as one user.
fn partial() -> AcquirePolicy {
    AcquirePolicy {
        partial: true,
        own: OwnLocks {
            unauthenticated: true,
            ..OwnLocks::default()
        },
        ..AcquirePolicy::default()
    }
}

/// What an acquisition reported for one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reported {
    Acquired,
    AlreadyHeld,
    NotAcquired(Reason, LoreErrorCode),
}

/// What `events` report for each of the paths `f0` to `f<count - 1>`, in that order, checking that
/// each gets exactly one event.
fn reported(events: &[LoreEvent], count: usize) -> Vec<Reported> {
    let mut found: Vec<Option<Reported>> = vec![None; count];
    let mut put = |path: &str, report: Reported| {
        let at: usize = path
            .strip_prefix('f')
            .and_then(|at| at.parse().ok())
            .expect("a path the test named");
        assert!(found[at].replace(report).is_none(), "{path} reported twice");
    };
    let mut ignored = false;
    for event in events {
        match event {
            LoreEvent::LockFileAcquireBegin(data) => ignored = data.ignored != 0,
            LoreEvent::LockFileAcquire(data) => put(
                data.path.as_str(),
                if ignored {
                    Reported::AlreadyHeld
                } else {
                    Reported::Acquired
                },
            ),
            LoreEvent::LockFileNotAcquired(data) => {
                let reason = [
                    Reason::Contention,
                    Reason::ChainBehind,
                    Reason::NotInBranch,
                    Reason::NotUnmergeable,
                    Reason::Indeterminate,
                    Reason::NotConfirmed,
                    Reason::NotMoved,
                    Reason::Cancelled,
                    Reason::NotOpened,
                    Reason::Unknown,
                ]
                .into_iter()
                .find(|reason| *reason as u8 == data.reason)
                .expect("a reason the C API names");
                put(
                    data.path.as_str(),
                    Reported::NotAcquired(reason, data.error_code),
                );
            }
            _ => {}
        }
    }
    found
        .into_iter()
        .enumerate()
        .map(|(at, report)| report.unwrap_or_else(|| panic!("f{at} got no event")))
        .collect()
}

/// Acquires `routes` under `policy` on `server`, answering the result and the events sent.
async fn acquire_on(
    server: &Arc<ScriptedLockServer>,
    routes: &Routes,
    policy: &AcquirePolicy,
) -> (Result<(), AcquireError>, Vec<LoreEvent>) {
    let locks = locks_for(server, &routes.repositories).await;
    crate::helper::recorded(
        LoreGlobalArgs::default(),
        lore_revision::lock::causal_client::acquire(routes, policy, connecting(&locks)),
    )
    .await
}

/// A repository and a revision of it that holds more files than one node block, so that a walk of
/// its nodes meets a check for a cancel.
async fn two_blocks() -> (Arc<RepositoryContext>, Arc<State>) {
    LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let repository = repository().await;
            let state = Arc::new(State::new());
            for at in 0..lore_revision::node::BLOCK_NODE_COUNT + 8 {
                let name = format!("f{at}");
                in_memory::add(
                    &state,
                    repository.clone(),
                    ROOT_NODE,
                    in_memory::file(&name),
                    &name,
                )
                .await;
            }
            let revision =
                in_memory::commit(&repository, &state, Hash::default(), in_memory::branch_id())
                    .await;
            let tree = in_memory::revision_state(&repository, revision).await;
            (repository, tree)
        })
        .await
}

/// The number of entries each acquisition `server` received sent.
fn entries_sent(server: &ScriptedLockServer) -> Vec<usize> {
    server
        .acquisitions()
        .iter()
        .map(|acquisition| acquisition.entries.len())
        .collect()
}

/// Whether `server` holds the lock of each of `files` in `repository`.
fn holding(server: &ScriptedLockServer, repository: RepositoryId, files: &[Context]) -> Vec<bool> {
    files
        .iter()
        .map(|file| server.holder(repository, file.as_ref()).is_some())
        .collect()
}

const ACQUIRED: Reported = Reported::Acquired;

fn not_acquired(reason: Reason, code: LoreErrorCode) -> Reported {
    Reported::NotAcquired(reason, code)
}

/// `Status` requests carry at most 4,096 file ids each, every file id once, in order, and each
/// names the scope.
#[test]
fn status_requests_carry_a_bounded_number_of_files() {
    let scope = default_scope_id(RepositoryId::from(uuid::Uuid::now_v7()));
    let files: Vec<bytes::Bytes> = (0..4_097u32)
        .map(|at| bytes::Bytes::copy_from_slice(&[at.to_le_bytes(); 4].concat()))
        .collect();
    let requests =
        lore_revision::lock::causal_client::status_requests(scope, files.iter().cloned());
    let sizes: Vec<usize> = requests
        .iter()
        .map(|request| request.file_ids.len())
        .collect();
    assert_eq!(sizes, [4_096, 1]);
    assert!(
        requests
            .iter()
            .all(|request| request.scope_id.as_ref() == scope.as_ref())
    );
    let sent: Vec<&bytes::Bytes> = requests
        .iter()
        .flat_map(|request| &request.file_ids)
        .collect();
    assert!(sent.into_iter().eq(files.iter()));
}

/// An acquisition sends its `Open` with the route's branch and revision and the count of its
/// entries, then each entry in file-id order and `EndOfEntries`, and confirms once every entry is
/// granted: the server then holds each, and each is reported acquired.
#[tokio::test(flavor = "multi_thread")]
async fn a_granted_acquisition_declares_its_count_sends_its_entries_in_order_and_confirms() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(3);
    let routes = one_route(&repository, &files);
    let (acquired, events) = acquire_on(&server, &routes, &AcquirePolicy::default()).await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 3), [ACQUIRED; 3]);
    let acquisitions = server.acquisitions();
    assert_eq!(acquisitions.len(), 1);
    let acquisition = &acquisitions[0];
    assert_eq!(acquisition.repository, repository.id);
    assert_eq!(acquisition.open.entry_count, 3);
    assert_eq!(
        acquisition.open.branch.as_ref(),
        routes.repositories[0].branch.as_ref()
    );
    assert_eq!(
        acquisition.open.revision.as_ref(),
        Hash::from_u64(7).as_ref()
    );
    let sent: Vec<&[u8]> = acquisition
        .entries
        .iter()
        .map(|entry| entry.file_id.as_ref())
        .collect();
    let named: Vec<&[u8]> = files.iter().map(|file| file.as_ref()).collect();
    assert_eq!(sent, named);
    assert!(acquisition.ended_entries && acquisition.confirmed);
}

/// A grant strict chain enforcement would deny, and a grant whose chain latest records an edit
/// pushed without its lock, each warn once, and the files are acquired.
#[tokio::test(flavor = "multi_thread")]
async fn grants_that_strict_enforcement_denies_or_off_protocol_edits_warn() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(3);
    server.answer(
        files[0],
        v1::EntryResult {
            strict_outcome: v1::Outcome::ChainBehind as i32,
            ..v1::EntryResult::default()
        },
    );
    server.answer(
        files[1],
        v1::EntryResult {
            off_protocol: Some(v1::OffProtocol {
                revision: bytes::Bytes::copy_from_slice(Hash::from_u64(9).as_ref()),
                branch: bytes::Bytes::from_static(&[3; 16]),
                ..v1::OffProtocol::default()
            }),
            ..v1::EntryResult::default()
        },
    );
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 3), [ACQUIRED; 3]);
    let warnings = events
        .iter()
        .filter(|event| {
            matches!(event, LoreEvent::Log(log) if log.level == lore_base::log::LoreLogLevel::Warn)
        })
        .count();
    assert_eq!(warnings, 2);
}

/// The indeterminate override and the user the locks are held for reach the server in each part's
/// `Open`.
#[tokio::test(flavor = "multi_thread")]
async fn the_force_flags_reach_every_open() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 1);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let policy = AcquirePolicy {
        override_indeterminate: true,
        owner: String::from("someone"),
        ..AcquirePolicy::default()
    };
    let (acquired, _) = acquire_on(&server, &one_route(&repository, &files(2)), &policy).await;
    acquired.expect("the acquisition");
    let acquisitions = server.acquisitions();
    assert_eq!(acquisitions.len(), 3);
    assert!(acquisitions.iter().all(|acquisition| {
        acquisition.open.override_indeterminate && acquisition.open.owner == "someone"
    }));
}

/// By default a denied entry closes the acquisition without `Confirm`, which holds nothing, and
/// the granted file is reported cancelled with the denial's code; with `partial`, the granted
/// entry is confirmed and held.
#[tokio::test(flavor = "multi_thread")]
async fn a_denial_cancels_by_default_and_confirms_the_rest_when_partial() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    for policy in [AcquirePolicy::default(), partial()] {
        let server = ScriptedLockServer::new();
        let files = files(2);
        server.answer(files[1], denied(v1::Outcome::Contention));
        let routes = one_route(&repository, &files);
        let (acquired, events) = acquire_on(&server, &routes, &policy).await;
        assert!(acquired.is_err_and(|err| err.is_lock_contention()));
        assert_eq!(server.acquisitions()[0].confirmed, policy.partial);
        if !policy.partial {
            assert!(
                eventually(|| server.acquisitions()[0].closed).await,
                "the acquisition never closed"
            );
        }
        let taken = if policy.partial {
            ACQUIRED
        } else {
            not_acquired(Reason::Cancelled, LoreErrorCode::LockContention)
        };
        assert_eq!(
            reported(&events, 2),
            [
                taken,
                not_acquired(Reason::Contention, LoreErrorCode::LockContention)
            ],
            "partial: {}",
            policy.partial
        );
        assert_eq!(
            holding(&server, repository.id, &files),
            [policy.partial, false]
        );
    }
}

/// A set larger than the server's cap is refused at its open, which reserves nothing, and is then
/// taken in consecutive parts of the cap, each declaring its own count: every file is acquired,
/// and no entry is sent twice.
#[tokio::test(flavor = "multi_thread")]
async fn a_declared_set_over_the_cap_is_acquired_in_parts_with_no_reservation_thrown_away() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 2);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(5);
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 5), [ACQUIRED; 5]);
    assert_eq!(entries_sent(&server), [0, 2, 2, 1]);
    let declared: Vec<u32> = server
        .acquisitions()
        .iter()
        .map(|acquisition| acquisition.open.entry_count)
        .collect();
    assert_eq!(declared, [5, 2, 2, 1]);
    assert_eq!(holding(&server, repository.id, &files), [true; 5]);
}

/// Past the cap, a denial in the second part stops a default acquisition: the first part stays
/// held, the second is cancelled, the third never opens, every file gets one event, and nothing is
/// released. The denial's event carries the holder.
#[tokio::test(flavor = "multi_thread")]
async fn a_denial_in_a_later_part_keeps_the_earlier_parts_and_stops_by_default() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 2);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(6);
    let holder = in_memory::branch_id();
    server.answer(
        files[2],
        v1::EntryResult {
            outcome: v1::Outcome::Contention as i32,
            holder: holder.into(),
            holder_owner: String::from("someone"),
            ..v1::EntryResult::default()
        },
    );
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let contention = LoreErrorCode::LockContention;
    assert_eq!(
        reported(&events, 6),
        [
            ACQUIRED,
            ACQUIRED,
            not_acquired(Reason::Contention, contention),
            not_acquired(Reason::Cancelled, contention),
            not_acquired(Reason::NotOpened, contention),
            not_acquired(Reason::NotOpened, contention),
        ]
    );
    assert_eq!(entries_sent(&server), [0, 2, 2]);
    assert_eq!(
        holding(&server, repository.id, &files),
        [true, true, false, false, false, false]
    );
    assert!(server.releases().is_empty());
    let denial = events
        .iter()
        .find_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) if data.path.as_str() == "f2" => Some(data),
            _ => None,
        })
        .expect("the denial's event");
    assert_eq!(denial.holder_branch, holder);
    assert_eq!(denial.holder.as_str(), "someone");
    assert_eq!(denial.latest, Hash::default());
}

/// With `partial`, every part runs past a denial and keeps its grants.
#[tokio::test(flavor = "multi_thread")]
async fn with_partial_every_part_runs_and_keeps_its_grants() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 2);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(6);
    server.answer(files[2], denied(v1::Outcome::Contention));
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let mut expected = [ACQUIRED; 6];
    expected[2] = not_acquired(Reason::Contention, LoreErrorCode::LockContention);
    assert_eq!(reported(&events, 6), expected);
    assert_eq!(
        holding(&server, repository.id, &files),
        [true, true, false, true, true, true]
    );
}

/// A file the branch already holds is reported already held, apart from the acquired, and an
/// acquisition whose every grant is already held closes without confirming.
#[tokio::test(flavor = "multi_thread")]
async fn already_held_files_are_reported_as_already_held() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    for every in [false, true] {
        let server = ScriptedLockServer::new();
        let files = files(2);
        server.answer(files[0], already_held());
        if every {
            server.answer(files[1], already_held());
        }
        let (acquired, events) = acquire_on(
            &server,
            &one_route(&repository, &files),
            &AcquirePolicy::default(),
        )
        .await;
        acquired.expect("the acquisition");
        let second = if every {
            Reported::AlreadyHeld
        } else {
            ACQUIRED
        };
        assert_eq!(reported(&events, 2), [Reported::AlreadyHeld, second]);
        assert_eq!(server.acquisitions()[0].confirmed, !every);
    }
}

/// A later part that meets a server with a lower cap is refused at its open, cut again at that cap,
/// and the set is still acquired in full.
#[tokio::test(flavor = "multi_thread")]
async fn a_later_part_meeting_a_lower_cap_is_cut_again() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 3);
    server.cap_entries_from(2, 1);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(5);
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 5), [ACQUIRED; 5]);
    assert_eq!(entries_sent(&server), [0, 3, 0, 1, 1]);
    assert_eq!(holding(&server, repository.id, &files), [true; 5]);
}

/// A refusal naming a cap of zero, or a cap not below the size of the part it refused, fails the
/// part without opening another, and the acquisition fails as oversized.
#[tokio::test(flavor = "multi_thread")]
async fn a_cap_that_cannot_cut_the_part_fails_it_without_looping() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    for cap in [0, 2] {
        let server = ScriptedLockServer::new();
        server.fail_acquisition(0, entry_cap_refusal(cap));
        let files = files(2);
        let (acquired, events) =
            acquire_on(&server, &one_route(&repository, &files), &partial()).await;
        assert!(acquired.is_err_and(|err| err.is_oversized()), "cap {cap}");
        assert_eq!(server.acquisitions().len(), 1, "cap {cap}");
        assert_eq!(
            reported(&events, 2),
            [not_acquired(Reason::Cancelled, LoreErrorCode::Oversized); 2],
            "cap {cap}"
        );
    }
}

/// A part that fails without deciding its files stops the acquisition under both policies, with
/// the failure's code, and the earlier parts stay held.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_part_stops_the_acquisition_under_both_policies() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    for policy in [AcquirePolicy::default(), partial()] {
        let server = ScriptedLockServer::new();
        server.cap_entries_from(0, 2);
        server.fail_acquisition(2, tonic::Status::unavailable("going away"));
        let files = files(6);
        let (acquired, events) =
            acquire_on(&server, &one_route(&repository, &files), &policy).await;
        assert!(acquired.is_err_and(|err| err.is_disconnected()));
        let failed = LoreErrorCode::Disconnected;
        assert_eq!(
            reported(&events, 6),
            [
                ACQUIRED,
                ACQUIRED,
                not_acquired(Reason::Cancelled, failed),
                not_acquired(Reason::Cancelled, failed),
                not_acquired(Reason::NotOpened, failed),
                not_acquired(Reason::NotOpened, failed),
            ],
            "partial: {}",
            policy.partial
        );
        assert_eq!(server.acquisitions().len(), 3);
    }
}

/// A failure that stops a partial acquisition gives its code, though an earlier part had a
/// denial.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopping_failure_wins_over_an_earlier_denial_under_partial() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 2);
    server.fail_acquisition(2, tonic::Status::unavailable("going away"));
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(4);
    server.answer(files[0], denied(v1::Outcome::ChainBehind));
    let (acquired, _) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
}

/// A part that fails after the server denied a file still reports the denial with its payload.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_part_keeps_the_payload_of_its_denials() {
    let server = ScriptedLockServer::new();
    server.fail_acquisition_after(0, 1, tonic::Status::unavailable("going away"));
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(2);
    let holder = in_memory::branch_id();
    server.answer(
        files[0],
        v1::EntryResult {
            outcome: v1::Outcome::Contention as i32,
            holder: holder.into(),
            holder_owner: String::from("someone"),
            ..v1::EntryResult::default()
        },
    );
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    let denial = events
        .iter()
        .find_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) if data.path.as_str() == "f0" => Some(data),
            _ => None,
        })
        .expect("the denial's event");
    assert_eq!(denial.reason, Reason::Contention as u8);
    assert_eq!(denial.holder_branch, holder);
    assert_eq!(denial.holder.as_str(), "someone");
}

/// An acquisition whose lock store becomes unavailable once the server has opened it, part way
/// through its results, fails as unavailable in one attempt, with each of its files.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_whose_store_becomes_unavailable_mid_stream_is_unavailable() {
    let server = ScriptedLockServer::new();
    server.fail_acquisition_after(0, 1, lock_store_unavailable());
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(2);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_unavailable()));
    assert_eq!(server.acquisitions().len(), 1);
    let codes: Vec<LoreErrorCode> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) => Some(data.error_code),
            _ => None,
        })
        .collect();
    assert_eq!(codes, [LoreErrorCode::Unavailable; 2]);
}

/// Under `partial`, a path the client found no entry for is denied, and the routes are still
/// acquired; the call fails as file not found.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_side_denial_lets_a_partial_acquisition_run() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let mut routes = one_route(&repository, &files(1));
    routes
        .no_entry
        .push((String::from("f1"), NoEntry::NotInRevision));
    let (acquired, events) = acquire_on(&server, &routes, &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_file_not_found()));
    assert_eq!(
        reported(&events, 2),
        [
            ACQUIRED,
            not_acquired(Reason::NotInBranch, LoreErrorCode::FileNotFound)
        ]
    );
}

/// A reservation that lapsed before the confirm is reported not confirmed, exits as contention,
/// and stops a default acquisition.
#[tokio::test(flavor = "multi_thread")]
async fn a_lapsed_reservation_stops_a_default_acquisition() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 2);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(4);
    server.lapse(files[1]);
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let contention = LoreErrorCode::LockContention;
    assert_eq!(
        reported(&events, 4),
        [
            ACQUIRED,
            not_acquired(Reason::NotConfirmed, contention),
            not_acquired(Reason::NotOpened, contention),
            not_acquired(Reason::NotOpened, contention),
        ]
    );
}

/// The files whose grants didn't hold, named across several `NotTaken` batches before
/// `Confirmed`, are each reported as not taken, and the rest acquired.
#[tokio::test(flavor = "multi_thread")]
async fn files_not_taken_across_batches_are_each_reported() {
    let server = ScriptedLockServer::new();
    server.batch_not_taken(1);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(4);
    server.lapse(files[0]);
    server.lapse(files[2]);
    server.leave_unmoved(files[3]);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let contention = LoreErrorCode::LockContention;
    assert_eq!(
        reported(&events, 4),
        [
            not_acquired(Reason::NotConfirmed, contention),
            ACQUIRED,
            not_acquired(Reason::NotConfirmed, contention),
            not_acquired(Reason::NotMoved, contention),
        ]
    );
}

/// A `Confirmed` whose counts differ from the files its `NotTaken` batches named leaves what the
/// confirm took unknown, so the part is read back through `Status`, as after a broken stream, and
/// a file a batch named keeps that reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_miscounting_its_batches_is_read_back_through_status() {
    let server = ScriptedLockServer::new();
    server.miscount_not_taken();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(2);
    server.lapse(files[1]);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_internal()));
    assert_eq!(server.statuses().len(), 1);
    assert_eq!(
        reported(&events, 2),
        [
            ACQUIRED,
            not_acquired(Reason::NotConfirmed, LoreErrorCode::LockContention)
        ]
    );
}

/// A result the server sends at the confirm, replacing a grant with a denial, decides the part:
/// the file is reported denied and a default acquisition stops there.
#[tokio::test(flavor = "multi_thread")]
async fn a_denial_replacing_a_grant_at_the_confirm_stops_a_default_acquisition() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 1);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(2);
    server.replace_at_confirm(files[0], denied(v1::Outcome::Contention));
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let contention = LoreErrorCode::LockContention;
    assert_eq!(
        reported(&events, 2),
        [
            not_acquired(Reason::Contention, contention),
            not_acquired(Reason::NotOpened, contention),
        ]
    );
    assert_eq!(entries_sent(&server), [0, 1]);
}

/// A part of more files than the client queues ahead of the transport sends every entry while it
/// reads the results, and acquires every file.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_past_the_request_queue_acquires_every_file() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(300);
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    acquired.expect("the acquisition");
    assert!(
        reported(&events, 300)
            .iter()
            .all(|report| *report == ACQUIRED)
    );
    assert_eq!(entries_sent(&server), [300]);
}

/// A lock that didn't move at the confirm is reported not moved, and exits as contention.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_did_not_move_exits_as_contention() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(1);
    server.leave_unmoved(files[0]);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    assert_eq!(
        reported(&events, 1),
        [not_acquired(
            Reason::NotMoved,
            LoreErrorCode::LockContention
        )]
    );
}

/// The messages of an acquisition's denials and warnings read the chain latests they name
/// together, at most [`DEFAULT_HISTORY_WALK_CONCURRENCY`] at once: with more files than that, each
/// naming a chain latest of its own, behind, indeterminate, or granted under advisory policy where
/// strict policy finds it behind, that many reads of them are in flight at once, and never more.
#[tokio::test(flavor = "multi_thread")]
async fn the_chain_latests_denials_name_are_read_together_within_the_bound() {
    let server = ScriptedLockServer::new();
    let count = DEFAULT_HISTORY_WALK_CONCURRENCY + 6;
    let (repository, counting, latests) = LORE_CONTEXT
        .scope(setup_test_execution(), async {
            let (immutable, mutable, _) = test_store_create().await.expect("making test stores");
            let (stores, counting) = counted_stores_over(immutable, mutable);
            let repository =
                in_memory::repository(stores.immutable.clone(), stores.mutable.clone());
            let mut latests = Vec::with_capacity(count);
            for at in 0..count {
                let state = State::new();
                let name = format!("latest{at}.bin");
                in_memory::add(
                    &state,
                    repository.clone(),
                    ROOT_NODE,
                    in_memory::file(&name),
                    &name,
                )
                .await;
                latests.push(
                    in_memory::commit(&repository, &state, Hash::default(), in_memory::branch_id())
                        .await,
                );
            }
            (repository, counting, latests)
        })
        .await;
    let files = files(count);
    let scope = default_scope_id(repository.id);
    let answers = [
        (v1::Outcome::ChainBehind, v1::Outcome::ChainBehind),
        (v1::Outcome::Indeterminate, v1::Outcome::Indeterminate),
        (v1::Outcome::Granted, v1::Outcome::ChainBehind),
    ];
    for (at, (file, latest)) in files.iter().zip(&latests).enumerate() {
        let (outcome, strict_outcome) = answers[at % answers.len()];
        server.answer(
            *file,
            v1::EntryResult {
                outcome: outcome as i32,
                strict_outcome: strict_outcome as i32,
                latest: (*latest).into(),
                scope_id: scope.into(),
                ..v1::EntryResult::default()
            },
        );
    }
    counting.hold_reads_of(latests.iter().copied());
    let releaser = {
        let counting = counting.clone();
        lore_base::lore_spawn!(async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while counting.most_held() < DEFAULT_HISTORY_WALK_CONCURRENCY
                && std::time::Instant::now() < deadline
            {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let held = counting.most_held();
            counting.release_reads();
            held
        })
    };
    let partial = AcquirePolicy {
        partial: true,
        ..AcquirePolicy::default()
    };
    let (acquired, _) = acquire_on(&server, &one_route(&repository, &files), &partial).await;
    assert!(acquired.is_err());
    assert_eq!(
        releaser.await.expect("The releaser failed"),
        DEFAULT_HISTORY_WALK_CONCURRENCY
    );
    assert_eq!(counting.most_held(), DEFAULT_HISTORY_WALK_CONCURRENCY);
}

/// Two denials in one part fail the acquisition with the code of the first in file-id order, and
/// each event carries its own reason and code; a branch behind carries the chain latest and the
/// scope.
#[tokio::test(flavor = "multi_thread")]
async fn two_denials_in_one_part_exit_with_the_first_in_file_order() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(2);
    let scope = default_scope_id(repository.id);
    server.answer(files[0], denied(v1::Outcome::Indeterminate));
    server.answer(
        files[1],
        v1::EntryResult {
            outcome: v1::Outcome::ChainBehind as i32,
            latest: Hash::from_u64(9).into(),
            scope_id: scope.into(),
            ..v1::EntryResult::default()
        },
    );
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_lock_indeterminate()));
    assert_eq!(
        reported(&events, 2),
        [
            not_acquired(Reason::Indeterminate, LoreErrorCode::LockIndeterminate),
            not_acquired(Reason::ChainBehind, LoreErrorCode::LockChainBehind),
        ]
    );
    let behind = events
        .iter()
        .find_map(|event| match event {
            LoreEvent::LockFileNotAcquired(data) if data.path.as_str() == "f1" => Some(data),
            _ => None,
        })
        .expect("the behind file's event");
    assert_eq!(behind.latest, Hash::from_u64(9));
    assert_eq!(behind.scope, scope);
    assert_eq!(behind.holder_branch, BranchId::default());
}

/// A confirm whose answer is lost after the server applied it is read back through one `Status`
/// request carrying the part's files: they are reported acquired, and the failure stops the
/// acquisition.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_confirm_the_server_applied_reports_the_files_acquired() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::DropAfterHolding);
    let files = files(3);
    let routes = one_route(&repository, &files);
    let (acquired, events) = acquire_on(&server, &routes, &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(reported(&events, 3), [ACQUIRED; 3]);
    let statuses = server.statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(
        statuses[0].1.scope_id.as_ref(),
        routes.repositories[0].scope.as_ref()
    );
    assert_eq!(statuses[0].1.file_ids.len(), 3);
}

/// A confirm that promotes some entries and then fails reports, after the `Status` read, the
/// promoted files acquired and the rest cancelled with their part.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirm_failing_partway_reports_what_it_took() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::DropAfterHolding);
    let files = files(2);
    server.lapse(files[1]);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 2),
        [
            ACQUIRED,
            not_acquired(Reason::Cancelled, LoreErrorCode::Disconnected)
        ]
    );
}

/// A file the confirm's `NotTaken` batches name as not confirmed, on a confirm whose answer is then
/// lost, is reported as not confirmed after the read back, not as cancelled with its part.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_named_not_taken_before_a_lost_confirm_keeps_its_reason() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::DropAfterNotTaken);
    let files = files(2);
    server.lapse(files[1]);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 2),
        [
            ACQUIRED,
            not_acquired(Reason::NotConfirmed, LoreErrorCode::LockContention)
        ]
    );
}

/// After a failed confirm, a file the branch still holds as an unconfirmed reservation is reported
/// unknown, as the confirm may yet land.
#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_reservation_after_a_failed_confirm_is_unknown() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::DropAfterHolding);
    let files = files(2);
    server.report_unconfirmed(files[1]);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 2),
        [
            ACQUIRED,
            not_acquired(Reason::Unknown, LoreErrorCode::Disconnected)
        ]
    );
}

/// After a failed confirm, a file the branch holds confirmed for another user than the caller,
/// as when another user takes it on the branch before the read back, is reported cancelled with its
/// part, not acquired.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_another_user_holds_on_the_branch_after_a_failed_confirm_is_not_acquired() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.serve_as("me");
    server.confirm_with(repository.id, ConfirmReply::DropAfterHolding);
    let files = files(2);
    server.hold_for(
        repository.id,
        files[1],
        in_memory::branch_id().into(),
        "someone else",
    );
    let policy = AcquirePolicy {
        partial: true,
        own: named("me"),
        ..AcquirePolicy::default()
    };
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &policy).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 2),
        [
            ACQUIRED,
            not_acquired(Reason::Cancelled, LoreErrorCode::Disconnected)
        ]
    );
}

/// After a failed confirm of an acquisition for another user, a file the branch holds confirmed
/// for that user is acquired, and one it holds for the caller is not.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_failed_confirm_only_a_file_held_for_the_owner_is_acquired() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.serve_as("admin");
    server.confirm_with(repository.id, ConfirmReply::DropAfterHolding);
    let files = files(2);
    server.hold_for(
        repository.id,
        files[0],
        in_memory::branch_id().into(),
        "alice",
    );
    server.hold_for(
        repository.id,
        files[1],
        in_memory::branch_id().into(),
        "admin",
    );
    let policy = AcquirePolicy {
        partial: true,
        owner: String::from("alice"),
        ..AcquirePolicy::default()
    };
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &policy).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 2),
        [
            ACQUIRED,
            not_acquired(Reason::Cancelled, LoreErrorCode::Disconnected)
        ]
    );
}

/// After a failed confirm, a file the branch holds confirmed, where the caller's id is empty and
/// names no user to compare the holder with, is reported unknown.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_file_after_a_failed_confirm_with_no_caller_id_is_unknown() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::DropAfterHolding);
    let files = files(1);
    let policy = AcquirePolicy {
        partial: true,
        own: named(""),
        ..AcquirePolicy::default()
    };
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &policy).await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 1),
        [not_acquired(Reason::Unknown, LoreErrorCode::Disconnected)]
    );
}

/// A failed `Status` read after a failed confirm reports each reserved file of the part unknown,
/// with the failure's code, and a file the branch already held as already held.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_status_read_reports_the_part_unknown_but_already_held_files() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::DropWithoutHolding);
    server.fail_status();
    let files = files(3);
    server.answer(files[0], already_held());
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 3),
        [
            Reported::AlreadyHeld,
            not_acquired(Reason::Unknown, LoreErrorCode::Disconnected),
            not_acquired(Reason::Unknown, LoreErrorCode::Disconnected),
        ]
    );
}

/// An already-held file of a part whose confirm failed, which the `Status` read shows held by no
/// one else, is still reported already held.
#[tokio::test(flavor = "multi_thread")]
async fn an_already_held_file_in_a_failed_part_is_reported_already_held() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::DropWithoutHolding);
    let files = files(2);
    server.answer(files[0], already_held());
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_disconnected()));
    assert_eq!(
        reported(&events, 2),
        [
            Reported::AlreadyHeld,
            not_acquired(Reason::Cancelled, LoreErrorCode::Disconnected)
        ]
    );
}

/// A part the server refuses at its confirm because the branch moved holds nothing from that part,
/// reads no `Status`, and stops a partial acquisition.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_moved_part_stops_a_partial_acquisition_with_nothing_held() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.confirm_with(repository.id, ConfirmReply::BranchMoved);
    let files = files(2);
    let (acquired, events) = acquire_on(&server, &one_route(&repository, &files), &partial()).await;
    assert!(acquired.is_err_and(|err| err.is_branch_advanced()));
    assert_eq!(
        reported(&events, 2),
        [not_acquired(Reason::Cancelled, LoreErrorCode::BranchAdvanced); 2]
    );
    assert_eq!(holding(&server, repository.id, &files), [false, false]);
    assert!(server.statuses().is_empty());
}

/// A part the server throttles at its open is opened again, and is acquired.
#[tokio::test(flavor = "multi_thread")]
async fn a_throttled_part_is_retried() {
    let server = ScriptedLockServer::new();
    server.fail_acquisition(0, tonic::Status::resource_exhausted("slow down"));
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(2);
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 2), [ACQUIRED; 2]);
    assert_eq!(entries_sent(&server), [0, 2]);
}

/// A part the server throttles after answering some of its entries is opened again and decided
/// afresh: a grant of the first attempt that the second denies cancels the part under the default
/// policy.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_throttled_mid_stream_is_decided_afresh() {
    let server = ScriptedLockServer::new();
    server.fail_acquisition_after(0, 1, tonic::Status::resource_exhausted("slow down"));
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(2);
    server.answer_from(1, files[0], denied(v1::Outcome::Contention));
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let contention = LoreErrorCode::LockContention;
    assert_eq!(
        reported(&events, 2),
        [
            not_acquired(Reason::Contention, contention),
            not_acquired(Reason::Cancelled, contention),
        ]
    );
    let acquisitions = server.acquisitions();
    assert_eq!(acquisitions.len(), 2);
    assert!(
        acquisitions
            .iter()
            .all(|acquisition| !acquisition.confirmed)
    );
}

/// A part throttled after the server granted its first entry is decided only on the second
/// attempt's results, answered last first: the stale grant from the first attempt doesn't end the
/// decision before the second attempt denies that entry, so the part is cancelled, not confirmed.
#[tokio::test(flavor = "multi_thread")]
async fn a_retried_part_forgets_the_decisions_of_its_first_attempt() {
    let server = ScriptedLockServer::new();
    server.fail_acquisition_after(0, 1, tonic::Status::resource_exhausted("slow down"));
    server.answer_last_first_from(1);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(3);
    server.answer_from(1, files[0], denied(v1::Outcome::Contention));
    let (acquired, events) = acquire_on(
        &server,
        &one_route(&repository, &files),
        &AcquirePolicy::default(),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let contention = LoreErrorCode::LockContention;
    assert_eq!(
        reported(&events, 3),
        [
            not_acquired(Reason::Contention, contention),
            not_acquired(Reason::Cancelled, contention),
            not_acquired(Reason::Cancelled, contention),
        ]
    );
    let acquisitions = server.acquisitions();
    assert_eq!(acquisitions.len(), 2);
    assert!(
        acquisitions
            .iter()
            .all(|acquisition| !acquisition.confirmed)
    );
}

/// Across repositories, each takes its own transaction, one after another: a denial in the
/// second stops a default acquisition there, and the first keeps its lock.
#[tokio::test(flavor = "multi_thread")]
async fn repositories_are_acquired_one_after_another_and_nothing_is_given_back() {
    let server = ScriptedLockServer::new();
    let (first, second) = LORE_CONTEXT
        .scope(setup_test_execution(), async {
            (repository().await, repository().await)
        })
        .await;
    let (taken, refused) = (file_id(), file_id());
    server.answer(refused, denied(v1::Outcome::ChainBehind));
    let branch = in_memory::branch_id();
    let routes = Routes {
        repositories: vec![
            route_of(&first, branch, &[taken]),
            route_of(&second, branch, &[refused]),
        ],
        no_entry: Vec::new(),
    };
    let (acquired, _) = acquire_on(&server, &routes, &AcquirePolicy::default()).await;
    assert!(acquired.is_err_and(|err| err.is_lock_chain_behind()));
    let acquisitions = server.acquisitions();
    assert_eq!(acquisitions.len(), 2);
    assert!(acquisitions[0].confirmed && !acquisitions[1].confirmed);
    assert!(server.holder(first.id, taken.as_ref()).is_some());
    assert!(server.releases().is_empty());
}

/// A cancel while an acquisition waits for its results closes it without `Confirm`, so it takes
/// no lock, and the acquisition ends cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_before_the_confirm_closes_the_acquisition() {
    let server = ScriptedLockServer::new();
    server.withhold_results();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let routes = one_route(&repository, &[file_id()]);
    let locks = locks_for(&server, &routes.repositories).await;
    let cancellation = lore_revision::runtime::Cancellation::new();
    let acquiring = lore_base::lore_spawn!(LORE_CONTEXT.scope(
        crate::helper::cancellable_test_execution(cancellation.clone()),
        async move {
            lore_revision::lock::causal_client::acquire(
                &routes,
                &AcquirePolicy::default(),
                connecting(&locks),
            )
            .await
        }
    ));
    assert!(
        eventually(|| server
            .acquisitions()
            .first()
            .is_some_and(|acquisition| acquisition.ended_entries))
        .await,
        "the entries never arrived"
    );
    cancellation.cancel();
    let acquired = acquiring.await.expect("joins");
    assert!(acquired.is_err_and(|err| err.is_cancelled()));
    assert!(
        eventually(|| server.acquisitions()[0].closed).await,
        "the acquisition never closed"
    );
    assert!(!server.acquisitions()[0].confirmed);
}

/// A path behind a link that doesn't follow its parent's branches answers `NOT_IN_BRANCH` from the
/// client: under the default policy, the acquisition fails before it asks for any lock, and every
/// other file is reported never opened.
#[tokio::test(flavor = "multi_thread")]
async fn an_unfollowed_link_denies_with_no_request() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let routes = Routes {
        repositories: vec![route_of(&repository, in_memory::branch_id(), &[file_id()])],
        no_entry: vec![(
            String::from("f1"),
            NoEntry::Unfollowed {
                mount: String::from("lib"),
                pin: Hash::from_u64(1),
            },
        )],
    };
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let (acquired, events) = crate::helper::recorded(
        LoreGlobalArgs::default(),
        lore_revision::lock::causal_client::acquire(&routes, &AcquirePolicy::default(), |_| {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Err::<Arc<dyn Lock>, _>(ProtocolError::internal(
                "no lock service",
            )))
        }),
    )
    .await;
    assert!(acquired.is_err_and(|err| err.is_file_not_found()));
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 0);
    let not_found = LoreErrorCode::FileNotFound;
    assert_eq!(
        reported(&events, 2),
        [
            not_acquired(Reason::NotOpened, not_found),
            not_acquired(Reason::NotInBranch, not_found),
        ]
    );
}

/// Each denial fails the acquisition with its own error: `NOT_IN_BRANCH` as file not found and
/// `NOT_UNMERGEABLE` as invalid arguments, and an outcome the client doesn't know as contention.
#[tokio::test(flavor = "multi_thread")]
async fn each_denial_fails_with_its_own_error() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    for (outcome, is_expected) in [
        (
            v1::Outcome::ChainBehind as i32,
            AcquireError::is_lock_chain_behind as fn(&AcquireError) -> bool,
        ),
        (
            v1::Outcome::Contention as i32,
            AcquireError::is_lock_contention,
        ),
        (
            v1::Outcome::Indeterminate as i32,
            AcquireError::is_lock_indeterminate,
        ),
        (
            v1::Outcome::NotInBranch as i32,
            AcquireError::is_file_not_found,
        ),
        (
            v1::Outcome::NotUnmergeable as i32,
            AcquireError::is_invalid_arguments,
        ),
        (99, AcquireError::is_lock_contention),
    ] {
        let server = ScriptedLockServer::new();
        let refused = file_id();
        server.answer(
            refused,
            v1::EntryResult {
                outcome,
                ..v1::EntryResult::default()
            },
        );
        let (acquired, _) = acquire_on(
            &server,
            &one_route(&repository, &[refused]),
            &AcquirePolicy::default(),
        )
        .await;
        assert!(acquired.is_err_and(|err| is_expected(&err)), "{outcome}");
    }
}

/// A release whose released files can't be named, here because the call is cancelled while the
/// walk that names them passes a block of nodes, still reports each, by its id, and fails first as
/// the release failed, then as the naming failed.
#[tokio::test(flavor = "multi_thread")]
async fn released_files_that_cant_be_named_are_reported_by_id() {
    let (repository, tree) = two_blocks().await;
    let unknown = file_id();
    let cancellation = lore_revision::runtime::Cancellation::new();
    cancellation.cancel();
    for release_failed in [false, true] {
        let result = if release_failed {
            Err(lore_transport::CausalLockError::from(
                lore_base::error::Disconnected,
            ))
        } else {
            Ok(())
        };
        let (reported, events) = crate::helper::recorded_cancellable(
            cancellation.clone(),
            lore_revision::lock::file::release::report_released(
                &repository,
                &tree,
                vec![bytes::Bytes::copy_from_slice(unknown.as_ref())],
                result,
            ),
        )
        .await;
        let named: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                LoreEvent::LockFileRelease(data) => Some(data.path.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(named, [format!("file {unknown}")]);
        if release_failed {
            assert!(reported.is_err_and(|err| err.is_disconnected()));
        } else {
            assert!(reported.is_err_and(|err| err.is_cancelled()));
        }
    }
}

/// A status asks the repositories of its routes together, with one request each, and reports the
/// locks of all of them. Where one can't be reached, it fails so and reports none.
#[tokio::test(flavor = "multi_thread")]
async fn a_status_asks_the_repositories_together() {
    let (first, second) = LORE_CONTEXT
        .scope(setup_test_execution(), async {
            (repository().await, repository().await)
        })
        .await;
    let files = files(2);
    let branch = BranchId::from([1; 16]);
    let mut routes = Routes {
        repositories: vec![
            route_of(&first, branch, &files[..1]),
            route_of(&second, branch, &files[1..]),
        ],
        no_entry: Vec::new(),
    };
    routes.repositories[1].entries[0].path = String::from("f1");
    for served in [2, 1] {
        let server = ScriptedLockServer::new();
        server.gather_statuses(served);
        for route in &routes.repositories {
            server.hold(route.repository.id, route.entries[0].file_id, branch.into());
        }
        let protocol = HeldProtocol::holding_environment().serving_locks(
            EnvironmentConfig::default(),
            locks_for(&server, &routes.repositories[..served]).await,
        );
        let remote = Connection::detached_protocol(Arc::new(protocol));
        let (status, events) = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            crate::helper::recorded(
                LoreGlobalArgs::default(),
                lore_revision::lock::causal_client::status(&remote, &routes),
            ),
        )
        .await
        .expect("the requests don't wait for one another");

        let reported: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                LoreEvent::LockFileStatus(data) => Some(data.path.to_string()),
                _ => None,
            })
            .collect();
        if served == 2 {
            assert!(status.is_ok(), "{status:?}");
            assert_eq!(reported, ["f0", "f1"]);
        } else {
            assert!(status.is_err_and(|failure| failure.is_disconnected()));
            assert_eq!(reported, [] as [String; 0]);
        }
        assert_eq!(server.statuses().len(), served);
    }
}

/// A renewal asks each repository of its routes on the route's branch, with one request each, and
/// reports the files of all of them together. Where a repository can't be reached or refuses the
/// renewal, it fails so, and reports the files of the repositories before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_reports_the_repositories_before_the_one_that_fails() {
    let (first, second) = LORE_CONTEXT
        .scope(setup_test_execution(), async {
            (repository().await, repository().await)
        })
        .await;
    let files = files(2);
    let branches = [BranchId::from([1; 16]), BranchId::from([2; 16])];
    let mut routes = Routes {
        repositories: vec![
            route_of(&first, branches[0], &files[..1]),
            route_of(&second, branches[1], &files[1..]),
        ],
        no_entry: Vec::new(),
    };
    routes.repositories[1].entries[0].path = String::from("f1");
    for (served, refused, finished) in [(2, false, 2), (1, false, 1), (2, true, 1)] {
        let server = ScriptedLockServer::new();
        for (route, branch) in routes.repositories.iter().zip(branches) {
            server.hold(route.repository.id, route.entries[0].file_id, branch.into());
        }
        if refused {
            server.fail_renewals_of(second.id, tonic::Status::permission_denied("refused"));
        }
        let protocol = HeldProtocol::holding_environment().serving_locks(
            EnvironmentConfig::default(),
            locks_for(&server, &routes.repositories[..served]).await,
        );
        let remote = Connection::detached_protocol(Arc::new(protocol));
        let (renewed, events) = crate::helper::recorded(
            LoreGlobalArgs::default(),
            lore_revision::lock::causal_client::renew(&remote, &routes),
        )
        .await;
        assert_eq!(renewed.as_ref().ok(), (finished == 2).then_some(&true));
        let failure = renewed.err();
        if let Some(failure) = failure {
            assert!(if refused {
                failure.is_not_authorized()
            } else {
                failure.is_disconnected()
            });
        }
        let reported: Vec<(String, u64)> = events
            .iter()
            .filter_map(|event| match event {
                LoreEvent::LockFileRenew(data) => Some((data.path.to_string(), data.expires_at)),
                _ => None,
            })
            .collect();
        let expected = [("f0", RENEWED_UNTIL), ("f1", RENEWED_UNTIL)]
            .map(|(path, expires_at)| (path.to_string(), expires_at));
        assert_eq!(reported, expected[..finished]);
        let asked: Vec<bytes::Bytes> = server
            .renewals()
            .into_iter()
            .map(|request| request.branch)
            .collect();
        let expected = branches.map(bytes::Bytes::from);
        assert_eq!(asked, expected[..finished]);
    }
}

/// A renewal gives each file its own answer where the files' order by id differs from their order by
/// path, by which it reports them.
#[tokio::test]
async fn a_renewal_matches_answers_to_files_named_in_another_order() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let branch = BranchId::from([1; 16]);
    let files = files(4);
    let mut route = route_of(&repository, branch, &files);
    for (entry, path) in route.entries.iter_mut().zip(["d", "b", "c", "a"]) {
        entry.path = path.to_owned();
    }
    let server = ScriptedLockServer::new();
    for file in [files[0], files[2], files[3]] {
        server.hold(repository.id, file, branch.into());
    }
    let routes = Routes {
        repositories: vec![route],
        no_entry: Vec::new(),
    };
    let protocol = HeldProtocol::holding_environment().serving_locks(
        EnvironmentConfig::default(),
        locks_for(&server, &routes.repositories).await,
    );
    let remote = Connection::detached_protocol(Arc::new(protocol));

    let (renewed, events) = crate::helper::recorded(
        LoreGlobalArgs::default(),
        lore_revision::lock::causal_client::renew(&remote, &routes),
    )
    .await;

    assert_eq!(renewed.ok(), Some(false));
    let reported: Vec<(bool, String)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileRenew(data) => Some((true, data.path.to_string())),
            LoreEvent::LockFileNotRenewed(data) => Some((false, data.path.to_string())),
            _ => None,
        })
        .collect();
    let expected = [(true, "a"), (true, "c"), (true, "d"), (false, "b")];
    assert_eq!(
        reported,
        expected.map(|(renewed, path)| (renewed, path.to_owned()))
    );
}

/// The locks a renewal renewed are reported by their files' ids where naming the files fails, and
/// the call fails as the naming did.
#[tokio::test]
async fn renewed_locks_are_reported_by_id_where_naming_them_fails() {
    let (repository, tree) = two_blocks().await;
    let file = file_id();
    let cancellation = lore_revision::runtime::Cancellation::new();
    cancellation.cancel();
    let (reported, events) = crate::helper::recorded_cancellable(
        cancellation,
        lore_revision::lock::causal_client::report_renewed(
            &repository,
            &tree,
            &[file],
            &[RENEWED_UNTIL],
        ),
    )
    .await;
    assert!(reported.is_err_and(|err| err.is_cancelled()));
    let named: Vec<(String, u64)> = events
        .iter()
        .filter_map(|event| match event {
            LoreEvent::LockFileRenew(data) => Some((data.path.to_string(), data.expires_at)),
            _ => None,
        })
        .collect();
    assert_eq!(named, [(format!("file {file}"), RENEWED_UNTIL)]);
}

/// The caller whose locks a renewal lists is the identity its connection acts as, also where the
/// call resolved no user ID of its own. A connection without an identity lists the locks held for
/// the user a server without authentication records. The files come in ascending order of their ids.
#[tokio::test]
async fn the_locks_listed_for_a_renewal_are_those_of_the_connection_s_identity() {
    let server = ScriptedLockServer::new();
    let repository = RepositoryId::from([3; 16]);
    let branch = BranchId::from([1; 16]);
    let files = files(9);
    let owners = ["alice", "bob", lore_revision::lock::UNAUTHENTICATED_USER];
    for (file, owner) in files.iter().zip(owners.into_iter().cycle()) {
        server.hold_for(repository, *file, branch.into(), owner);
    }
    let lock = server.lock(repository).await;

    for (identity, first) in [("alice", 0), ("", 2)] {
        let remote = Connection::detached_ready_as(identity.to_owned(), Vec::new(), Ok(()));
        let listed = LORE_CONTEXT
            .scope(setup_test_execution(), async {
                lore_revision::lore::execution_context()
                    .set_user_id("")
                    .await;
                lore_revision::lock::causal_client::held_for_caller(&remote, lock.as_ref(), branch)
                    .await
            })
            .await
            .expect("the listing");
        let expected = [files[first], files[first + 3], files[first + 6]];
        assert_eq!(listed, expected, "as '{identity}'");
    }
}

/// The branch the tests that move locks move them from.
fn source() -> NamedBranch {
    NamedBranch {
        id: BranchId::from([0xa5; 16]),
        name: String::from("source"),
    }
}

/// The branch the tests that move locks move them to, the one the instance is on.
fn target() -> BranchId {
    BranchId::from([0x5a; 16])
}

/// The routes of `repository` on [`target`], for `files`.
fn target_route(repository: &Arc<RepositoryContext>, files: &[Context]) -> Routes {
    Routes {
        repositories: vec![route_of(repository, target(), files)],
        no_entry: Vec::new(),
    }
}

/// A policy that moves the caller's locks from [`source`] to [`target`].
fn moving() -> AcquirePolicy {
    AcquirePolicy {
        branch: NamedBranch {
            id: target(),
            name: String::new(),
        },
        from: Some(source()),
        ..AcquirePolicy::default()
    }
}

/// A grant that moves the entry's lock, leaving an edit unconcluded on the branch it moves from
/// where `unconcluded`.
fn moved(unconcluded: bool) -> v1::EntryResult {
    v1::EntryResult {
        moved: true,
        source_unconcluded: unconcluded,
        ..v1::EntryResult::default()
    }
}

/// How many log lines of `level` `events` hold.
fn logged(events: &[LoreEvent], level: lore_base::log::LoreLogLevel) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, LoreEvent::Log(log) if log.level == level))
        .count()
}

/// An acquisition that moves locks names the source branch in its `Open`, reports each lock it
/// moved as acquired, and warns once of the file whose edit the source branch keeps.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_lock_is_acquired_and_an_edit_it_leaves_warned_of() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(3);
    server.answer(files[0], moved(false));
    server.answer(files[1], moved(true));
    let (acquired, events) =
        acquire_on(&server, &target_route(&repository, &files), &moving()).await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 3), [ACQUIRED; 3]);
    assert_eq!(
        server.acquisitions()[0].open.branch_from.as_ref(),
        source().id.data()
    );
    assert_eq!(logged(&events, lore_base::log::LoreLogLevel::Warn), 1);
}

/// A set of moved locks larger than the server's cap moves in consecutive parts of the cap, each
/// naming the source branch.
#[tokio::test(flavor = "multi_thread")]
async fn a_set_of_locks_over_the_cap_moves_in_parts() {
    let server = ScriptedLockServer::new();
    server.cap_entries_from(0, 2);
    server.answer_others(moved(false));
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(3);
    let (acquired, events) =
        acquire_on(&server, &target_route(&repository, &files), &moving()).await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 3), [ACQUIRED; 3]);
    assert_eq!(entries_sent(&server), [0, 2, 1]);
    for acquisition in server.acquisitions() {
        assert_eq!(acquisition.open.branch_from.as_ref(), source().id.data());
    }
}

/// A word a shell reads as one word stays as it is, and any other is quoted.
#[test]
fn an_argument_of_a_suggested_command_is_quoted_where_a_shell_would_split_or_expand_it() {
    for (word, argument) in [
        ("art/hero_1.psd", "art/hero_1.psd"),
        ("feature/lighting", "feature/lighting"),
        ("konst/hj\u{e4}lte.psd", "konst/hj\u{e4}lte.psd"),
        ("art/my file.psd", "\"art/my file.psd\""),
        ("art/a&b.psd", "\"art/a&b.psd\""),
        ("art/$a`\"\\.psd", "\"art/\\$a\\`\\\"\\\\.psd\""),
        ("", "\"\""),
    ] {
        assert_eq!(denial::argument(word), argument);
    }
}

/// A repository whose remote holds no source branch has no lock to move there: its files are
/// acquired on a stream that names none.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_branch_the_repository_lacks_moves_nothing() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.fail_acquisition(0, tonic::Status::not_found("Branch not found"));
    let files = files(2);
    let (acquired, events) =
        acquire_on(&server, &target_route(&repository, &files), &moving()).await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 2), [ACQUIRED; 2]);
    let sources: Vec<usize> = server
        .acquisitions()
        .iter()
        .map(|acquisition| acquisition.open.branch_from.len())
        .collect();
    assert_eq!(sources, [16, 0]);
}

/// A policy that moves the caller's locks and takes no new one, as where the command names no path.
fn moving_only() -> AcquirePolicy {
    AcquirePolicy {
        moves_only: true,
        ..moving()
    }
}

/// A move that takes no new lock says so in each `Open`, which names its source: that of a part the
/// server throttled at its open or part way, and that of each part cut at the server's cap.
#[tokio::test(flavor = "multi_thread")]
async fn every_open_of_a_move_that_takes_no_new_lock_says_so() {
    let server = ScriptedLockServer::new();
    server.answer_others(moved(false));
    server.fail_acquisition(0, tonic::Status::resource_exhausted("slow down"));
    server.fail_acquisition_after(1, 1, tonic::Status::resource_exhausted("slow down"));
    server.cap_entries_from(2, 2);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(3);
    let (acquired, events) =
        acquire_on(&server, &target_route(&repository, &files), &moving_only()).await;
    acquired.expect("the acquisition");
    assert_eq!(reported(&events, 3), [ACQUIRED; 3]);
    assert_eq!(entries_sent(&server).len(), 5);
    for acquisition in server.acquisitions() {
        assert_eq!(acquisition.open.branch_from.as_ref(), source().id.data());
        assert!(acquisition.open.moves_only);
    }
}

/// A lock that ended stops no later part of a move that takes no new lock: past the server's cap,
/// the locks of every part move, and the call fails as contention for the one that ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_ended_stops_no_later_part_of_a_move_that_takes_no_new_lock() {
    let server = ScriptedLockServer::new();
    server.answer_others(moved(false));
    server.cap_entries_from(0, 2);
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let files = files(5);
    server.leave_unmoved(files[1]);
    let (acquired, events) =
        acquire_on(&server, &target_route(&repository, &files), &moving_only()).await;
    assert!(acquired.is_err_and(|err| err.is_lock_contention()));
    let not_moved = not_acquired(Reason::NotMoved, LoreErrorCode::LockContention);
    assert_eq!(
        reported(&events, 5),
        [ACQUIRED, not_moved, ACQUIRED, ACQUIRED, ACQUIRED]
    );
    assert_eq!(entries_sent(&server), [0, 2, 2, 1]);
}

/// A source branch the repository lacks once the client has listed its locks fails a move that takes
/// no new lock as not found, with no second `Open`: each file is reported not acquired, and no lock
/// is taken.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_branch_gone_after_the_listing_leaves_no_lock_taken() {
    let server = ScriptedLockServer::new();
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    server.fail_acquisition(0, tonic::Status::not_found("Branch not found"));
    let files = files(2);
    let (acquired, events) =
        acquire_on(&server, &target_route(&repository, &files), &moving_only()).await;
    assert!(acquired.is_err_and(|err| err.is_not_found()));
    assert_eq!(
        reported(&events, 2),
        [not_acquired(Reason::Cancelled, LoreErrorCode::NotFound); 2]
    );
    assert_eq!(server.acquisitions().len(), 1);
    assert_eq!(holding(&server, repository.id, &files), [false; 2]);
}

/// A linked repository on a branch of its own, whatever branch its parent is on, is asked to move
/// no lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_repository_on_a_branch_of_its_own_moves_nothing() {
    let server = ScriptedLockServer::new();
    let (parent, linked) = LORE_CONTEXT
        .scope(setup_test_execution(), async {
            (repository().await, repository().await)
        })
        .await;
    let files = files(2);
    let mut routes = target_route(&parent, &files[..1]);
    let mut pinned = route_of(&linked, BranchId::from([7; 16]), &files[1..]);
    pinned.entries[0].path = String::from("f1");
    routes.repositories.push(pinned);
    let (acquired, _) = acquire_on(&server, &routes, &moving()).await;
    acquired.expect("the acquisition");
    let sources: Vec<(RepositoryId, usize)> = server
        .acquisitions()
        .iter()
        .map(|acquisition| (acquisition.repository, acquisition.open.branch_from.len()))
        .collect();
    assert_eq!(sources, [(parent.id, 16), (linked.id, 0)]);
}

/// After a confirm that got no answer, or that met an unavailable lock store, a lock it moves is
/// acquired where the acquiring branch holds it for the caller, whoever the acquisition is for;
/// unknown where the source branch still holds it, as the confirm may yet land; and not acquired
/// where another branch holds it. A confirm the server answered with another failure leaves the lock
/// the source branch still holds not acquired.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_confirm_tells_a_moved_lock_from_one_still_on_the_source_branch() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let policy = AcquirePolicy {
        owner: String::from("alice"),
        own: named("me"),
        ..moving()
    };
    for (reply, code, source_holds) in [
        (
            ConfirmReply::DropWithoutHolding,
            LoreErrorCode::Disconnected,
            Reason::Unknown,
        ),
        (
            ConfirmReply::Outage,
            LoreErrorCode::Unavailable,
            Reason::Unknown,
        ),
        (
            ConfirmReply::Fail,
            LoreErrorCode::Internal,
            Reason::Cancelled,
        ),
    ] {
        let server = ScriptedLockServer::new();
        server.serve_as("me");
        server.confirm_with(repository.id, reply);
        let files = files(4);
        for file in &files[..3] {
            server.answer(*file, moved(false));
        }
        for (file, branch, user) in [
            (files[0], target(), "me"),
            (files[1], source().id, "me"),
            (files[2], BranchId::from([9; 16]), "someone else"),
            (files[3], target(), "alice"),
        ] {
            server.hold_for(repository.id, file, branch.into(), user);
        }
        let (acquired, events) =
            acquire_on(&server, &target_route(&repository, &files), &policy).await;
        assert!(acquired.is_err());
        assert_eq!(
            reported(&events, 4),
            [
                ACQUIRED,
                not_acquired(source_holds, code),
                not_acquired(Reason::Cancelled, code),
                ACQUIRED
            ],
            "{reply:?}"
        );
    }
}

/// A contended lock can be moved where the caller holds it on another branch, in a repository
/// whose branch is the command's, unless the acquisition already moves that branch's locks.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_callers_lock_on_another_branch_can_be_moved() {
    let repository = LORE_CONTEXT
        .scope(setup_test_execution(), repository())
        .await;
    let own = target();
    let other = source().id;
    let contention = |branch: BranchId, user: &str| v1::EntryResult {
        holder: branch.into(),
        holder_owner: String::from(user),
        ..denied(v1::Outcome::Contention)
    };
    let policy = AcquirePolicy {
        from: None,
        own: named("me"),
        ..moving()
    };
    let route = route_of(&repository, own, &files(1));
    assert!(policy.can_move(&route, &contention(other, "me")));
    assert!(!policy.can_move(&route, &contention(other, "someone else")));
    assert!(!policy.can_move(&route, &contention(own, "me")));
    assert!(!policy.can_move(&route, &denied(v1::Outcome::Contention)));
    let elsewhere = route_of(&repository, BranchId::from([7; 16]), &files(1));
    assert!(!policy.can_move(&elsewhere, &contention(other, "me")));
    assert!(!policy.can_move(&route, &contention(other, UNAUTHENTICATED_USER)));
    let mut unauthenticated = policy.clone();
    unauthenticated.own.unauthenticated = true;
    assert!(unauthenticated.can_move(&route, &contention(other, UNAUTHENTICATED_USER)));
    assert!(!unauthenticated.can_move(&route, &contention(other, "someone else")));
    let asked = AcquirePolicy {
        from: Some(source()),
        ..policy
    };
    assert!(!asked.can_move(&route, &contention(other, "me")));
}

/// Of locks listed together, a named user's is the caller's only where the caller is that user, and
/// one held for `<unknown>` where the server names no user, or names those that sent an identity and
/// the caller sent no identity, or sent `<unknown>` itself.
#[test]
fn the_caller_s_locks_are_told_by_the_users_listed_together() {
    let unnamed = UNAUTHENTICATED_USER;
    for (user, unauthenticated, listed, own) in [
        (
            "alice",
            true,
            vec![unnamed, unnamed],
            vec![unnamed, unnamed],
        ),
        ("alice", true, vec![unnamed, "alice", "bob"], vec!["alice"]),
        ("alice", true, vec![unnamed, "bob"], vec![]),
        ("", true, vec![unnamed, "bob"], vec![unnamed]),
        (unnamed, true, vec![unnamed, "bob"], vec![unnamed]),
        ("alice", false, vec!["alice", unnamed, "bob"], vec!["alice"]),
    ] {
        let locks = OwnLocks {
            user: user.to_owned(),
            unauthenticated,
        };
        let mut kept = listed.clone();
        locks.retain_in(&mut kept, |owner| owner);
        assert_eq!(kept, own, "{user:?} {unauthenticated} {listed:?}");
    }
}

/// A server is known to record the caller by the user they send where it authenticates its callers,
/// and as `<unknown>` where it doesn't and they send no other user.
#[test]
fn the_name_a_server_records_the_caller_by_is_known_where_it_can_be_no_other() {
    let unnamed = UNAUTHENTICATED_USER;
    for (user, unauthenticated, asked, known) in [
        ("alice", false, "alice", true),
        ("alice", false, unnamed, false),
        ("alice", true, "alice", false),
        ("alice", true, unnamed, false),
        ("", true, unnamed, true),
        (unnamed, true, unnamed, true),
    ] {
        let own = OwnLocks {
            user: user.to_owned(),
            unauthenticated,
        };
        let case = format!("{user:?} {unauthenticated} {asked}");
        assert_eq!(own.is_recorded_as(asked), known, "{case}");
    }
}

/// The edits a command carries aren't listed for the warning of the locks it leaves where the
/// instance is connected to a server that doesn't serve causal locks, and are where it has no
/// connection to tell.
#[tokio::test]
async fn edits_are_not_listed_for_a_server_known_to_serve_no_causal_locks() {
    for (remote, listed) in [
        (Ok(lore_transport::Connection::detached(Vec::new())), 0),
        (Err(ProtocolError::from(lore_base::error::NoRemote)), 1),
    ] {
        let (immutable, mutable, execution) = test_store_create().await.expect("the stores");
        let edits = LORE_CONTEXT
            .scope(execution, async {
                let instance = crate::helper::test_repository_create_over_stores_with_remote(
                    immutable,
                    mutable,
                    RepositoryId::from(uuid::Uuid::now_v7()),
                    remote,
                )
                .await;
                crate::dirty_move_fixture::committed(&instance, &["a.txt"]).await;
                crate::helper::test_file_write(&instance.path.join("a.txt"), b"an edit");
                crate::dirty_move_fixture::dirtied(&instance, "a.txt").await;
                lore_revision::lock::causal_client::moves::edits_on(
                    &instance.repository,
                    BranchId::default(),
                )
                .await
                .len()
            })
            .await;
        assert_eq!(edits, listed);
    }
}
