// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::LockResource;
use lore_base::types::RepositoryId;
use lore_error_set::Trace;
use lore_proto::lore::environment::v1 as environment;
use lore_proto::lore::error::v1::ErrorReason;
use lore_proto::lore::lock::v1;
use lore_proto::lore::lock::v1::acquire_request::Msg as Request;
use lore_proto::lore::lock::v1::acquire_response::Msg as Answer;
use lore_transport::CausalLockError;
use lore_transport::Lock;
use lore_transport::error::causal_lock_error;
use lore_transport::error::entry_cap;
use lore_transport::error::original_lock_error;
use lore_transport::grpc::MAX_RECONNECTS_PER_OP;
use lore_transport::grpc::causal_lock_client::AcquireFailure;
use lore_transport::grpc::causal_lock_client::REQUEST_FILES;
use lore_transport::grpc::handle_error;
use lore_transport::test_util::lock_server::ScriptedLockServer;
use lore_transport::test_util::lock_server::branch_moved;
use lore_transport::test_util::lock_server::entry_cap_refusal;
use lore_transport::test_util::lock_server::lock_store_unavailable;
use lore_transport::test_util::lock_server::refusal;
use lore_transport::types::EnvironmentConfig;
use tonic::Status;

/// A `FAILED_PRECONDITION` carrying `reason` as Lore Server encodes a refusal of an acquisition.
fn refused_for(reason: ErrorReason) -> Status {
    refusal(
        tonic::Code::FailedPrecondition,
        "refused",
        reason,
        "lore.error.v1",
        HashMap::new(),
    )
}

/// The causal lock service's refusals map to the errors a client acts on: a moved branch to
/// `BranchAdvanced`, a refused move source to `InvalidArguments`, an order of messages the client
/// must not send to `Internal`, an unavailable lock store to `Unavailable`, and the statuses any
/// call meets as any call's do.
#[test]
fn causal_lock_statuses_map_to_the_errors_a_client_acts_on() {
    assert!(causal_lock_error(branch_moved()).is_branch_advanced());
    assert!(causal_lock_error(refused_for(ErrorReason::MoveSource)).is_invalid_arguments());
    assert!(causal_lock_error(refused_for(ErrorReason::KeyOrder)).is_internal());
    assert!(causal_lock_error(refused_for(ErrorReason::EntryAfterEnd)).is_internal());
    assert!(causal_lock_error(Status::failed_precondition("a hook")).is_internal());
    assert!(causal_lock_error(Status::invalid_argument("both")).is_invalid_arguments());
    assert!(causal_lock_error(Status::permission_denied("no push")).is_not_authorized());
    assert!(causal_lock_error(Status::resource_exhausted("cap")).is_slow_down());
    assert!(causal_lock_error(lock_store_unavailable()).is_unavailable());
    assert!(causal_lock_error(Status::unavailable("going away")).is_disconnected());
    assert!(causal_lock_error(Status::deadline_exceeded("idle")).is_disconnected());
}

/// The original lock service's failure for an unavailable lock store maps to `Unavailable`, and an
/// `UNAVAILABLE` with no reason, with another reason or with that reason of another domain, as any
/// other status, maps as any call's does.
#[test]
fn an_original_lock_status_maps_an_unavailable_store_apart_from_a_dropped_connection() {
    let other = |reason, domain| {
        refusal(
            tonic::Code::Unavailable,
            "going away",
            reason,
            domain,
            HashMap::new(),
        )
    };
    assert!(original_lock_error(lock_store_unavailable()).is_unavailable());
    for dropped in [
        Status::unavailable("going away"),
        other(ErrorReason::Unspecified, "lore.error.v1"),
        other(ErrorReason::LockStoreUnavailable, "example.com"),
    ] {
        assert!(original_lock_error(dropped).is_disconnected());
    }
    assert!(original_lock_error(Status::permission_denied("no")).is_not_authorized());
}

/// Every call of both lock services that the server fails for its unavailable lock store makes the
/// attempts it makes for a dropped connection, and fails as `Unavailable`, with the server's reason,
/// where that one fails as `Disconnected`.
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_call_retries_an_unavailable_store_as_a_dropped_connection() {
    let (repository, branch) = test_branch();
    let resources = [LockResource {
        branch,
        hash: Hash::default(),
        description: "a.psd".to_owned(),
    }];
    let files = numbered_files(1);
    let scope_id = Bytes::from_static(&[1; 16]);
    for (status, unavailable) in [
        (lock_store_unavailable(), true),
        (Status::unavailable("going away"), false),
    ] {
        let reason = status.message().to_owned();
        let names_the_reason = |trace: &Trace| {
            let mut locations = trace.locations().iter();
            locations.any(|location| location.context() == Some(reason.as_str()))
        };
        let server = ScriptedLockServer::new();
        server.fail_requests(status);
        let lock = server.lock(repository).await;
        let original = [
            lock.lock(&resources, None).await.map(drop),
            lock.lock(&resources, Some("someone else")).await.map(drop),
            Lock::query(&*lock, Some(branch), None, None)
                .await
                .map(drop),
            lock.status(&resources).await.map(drop),
            lock.unlock(&resources).await.map(drop),
        ]
        .map(|failed| {
            let failure = failed.expect_err("the server fails the call");
            (
                failure.is_unavailable(),
                failure.is_disconnected(),
                names_the_reason(failure.trace()),
            )
        });
        let causal = [
            lock.acquire(v1::Open::default())
                .await
                .map(drop)
                .map_err(AcquireFailure::into_error),
            lock.renew(branch, &[Context::default()]).await.map(drop),
            release(&*lock, branch, &entries(&files)).await.0,
            lock.causal_status(&[v1::StatusRequest {
                scope_id: scope_id.clone(),
                file_ids: files.clone(),
            }])
            .await
            .map(drop),
            lock.causal_query(&v1::QueryRequest::default())
                .await
                .map(drop),
            force_release(
                &*lock,
                &v1::ForceReleaseRequest {
                    scope_id: scope_id.clone(),
                    file_ids: files.clone(),
                    ..v1::ForceReleaseRequest::default()
                },
            )
            .await
            .0,
        ]
        .map(|failed| {
            let failure = failed.expect_err("the server fails the call");
            (
                failure.is_unavailable(),
                failure.is_disconnected(),
                names_the_reason(failure.trace()),
            )
        });
        assert_eq!(original, [(unavailable, !unavailable, unavailable); 5]);
        assert_eq!(causal, [(unavailable, !unavailable, unavailable); 6]);
        assert_eq!(
            server.failed_requests(),
            (original.len() + causal.len()) * usize::from(MAX_RECONNECTS_PER_OP)
        );
    }
}

/// The refusal at the cap on the entries of one acquisition names the cap in its `ErrorInfo`, which
/// a throttle carries none of.
#[test]
fn the_entry_cap_refusal_names_its_cap() {
    assert!(matches!(entry_cap(&entry_cap_refusal(500)), Some(Ok(500))));
    assert!(entry_cap(&Status::resource_exhausted("slow down")).is_none());
}

/// A refusal at the entry cap whose cap is missing or doesn't parse is a malformed answer,
/// `Internal`, which isn't retried.
#[tokio::test]
async fn an_entry_cap_refusal_without_a_cap_is_internal() {
    for metadata in [
        HashMap::from([(String::from("cap"), String::from("many"))]),
        HashMap::new(),
    ] {
        let unreadable = || {
            refusal(
                tonic::Code::ResourceExhausted,
                "too many",
                ErrorReason::EntryCap,
                "lore.error.v1",
                metadata.clone(),
            )
        };
        assert!(matches!(entry_cap(&unreadable()), Some(Err(err)) if err.is_internal()));
        let mut retry = lore_base::retry::retry(1, 1, 3);
        assert!(
            handle_error(&mut retry, unreadable())
                .await
                .is_err_and(|err| err.is_internal())
        );
    }
}

/// The Lore `ErrorInfo` is read from among a status's details past a detail of another type and
/// past an `ErrorInfo` that doesn't decode.
#[test]
fn the_entry_cap_is_read_past_other_details() {
    use lore_proto::lore::error::v1::ERROR_INFO_TYPE_URL;
    use lore_proto::lore::error::v1::ErrorInfo;
    use lore_proto::lore::error::v1::RpcAny;
    use lore_proto::lore::error::v1::RpcStatus;
    use prost::Message;
    let info = ErrorInfo {
        reason: ErrorReason::EntryCap.as_str_name().to_owned(),
        domain: String::from("lore.error.v1"),
        metadata: HashMap::from([(String::from("cap"), String::from("500"))]),
    };
    let details = RpcStatus {
        details: vec![
            RpcAny {
                type_url: String::from("type.googleapis.com/google.rpc.RetryInfo"),
                value: Vec::new(),
            },
            RpcAny {
                type_url: ERROR_INFO_TYPE_URL.to_owned(),
                value: vec![0xff],
            },
            RpcAny {
                type_url: ERROR_INFO_TYPE_URL.to_owned(),
                value: info.encode_to_vec(),
            },
        ],
    };
    let status = Status::with_details(
        tonic::Code::ResourceExhausted,
        "too many",
        details.encode_to_vec().into(),
    );
    assert!(matches!(entry_cap(&status), Some(Ok(500))));
}

/// A throttle, `RESOURCE_EXHAUSTED` with no reason, is retried while the retries last, and the
/// cap's refusal, which carries `ERROR_REASON_ENTRY_CAP`, isn't retried at all.
#[tokio::test]
async fn a_cap_refusal_is_not_retried_and_a_throttle_is() {
    let mut retry = lore_base::retry::retry(1, 1, 3);
    assert!(
        handle_error(&mut retry, Status::resource_exhausted("slow down"))
            .await
            .is_ok()
    );
    let mut retry = lore_base::retry::retry(1, 1, 3);
    assert!(
        handle_error(&mut retry, entry_cap_refusal(500))
            .await
            .is_err_and(|err| err.is_oversized())
    );
}

/// An `ErrorInfo` of another domain is no Lore refusal.
#[test]
fn a_reason_of_another_domain_is_not_read() {
    let foreign = refusal(
        tonic::Code::FailedPrecondition,
        "refused",
        ErrorReason::BranchMoved,
        "example.com",
        HashMap::new(),
    );
    assert!(!causal_lock_error(foreign).is_branch_advanced());
}

fn environment_with(config: Option<environment::Config>) -> EnvironmentConfig {
    environment::Environment {
        config,
        ..Default::default()
    }
    .into()
}

/// A client takes causal locks only from a server that says it serves them: one that predates the
/// field answers its default, as one that sends no configuration does.
#[test]
fn causal_locks_follow_what_the_server_says() {
    assert!(!environment_with(None).causal_locks());
    assert!(!environment_with(Some(environment::Config::default())).causal_locks());
    assert!(
        environment_with(Some(environment::Config {
            causal_locks: true,
            ..Default::default()
        }))
        .causal_locks()
    );
}

/// Releases through `lock` the files of `entries` `branch` holds: how the release ended, and the
/// answers that arrived.
async fn release(
    lock: &dyn Lock,
    branch: lore_base::types::BranchId,
    entries: &[v1::Entry],
) -> (Result<(), CausalLockError>, Vec<v1::ReleaseResponse>) {
    let answers = std::sync::Mutex::new(Vec::new());
    let released = lock.release(branch, entries, &answers).await;
    (released, answers.into_inner().expect("the answers"))
}

/// Releases through `lock` the locks `request` names: how the forced release ended, and the files
/// it released.
async fn force_release(
    lock: &dyn Lock,
    request: &v1::ForceReleaseRequest,
) -> (Result<(), CausalLockError>, Vec<Bytes>) {
    let released = std::sync::Mutex::new(Vec::new());
    let forced = lock.force_release(request, &released).await;
    (forced, released.into_inner().expect("the released files"))
}

/// A release whose stream drops or is throttled part way is made again with only the entries the
/// server didn't answer, as an answered entry is final, and answers every entry once.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_cut_short_resends_only_the_unanswered_entries() {
    for cut in [
        Status::unavailable("the connection dropped"),
        lock_store_unavailable(),
        Status::resource_exhausted("slow down"),
    ] {
        let server = ScriptedLockServer::new();
        let (repository, branch) = test_branch();
        let files = numbered_files(3);
        hold_on(&server, repository, branch, &files);
        server.cut_next_release(cut);
        let lock = server.lock(repository).await;
        let (released, answers) = release(&*lock, branch, &entries(&files)).await;
        released.expect("the release");
        let mut answered: Vec<&Bytes> = answers.iter().map(|answer| &answer.file_id).collect();
        answered.sort();
        assert_eq!(answered, files.iter().collect::<Vec<_>>());
        assert!(answers.iter().all(|answer| answer.released));
        let sent: Vec<usize> = server
            .releases()
            .iter()
            .map(|(_, request)| request.entries.len())
            .collect();
        assert_eq!(sent, [3, 2]);
    }
}

/// A forced release of files whose stream drops or is throttled part way is made again with only
/// the files it has no answer for, and answers every file released once, those of the attempt cut
/// short included.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_cut_short_resends_only_the_unanswered_files() {
    for cut in [
        Status::unavailable("the connection dropped"),
        lock_store_unavailable(),
        Status::resource_exhausted("slow down"),
    ] {
        let server = ScriptedLockServer::new();
        let (repository, branch) = test_branch();
        let files = numbered_files(3);
        hold_on(&server, repository, branch, &files);
        server.cut_next_force_release(cut);
        let lock = server.lock(repository).await;
        let (forced, mut released) = force_release(
            &*lock,
            &v1::ForceReleaseRequest {
                scope_id: Bytes::from_static(&[1; 16]),
                file_ids: files.clone(),
                owner: String::new(),
                branch: Bytes::new(),
            },
        )
        .await;
        forced.expect("the forced release");
        released.sort();
        assert_eq!(released, files);
        let sent: Vec<Vec<Bytes>> = server
            .force_release_requests()
            .into_iter()
            .map(|request| request.file_ids)
            .collect();
        assert_eq!(sent, [files.clone(), files[1..].to_vec()]);
    }
}

/// A forced release of files whose stream drops after the server released one of them is made
/// again with only the files it has no answer for, so a lock taken between the attempts on the file
/// already released stays held.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_made_again_leaves_a_released_file_s_new_lock_held() {
    let server = ScriptedLockServer::new();
    let repository = RepositoryId::from([10u8; 16].as_slice());
    let (released_first, other) = (Bytes::from(vec![0u8; 16]), Bytes::from(vec![1u8; 16]));
    let replacement = Bytes::from_static(&[6; 16]);
    hold_on(
        &server,
        repository,
        test_branch().1,
        &[released_first.clone(), other.clone()],
    );
    server.cut_next_force_release(Status::unavailable("the connection dropped"));
    server.replace_after_cut(released_first.clone(), replacement.clone(), "someone else");
    let lock = server.lock(repository).await;
    let (forced, mut released) = force_release(
        &*lock,
        &v1::ForceReleaseRequest {
            scope_id: Bytes::from_static(&[1; 16]),
            file_ids: vec![released_first.clone(), other.clone()],
            owner: String::new(),
            branch: Bytes::new(),
        },
    )
    .await;
    forced.expect("the forced release");
    released.sort();
    assert_eq!(released, [released_first.clone(), other.clone()]);
    assert_eq!(
        server.holder(repository, &released_first),
        Some(replacement)
    );
    assert_eq!(server.holder(repository, &other), None);
    let sent: Vec<Vec<Bytes>> = server
        .force_release_requests()
        .into_iter()
        .map(|request| request.file_ids)
        .collect();
    assert_eq!(sent, [vec![released_first, other.clone()], vec![other]]);
}

/// A release into a list that already holds an answer for a file it names, from an earlier call,
/// sends that file's entry: only the answers of its own call count as answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_into_a_list_holding_its_file_sends_that_file() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let files = numbered_files(1);
    hold_on(&server, repository, branch, &files);
    let lock = server.lock(repository).await;
    let earlier = v1::ReleaseResponse {
        file_id: files[0].clone(),
        released: true,
        ..v1::ReleaseResponse::default()
    };
    let answered = std::sync::Mutex::new(vec![earlier]);
    lock.release(branch, &entries(&files), &answered)
        .await
        .expect("the release");
    assert_eq!(server.holder(repository, &files[0]), None);
    assert_eq!(answered.into_inner().expect("the answers").len(), 2);
}

/// A release that names a file twice, out of file-id order, sends the file once, with its first
/// entry: the server writes each entry it is sent, and a second write would remove a lock the same
/// user took again on the branch in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_naming_a_file_twice_sends_it_once() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let files = numbered_files(2);
    hold_on(&server, repository, branch, &files);
    let lock = server.lock(repository).await;
    let mut named = entries([&files[1], &files[0], &files[1]]);
    named[2].node_id = 2;
    let answered = std::sync::Mutex::new(Vec::new());
    lock.release(branch, &named, &answered)
        .await
        .expect("the release");
    let sent: Vec<v1::Entry> = server
        .releases()
        .into_iter()
        .flat_map(|(_, request)| request.entries)
        .collect();
    assert_eq!(sent, entries([&files[0], &files[1]]));
    assert_eq!(answered.into_inner().expect("the answers").len(), 2);
    assert_eq!(server.holder(repository, &files[0]), None);
    assert_eq!(server.holder(repository, &files[1]), None);
}

/// A release whose answer list another call in flight also adds to counts only its own answers: an
/// answer the other call adds for a file this release named, between this release's cut and its
/// retry, leaves that file to the retry, which releases it.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_counts_only_its_own_answers_in_a_shared_list() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let files = numbered_files(2);
    hold_on(&server, repository, branch, &files);
    let answers = Arc::new(std::sync::Mutex::new(Vec::new()));
    let other = answers.clone();
    let foreign = files[0].clone();
    server.cut_next_release(Status::unavailable("the connection dropped"));
    server.on_cut(move || {
        other
            .lock()
            .expect("the answers")
            .push(v1::ReleaseResponse {
                file_id: foreign,
                released: true,
                ..v1::ReleaseResponse::default()
            });
    });
    let lock = server.lock(repository).await;
    lock.release(branch, &entries(&files), &answers)
        .await
        .expect("the release");
    assert_eq!(server.holder(repository, &files[0]), None);
    assert_eq!(server.holder(repository, &files[1]), None);
}

/// A forced release whose list another call in flight also adds to counts only its own answers: an
/// id the other call adds for a file this release named, between this release's cut and its retry,
/// leaves that file to the retry, which releases it.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_counts_only_its_own_answers_in_a_shared_list() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let files = numbered_files(2);
    hold_on(&server, repository, branch, &files);
    let released = Arc::new(std::sync::Mutex::new(Vec::new()));
    let other = released.clone();
    let foreign = files[1].clone();
    server.cut_next_force_release(Status::unavailable("the connection dropped"));
    server.on_cut(move || other.lock().expect("the released files").push(foreign));
    let lock = server.lock(repository).await;
    lock.force_release(
        &v1::ForceReleaseRequest {
            scope_id: Bytes::from_static(&[1; 16]),
            file_ids: files.clone(),
            owner: String::new(),
            branch: Bytes::new(),
        },
        &released,
    )
    .await
    .expect("the forced release");
    assert_eq!(server.holder(repository, &files[0]), None);
    assert_eq!(server.holder(repository, &files[1]), None);
}

/// A forced release into a list that already holds the id of a file it names, from an earlier
/// call, sends that file: only the answers of its own call count as answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_into_a_list_holding_its_file_sends_that_file() {
    let server = ScriptedLockServer::new();
    let repository = RepositoryId::from([12u8; 16].as_slice());
    let file_id = Bytes::from(vec![0u8; 16]);
    hold_on(
        &server,
        repository,
        test_branch().1,
        std::slice::from_ref(&file_id),
    );
    let lock = server.lock(repository).await;
    let released = std::sync::Mutex::new(vec![file_id.clone()]);
    let forced = lock
        .force_release(
            &v1::ForceReleaseRequest {
                scope_id: Bytes::from_static(&[1; 16]),
                file_ids: vec![file_id.clone()],
                owner: String::new(),
                branch: Bytes::new(),
            },
            &released,
        )
        .await;
    forced.expect("the forced release");
    assert_eq!(server.holder(repository, &file_id), None);
    assert_eq!(
        server.force_release_requests()[0].file_ids,
        std::slice::from_ref(&file_id)
    );
    assert_eq!(
        released.into_inner().expect("the released files"),
        [file_id.clone(), file_id]
    );
}

/// A forced release of files whose stream drops once the server has answered every file isn't made
/// again: no file is left to send.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_with_every_file_answered_sends_nothing_more() {
    let server = ScriptedLockServer::new();
    let repository = RepositoryId::from([11u8; 16].as_slice());
    let file_id = Bytes::from(vec![0u8; 16]);
    hold_on(
        &server,
        repository,
        test_branch().1,
        std::slice::from_ref(&file_id),
    );
    server.cut_next_force_release(Status::unavailable("the connection dropped"));
    let lock = server.lock(repository).await;
    let (forced, released) = force_release(
        &*lock,
        &v1::ForceReleaseRequest {
            scope_id: Bytes::from_static(&[1; 16]),
            file_ids: vec![file_id.clone()],
            owner: String::new(),
            branch: Bytes::new(),
        },
    )
    .await;
    forced.expect("the forced release");
    assert_eq!(released, [file_id]);
    assert_eq!(server.force_releases(), 1);
}

/// A release naming one file twice sends it once, and whose stream drops after one file is
/// answered resends only the other, as an answer is final: each file is answered once. The
/// scripted server answers a request's entries last first.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_cut_short_after_one_answer_resends_only_the_unanswered_file() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let [twice, once]: [Bytes; 2] = numbered_files(2).try_into().expect("two files");
    hold_on(&server, repository, branch, &[twice.clone(), once.clone()]);
    server.cut_next_release(Status::unavailable("the connection dropped"));
    let lock = server.lock(repository).await;
    let entries = entries([&once, &twice, &twice]);
    let (released, answers) = release(&*lock, branch, &entries).await;
    released.expect("the release");
    let sent: Vec<usize> = server
        .releases()
        .iter()
        .map(|(_, request)| request.entries.len())
        .collect();
    assert_eq!(sent, [2, 1]);
    assert_eq!(answers.len(), 2, "each file is answered once");
}

/// A release of more files than one request carries goes as several requests on one stream, and
/// a forced release of more file ids as several requests, each releasing its share.
#[tokio::test(flavor = "multi_thread")]
async fn releases_past_one_request_go_in_several() {
    let server = ScriptedLockServer::new();
    let repository = RepositoryId::from([6u8; 16].as_slice());
    let branch = lore_base::types::BranchId::from([5u8; 16].as_slice());
    let count = REQUEST_FILES + 1;
    let files = numbered_files(2 * count);
    hold_on(&server, repository, branch, &files);
    let lock = server.lock(repository).await;
    let (released, answers) = release(&*lock, branch, &entries(&files[..count])).await;
    released.expect("the release");
    assert_eq!(
        answers.iter().filter(|answer| answer.released).count(),
        count
    );
    let sent: Vec<usize> = server
        .releases()
        .iter()
        .map(|(_, request)| request.entries.len())
        .collect();
    assert_eq!(sent, [REQUEST_FILES, 1]);

    let (forced, released) = force_release(
        &*lock,
        &v1::ForceReleaseRequest {
            scope_id: Bytes::from_static(&[1; 16]),
            file_ids: files[count..].to_vec(),
            owner: String::new(),
            branch: Bytes::new(),
        },
    )
    .await;
    forced.expect("the forced release");
    assert_eq!(released.len(), count);
    assert_eq!(server.force_releases(), 2);
}

/// A release or forced release that fails part way, in a way not made again, still hands back
/// the answers that arrived before the failure.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_failing_part_way_keeps_what_it_released() {
    let server = ScriptedLockServer::new();
    let repository = RepositoryId::from([4u8; 16].as_slice());
    let branch = lore_base::types::BranchId::from([3u8; 16].as_slice());
    let files = numbered_files(4);
    hold_on(&server, repository, branch, &files);
    let lock = server.lock(repository).await;

    server.cut_next_release(Status::permission_denied("no more"));
    let entries = entries(&files[..2]);
    let (released, answers) = release(&*lock, branch, &entries).await;
    assert!(released.is_err_and(|err| err.is_not_authorized()));
    assert_eq!(answers.len(), 1);

    server.cut_next_force_release(Status::permission_denied("no more"));
    let (released, forced) = force_release(
        &*lock,
        &v1::ForceReleaseRequest {
            scope_id: Bytes::from_static(&[1; 16]),
            file_ids: files[2..].to_vec(),
            owner: String::new(),
            branch: Bytes::new(),
        },
    )
    .await;
    assert!(released.is_err_and(|err| err.is_not_authorized()));
    assert_eq!(forced, files[2..3]);
}

/// A forced release of every lock a user holds, cut short by a dropped connection, is made again
/// whole after the reconnect, and answers every file released.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_wide_forced_release_cut_short_answers_every_file() {
    let server = ScriptedLockServer::new();
    let repository = RepositoryId::from([2u8; 16].as_slice());
    let files = numbered_files(3);
    hold_on(&server, repository, test_branch().1, &files);
    server.cut_next_force_release(Status::unavailable("the connection dropped"));
    let lock = server.lock(repository).await;
    let (forced, mut released) = force_release(
        &*lock,
        &v1::ForceReleaseRequest {
            scope_id: Bytes::new(),
            file_ids: Vec::new(),
            owner: String::from("someone"),
            branch: Bytes::new(),
        },
    )
    .await;
    forced.expect("the forced release");
    released.sort();
    assert_eq!(released, files);
    assert_eq!(server.force_releases(), 2);
}

/// The repository and branch the transport tests act in.
fn test_branch() -> (RepositoryId, lore_base::types::BranchId) {
    (
        RepositoryId::from([8u8; 16].as_slice()),
        lore_base::types::BranchId::from([9u8; 16].as_slice()),
    )
}

/// `count` distinct file ids.
fn file_ids(count: usize) -> Vec<lore_base::types::Context> {
    (0..count as u32)
        .map(|at| lore_base::types::Context::from([at.to_le_bytes(); 4].concat().as_slice()))
        .collect()
}

/// The ids of [`file_ids`] as bytes, in ascending order.
fn numbered_files(count: usize) -> Vec<Bytes> {
    file_ids(count).into_iter().map(Bytes::from).collect()
}

/// Holds each of `files` in `repository` for `branch`.
fn hold_on(
    server: &ScriptedLockServer,
    repository: RepositoryId,
    branch: lore_base::types::BranchId,
    files: &[Bytes],
) {
    for file_id in files {
        server.hold(
            repository,
            file_id.clone(),
            Bytes::copy_from_slice(branch.as_ref()),
        );
    }
}

/// A release entry for each of `files`, in order.
fn entries<'a>(files: impl IntoIterator<Item = &'a Bytes>) -> Vec<v1::Entry> {
    files
        .into_iter()
        .map(|file_id| v1::Entry {
            file_id: file_id.clone(),
            node_id: 1,
        })
        .collect()
}

/// An `Open` on `branch` declaring `entry_count` entries.
fn open(branch: lore_base::types::BranchId, entry_count: u32) -> v1::Open {
    v1::Open {
        branch: Bytes::copy_from_slice(branch.as_ref()),
        entry_count,
        ..v1::Open::default()
    }
}

/// An acquisition queues its `Open` before the call, takes more requests than its queue holds
/// while the server reads them, and reads every answer: the server sees the `Open` first and every
/// entry in the order sent, and answers each entry and the confirm.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_sends_more_requests_than_its_queue_and_reads_every_answer() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let lock = server.lock(repository).await;
    let files = file_ids(200);
    let mut stream = lock
        .acquire(open(branch, files.len() as u32))
        .await
        .expect("the acquisition opens");
    for file in &files {
        stream
            .requests
            .send(Request::Entry(v1::Entry {
                file_id: (*file).into(),
                node_id: 1,
            }))
            .await
            .expect("queueing an entry");
    }
    stream
        .requests
        .send(Request::EndOfEntries(v1::EndOfEntries::default()))
        .await
        .expect("queueing the end of entries");
    stream
        .requests
        .send(Request::Confirm(v1::Confirm::default()))
        .await
        .expect("queueing the confirm");
    let mut results = Vec::new();
    let confirmed = loop {
        match stream.responses.next().await.expect("an answer") {
            Some(Answer::Opened(_)) => {}
            Some(Answer::Result(result)) => results.push(result.file_id),
            Some(Answer::Confirmed(confirmed)) => break confirmed,
            other => panic!("unexpected answer {other:?}"),
        }
    };
    let sent: Vec<Bytes> = files.iter().map(|&file| file.into()).collect();
    assert_eq!(results, sent);
    assert_eq!(confirmed.granted, files.len() as u32);
    let acquisition = &server.acquisitions()[0];
    assert_eq!(acquisition.open.entry_count, files.len() as u32);
    let received: Vec<Bytes> = acquisition
        .entries
        .iter()
        .map(|entry| entry.file_id.clone())
        .collect();
    assert_eq!(received, sent);
}

/// The cap's refusal of an acquisition is an `EntryCap` failure naming the cap, a cap's refusal
/// without a cap an `Internal` failure, and any other refusal a failure mapped as the causal lock
/// service's refusals are.
#[tokio::test(flavor = "multi_thread")]
async fn an_acquisition_refused_reports_the_cap_or_the_mapped_error() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    server.cap_entries_from(0, 2);
    server.fail_acquisition(1, branch_moved());
    server.fail_acquisition(
        2,
        refusal(
            tonic::Code::ResourceExhausted,
            "too many",
            ErrorReason::EntryCap,
            "lore.error.v1",
            HashMap::new(),
        ),
    );
    let lock = server.lock(repository).await;
    let mut failures = Vec::new();
    for _ in 0..3 {
        let failure = match lock.acquire(open(branch, 3)).await {
            Err(failure) => failure,
            Ok(mut stream) => loop {
                match stream.responses.next().await {
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("the acquisition ended without its refusal"),
                    Err(failure) => break failure,
                }
            },
        };
        failures.push(failure);
    }
    assert!(matches!(failures[0], AcquireFailure::EntryCap(2)));
    assert!(matches!(&failures[1], AcquireFailure::Failed(err) if err.is_branch_advanced()));
    assert!(matches!(&failures[2], AcquireFailure::Failed(err) if err.is_internal()));
}

/// Closing an acquisition's requests without `Confirm` ends the client's half, which the server
/// reads as a transaction closed unconfirmed.
#[tokio::test(flavor = "multi_thread")]
async fn closing_an_acquisition_ends_it_unconfirmed() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let lock = server.lock(repository).await;
    let mut stream = lock
        .acquire(open(branch, 1))
        .await
        .expect("the acquisition opens");
    assert!(matches!(
        stream.responses.next().await,
        Ok(Some(Answer::Opened(_)))
    ));
    stream.requests.close();
    assert!(
        stream
            .requests
            .send(Request::Confirm(v1::Confirm::default()))
            .await
            .is_err()
    );
    assert_eq!(stream.responses.next().await.ok(), Some(None));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !server.acquisitions()[0].closed {
        assert!(
            std::time::Instant::now() < deadline,
            "the server never saw the close"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// A renewal of more files than one request carries goes as several requests on one stream, each
/// naming the branch, and every file is answered once.
#[tokio::test(flavor = "multi_thread")]
async fn a_renewal_past_one_request_goes_in_several() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let lock = server.lock(repository).await;
    let files = file_ids(REQUEST_FILES + 1);
    let answers = lock.renew(branch, &files).await.expect("the renewal");
    let answered: Vec<Bytes> = answers.into_iter().map(|answer| answer.file_id).collect();
    let sent: Vec<Bytes> = files.iter().map(|&file| file.into()).collect();
    assert_eq!(answered, sent);
    let renewals = server.renewals();
    let sizes: Vec<usize> = renewals
        .iter()
        .map(|request| request.file_ids.len())
        .collect();
    assert_eq!(sizes, [REQUEST_FILES, 1]);
    assert!(
        renewals
            .iter()
            .all(|request| request.branch.as_ref() == branch.as_ref())
    );
}

/// A throttle part way through the answers of a renewal, a `Status` or a `Query` is retried, and
/// the retry's answers are the call's, each once.
#[tokio::test(flavor = "multi_thread")]
async fn a_throttle_part_way_through_the_answers_is_retried() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let lock = server.lock(repository).await;
    let files = file_ids(3);
    let sent: Vec<Bytes> = files.iter().map(|&file| file.into()).collect();
    hold_on(&server, repository, branch, &sent);

    server.throttle_next_answers();
    let renewed = lock.renew(branch, &files).await.expect("the renewal");
    assert_eq!(renewed.len(), files.len());
    assert_eq!(server.renewals().len(), 2);

    server.throttle_next_answers();
    let status = lock
        .causal_status(&[v1::StatusRequest {
            scope_id: Bytes::from_static(&[1; 16]),
            file_ids: sent.clone(),
        }])
        .await
        .expect("the status");
    let read: Vec<Bytes> = status.into_iter().map(|answer| answer.file_id).collect();
    assert_eq!(read, sent);
    assert_eq!(server.statuses().len(), 2);

    server.throttle_next_answers();
    let listed = lock
        .causal_query(&v1::QueryRequest::default())
        .await
        .expect("the query");
    assert_eq!(listed.len(), files.len());
    assert_eq!(server.queries().len(), 2);
}

/// Polls `call` until `arrived` holds, for at most ten seconds, failing where `call` ends first,
/// and answers whether `arrived` came to hold.
async fn polled_until(
    call: &mut (impl Future<Output = Result<(), CausalLockError>> + Unpin),
    arrived: impl Fn() -> bool,
) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !arrived() {
        assert!(futures::poll!(&mut *call).is_pending(), "the call ended");
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    true
}

/// A release or forced release dropped while its stream is still open leaves in its sink, beside
/// what the sink held before the call, every answer that arrived before the drop.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_dropped_part_way_keeps_what_arrived() {
    let server = ScriptedLockServer::new();
    let (repository, branch) = test_branch();
    let files = numbered_files(4);
    hold_on(&server, repository, branch, &files);
    let lock = server.lock(repository).await;
    let earlier = v1::ReleaseResponse {
        file_id: Bytes::from_static(&[9; 16]),
        released: true,
        ..v1::ReleaseResponse::default()
    };
    let answers = std::sync::Mutex::new(vec![earlier.clone()]);
    let entries = entries(&files[..2]);
    server.stall_next_answers();
    let mut release = lock.release(branch, &entries, &answers);
    let arrived = polled_until(&mut release, || answers.lock().expect("answers").len() == 2).await;
    drop(release);
    assert!(arrived, "the first answer never reached the sink");
    let answers = answers.into_inner().expect("the answers");
    assert_eq!(answers[0], earlier);
    assert!(answers[1].released);

    let earlier = Bytes::from_static(&[8; 16]);
    let released = std::sync::Mutex::new(vec![earlier.clone()]);
    let request = v1::ForceReleaseRequest {
        scope_id: Bytes::from_static(&[1; 16]),
        file_ids: files[2..].to_vec(),
        owner: String::new(),
        branch: Bytes::new(),
    };
    server.stall_next_answers();
    let mut forced = lock.force_release(&request, &released);
    let arrived = polled_until(&mut forced, || {
        released.lock().expect("released").len() == 2
    })
    .await;
    drop(forced);
    assert!(arrived, "the first batch never reached the sink");
    let released = released.into_inner().expect("the released files");
    assert_eq!(released[0], earlier);
    assert!(files[2..].contains(&released[1]));
}

/// A forced release naming files goes in requests of at most [`REQUEST_FILES`] file ids, each with
/// the request's branch and owner: it leaves a named file the branch doesn't hold, and releases one
/// the second request names. A file named on both sides of a request's bound is sent once: the
/// lock the same user takes on it again on the same branch between the two requests stays held.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_release_naming_files_sends_its_branch_and_owner_with_each_request() {
    let server = ScriptedLockServer::new();
    let (repository, _) = test_branch();
    let files: Vec<Bytes> = (0..=REQUEST_FILES)
        .map(|at| Bytes::from((at as u32).to_be_bytes().repeat(4)))
        .collect();
    let (branch, other) = (Bytes::from_static(&[9; 16]), Bytes::from_static(&[8; 16]));
    server.hold_for(repository, files[0].clone(), other, "someone");
    server.hold_for(
        repository,
        files[REQUEST_FILES].clone(),
        branch.clone(),
        "someone",
    );
    let twice = files[1].clone();
    server.hold_for(repository, twice.clone(), branch.clone(), "someone");
    server.hand_over_at_force_release(1, twice.clone(), branch.clone(), "someone");
    let mut named = files.clone();
    named.push(twice.clone());
    let lock = server.lock(repository).await;
    let (forced, released) = force_release(
        &*lock,
        &v1::ForceReleaseRequest {
            scope_id: Bytes::from_static(&[1; 16]),
            file_ids: named,
            owner: String::from("someone"),
            branch: branch.clone(),
        },
    )
    .await;
    forced.expect("the forced release");
    assert_eq!(released, [twice.clone(), files[REQUEST_FILES].clone()]);
    assert!(server.holder(repository, &files[0]).is_some());
    assert_eq!(server.holder(repository, &twice), Some(branch));
    assert_eq!(server.force_releases(), 2);
}
