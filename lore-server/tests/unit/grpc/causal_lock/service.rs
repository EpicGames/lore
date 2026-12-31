// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The causal lock service's `Renew`, `Release`, `Status`, `Query` and `ForceRelease`, and the
//! refusal to archive a branch that holds locks.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use lore_base::types::Address;
use lore_base::types::BranchPoint;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_base::types::LockResource;
use lore_proto::lore::error::v1::ErrorReason;
use lore_proto::lore::lock::v1 as lock_v1;
use lore_proto::lore::lock::v1::causal_lock_service_server::CausalLockService;
use lore_revision::branch;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::Clock;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::Lease;
use lore_revision::lock::causal::Released;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::entry_key;
use lore_revision::lock::causal::metrics::CausalLockInstrumentProvider;
use lore_revision::lock::causal::metrics::CausalLockMetrics;
use lore_revision::lock::util::assemble_resource_for_path;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeID;
use lore_revision::notification::NotificationError;
use lore_revision::notification::NotificationSender;
use lore_revision::repository::RepositoryContext;
use lore_revision::runtime::Cancellation;
use lore_revision::state::State;
use lore_revision::state::allow_all_repositories;
use lore_server::grpc::causal_lock::BATCH;
use lore_server::grpc::causal_lock::ResponseStream;
use lore_server::grpc::causal_lock::acquire::NOTIFIED_BYTES;
use lore_server::grpc::causal_lock::acquire::NOTIFIED_LOCKS;
use lore_server::grpc::causal_lock::unlocked::UnlockNaming;
use lore_server::grpc::causal_lock::unlocked::notify_unlocked;
use lore_server::grpc::get_write_token;
use lore_server::hooks::HookDispatcher;
use lore_server::lock::causal::LocalCausalLockStore;
use lore_server::util::core_hop::with_request_cancellation;
use lore_storage::StoreError;
use lore_storage::test_util::ReadFault;
use tokio_stream::Stream;
use tokio_stream::StreamExt;

use super::*;
use crate::store::test_support::FailingLoadStore;
use crate::store::test_support::GatedGetStore;
use crate::store::test_support::with_blob_fault;

/// A `resource_unlocked` notification: the branch, the user and the resources.
type UnlockedNotice = (BranchId, String, Vec<LockResource>);

const ADMIN: &[&str] = &["read", "write", "admin"];
const WRITER: &[&str] = &["read", "write"];
const READER: &[&str] = &["read"];

impl Fixture {
    /// The fixture over a store whose clock reads `now` until a test moves it.
    async fn with_clock(count: usize, now: u64) -> (Self, Clock) {
        let mut fixture = Self::new(count).await;
        let clock = Clock::manual(now);
        fixture.store = Arc::new(LocalCausalLockStore::new(
            Lease::default(),
            clock.clone(),
            CausalLockMetrics::new(&CausalLockInstrumentProvider),
        ));
        (fixture, clock)
    }

    /// A service whose authorizer reads each caller's actions from its token.
    fn service_reading_tokens(&self) -> LoreCausalLockService {
        let parts = self.parts_reading_tokens(CausalStore::Local(self.store.clone()));
        Self::service_with(parts, AcquireLimits::default())
    }

    /// The parts of a service over `causal` whose authorizer reads each caller's actions from its
    /// token.
    fn parts_reading_tokens(&self, causal: CausalStore) -> CausalLockServiceParts {
        let mut parts = self.parts(causal);
        parts.authorizer = Tier::Resource.authorizer();
        parts
    }

    /// [`Self::parts_reading_tokens`], with a notification sender that records each
    /// `resource_unlocked` it sends, and its record.
    fn parts_recording_unlocks(
        &self,
        causal: CausalStore,
    ) -> (CausalLockServiceParts, Arc<Mutex<Vec<UnlockedNotice>>>) {
        let (notification, sent) = recording_unlocks();
        let mut parts = self.parts_reading_tokens(causal);
        parts.notification = Arc::new(notification);
        (parts, sent)
    }

    /// A branch created off the fixture's branch at its revision, which can be archived.
    async fn child_branch(&self, name: &str) -> BranchId {
        let branch = BranchId::from(uuid::Uuid::now_v7());
        branch::create(
            self.context(),
            &get_write_token(),
            branch,
            name,
            branch::default_category(),
            "creator",
            1,
            vec![BranchPoint {
                branch: self.branch,
                revision: self.revision,
            }],
            false,
            false,
        )
        .await
        .expect("the branch is created");
        branch
    }

    /// Locks the fixture's files at `indices` on `branch` for `owner` straight in the store, as
    /// one transaction, which confirms them where `confirm`.
    async fn lock(
        &self,
        branch: BranchId,
        owner: &str,
        indices: &[usize],
        confirm: bool,
    ) -> TransactionId {
        let files: Vec<(Context, NodeID)> = indices
            .iter()
            .map(|index| (self.files[*index].0, self.files[*index].1))
            .collect();
        self.lock_files(self.scope(), branch, owner, &files, confirm)
            .await
    }

    /// Locks `files`, each with its node in the fixture's revision, in `scope` on `branch` for
    /// `owner` straight in the store, as one transaction, which confirms them where `confirm`.
    async fn lock_files(
        &self,
        scope: Context,
        branch: BranchId,
        owner: &str,
        files: &[(Context, NodeID)],
        confirm: bool,
    ) -> TransactionId {
        let transaction = TransactionId::now();
        let owner: Arc<str> = owner.into();
        let mut keys = Vec::with_capacity(files.len());
        for (file, node) in files {
            let key = entry_key(self.repository, scope, *file);
            self.store
                .reserve_one(
                    transaction,
                    branch,
                    &owner,
                    self.repository,
                    scope,
                    &Reservation {
                        key,
                        file: *file,
                        granted_content: None,
                        node_id: *node,
                        resolved_revision: self.revision,
                    },
                )
                .expect("the file reserves");
            keys.push((key, None));
        }
        if confirm {
            let refused = CausalLockStore::confirm(&*self.store, transaction, &keys)
                .await
                .expect("the confirm runs");
            assert!(refused.is_empty(), "every reservation confirms");
        }
        transaction
    }

    /// `message` addressed to the fixture's repository, from `user` holding `actions`.
    fn request<T>(&self, message: T, user: &str, actions: &[&str]) -> Request<T> {
        let mut request = Request::new(message);
        request.metadata_mut().insert_bin(
            REPOSITORY_ID_KEY,
            tonic::metadata::BinaryMetadataValue::from_bytes(self.repository.data()),
        );
        as_user(request, self.repository, user, actions)
    }

    /// A stream of `messages`, addressed as [`Self::request`] addresses one.
    fn requests<T: Send + 'static>(
        &self,
        messages: Vec<T>,
        user: &str,
        actions: &[&str],
    ) -> Request<impl Stream<Item = Result<T, Status>> + Send + 'static> {
        self.request(
            tokio_stream::iter(messages.into_iter().map(Ok)),
            user,
            actions,
        )
    }
}

/// Every message `responses` sends, and the status it fails with, where it fails.
async fn outcome<T>(mut responses: ResponseStream<T>) -> (Vec<T>, Option<Status>) {
    let mut answers = Vec::new();
    loop {
        match tokio::time::timeout(ANSWER_WAIT, responses.next())
            .await
            .expect("the stream answers in time")
        {
            None => return (answers, None),
            Some(Ok(answer)) => answers.push(answer),
            Some(Err(status)) => return (answers, Some(status)),
        }
    }
}

/// Every message `responses` sends, or the status it fails with.
async fn answers<T>(responses: ResponseStream<T>) -> Result<Vec<T>, Status> {
    let (answers, failure) = outcome(responses).await;
    failure.map_or(Ok(answers), Err)
}

fn id_bytes(id: Context) -> Bytes {
    Bytes::copy_from_slice(id.data())
}

/// Ids of files no revision holds.
fn fresh_files(count: usize) -> Vec<(Context, NodeID)> {
    (0..count)
        .map(|_| (Context::from(uuid::Uuid::now_v7()), 0))
        .collect()
}

/// The reason and field of an `INVALID_ARGUMENT` status's `ErrorInfo`.
fn invalid(status: &Status) -> (String, String) {
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    error_info(status)
}

/// A notification sender recording each `resource_unlocked` it sends.
fn recording_unlocks() -> (MockNotificationSender, Arc<Mutex<Vec<UnlockedNotice>>>) {
    let sent: Arc<Mutex<Vec<UnlockedNotice>>> = Arc::default();
    let record = sent.clone();
    let mut notification = MockNotificationSender::new();
    notification
        .expect_resource_unlocked()
        .returning(move |_, branch, user, resources| {
            record
                .lock()
                .unwrap()
                .push((branch, user.to_string(), resources.to_vec()));
        });
    (notification, sent)
}

#[tokio::test(flavor = "multi_thread")]
async fn renew_extends_the_caller_s_locks_and_renews_nothing_for_another_user() {
    run(|| async {
        let start = 1_800_000_000_000;
        let (fixture, clock) = Fixture::with_clock(3, start).await;
        fixture.lock(fixture.branch, "alice", &[0], true).await;
        fixture.lock(fixture.branch, "bob", &[1], true).await;
        let before = fixture.holder(1).await.expect("bob's lock is held");
        clock.advance(60_000);
        let service = fixture.service_reading_tokens();
        let renewed = answers(
            service
                .renew_from(fixture.requests(
                    vec![lock_v1::RenewRequest {
                        branch: id_bytes(fixture.branch),
                        file_ids: (0..3).map(|index| file_of(&fixture, index)).collect(),
                    }],
                    "alice",
                    WRITER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        let expiry = start + 60_000 + Lease::default().lock_ms;
        let expected: Vec<_> = [expiry, 0, 0]
            .into_iter()
            .enumerate()
            .map(|(index, expires_at)| lock_v1::RenewResponse {
                file_id: file_of(&fixture, index),
                expires_at,
            })
            .collect();
        assert_eq!(renewed, expected);
        assert_eq!(
            fixture.holder(0).await.expect("alice's lock").expires_at,
            expiry
        );
        assert_eq!(
            fixture.holder(1).await.expect("bob's lock"),
            before,
            "bob's lock is left as it was"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn renew_and_release_take_write() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service_reading_tokens();
        let renew = service
            .renew_from(fixture.requests(Vec::<lock_v1::RenewRequest>::new(), "alice", READER))
            .await;
        assert_eq!(
            renew.err().map(|status| status.code()),
            Some(Code::PermissionDenied)
        );
        let release = service
            .release_from(fixture.requests(Vec::<lock_v1::ReleaseRequest>::new(), "alice", READER))
            .await;
        assert_eq!(
            release.err().map(|status| status.code()),
            Some(Code::PermissionDenied)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_id_fails_the_stream_with_invalid_format_naming_its_field() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let short = Bytes::from_static(&[1, 2, 3]);
        let renew = |branch: Bytes, file: Bytes| lock_v1::RenewRequest {
            branch,
            file_ids: vec![file],
        };
        for (request, field) in [
            (renew(short.clone(), file_of(&fixture, 0)), "branch"),
            (renew(id_bytes(fixture.branch), short.clone()), "file_ids"),
        ] {
            let status = answers(
                service
                    .renew_from(fixture.requests(vec![request], "alice", WRITER))
                    .await
                    .expect("the stream opens")
                    .into_inner(),
            )
            .await
            .expect_err("the stream fails");
            assert_eq!(
                invalid(&status),
                (
                    ErrorReason::InvalidFormat.as_str_name().into(),
                    field.into()
                )
            );
        }
        let release = lock_v1::ReleaseRequest {
            branch: id_bytes(fixture.branch),
            entries: vec![lock_v1::Entry {
                file_id: short.clone(),
                node_id: 0,
            }],
            conclude: false,
        };
        let status = answers(
            service
                .release_from(fixture.requests(vec![release], "alice", WRITER))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect_err("the stream fails");
        assert_eq!(
            invalid(&status),
            (
                ErrorReason::InvalidFormat.as_str_name().into(),
                "entries.file_id".into()
            )
        );
        let status = answers(
            service
                .status_from(fixture.requests(
                    vec![lock_v1::StatusRequest {
                        scope_id: id_bytes(fixture.scope()),
                        file_ids: vec![file_of(&fixture, 0), short.clone()],
                    }],
                    "alice",
                    READER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect_err("the stream fails");
        assert_eq!(
            invalid(&status),
            (
                ErrorReason::InvalidFormat.as_str_name().into(),
                "file_ids".into()
            )
        );
        for (request, field) in [
            (
                lock_v1::ForceReleaseRequest {
                    branch: Bytes::new(),
                    scope_id: short.clone(),
                    file_ids: vec![file_of(&fixture, 0)],
                    owner: String::new(),
                },
                "scope_id",
            ),
            (
                lock_v1::ForceReleaseRequest {
                    branch: Bytes::new(),
                    scope_id: id_bytes(fixture.scope()),
                    file_ids: vec![file_of(&fixture, 0), short.clone()],
                    owner: String::new(),
                },
                "file_ids",
            ),
        ] {
            let status = fixture
                .service_reading_tokens()
                .force_release(fixture.request(request, "admin", ADMIN))
                .await
                .err()
                .expect("the force-release is refused");
            assert_eq!(
                invalid(&status),
                (
                    ErrorReason::InvalidFormat.as_str_name().into(),
                    field.into()
                )
            );
        }
        let query = service
            .query(fixture.request(
                lock_v1::QueryRequest {
                    scope_id: short,
                    ..Default::default()
                },
                "alice",
                READER,
            ))
            .await
            .err()
            .expect("the query is refused");
        assert_eq!(
            invalid(&query),
            (
                ErrorReason::InvalidFormat.as_str_name().into(),
                "scope_id".into()
            )
        );
    })
    .await;
}

/// What a stream of `requests` answers through `serve`: its answers' file ids, and the status it
/// failed with, where it failed.
async fn stream_outcome<T: Send + 'static, R>(
    fixture: &Fixture,
    requests: Vec<T>,
    serve: impl AsyncFnOnce(
        Request<std::pin::Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>>,
    ) -> Result<tonic::Response<ResponseStream<R>>, Status>,
    file_of: impl Fn(&R) -> Bytes,
) -> (Vec<Bytes>, Option<Status>) {
    let request = fixture.requests(requests, "alice", WRITER);
    let (metadata, extensions, messages) = request.into_parts();
    let request = Request::from_parts(
        metadata,
        extensions,
        Box::pin(messages) as std::pin::Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>,
    );
    let (answers, failure) =
        outcome(serve(request).await.expect("the stream opens").into_inner()).await;
    (answers.iter().map(file_of).collect(), failure)
}

#[tokio::test(flavor = "multi_thread")]
async fn renew_and_release_streams_act_on_the_one_branch_their_first_request_names() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let other = fixture.another_branch("other").await;
        let branch = id_bytes(fixture.branch);
        let service = fixture.service_reading_tokens();
        let renew = |branch: Bytes, index: usize| lock_v1::RenewRequest {
            branch,
            file_ids: vec![file_of(&fixture, index)],
        };
        let release = |branch: Bytes, index: usize| lock_v1::ReleaseRequest {
            branch,
            entries: vec![lock_v1::Entry {
                file_id: file_of(&fixture, index),
                node_id: 0,
            }],
            conclude: false,
        };
        let renewed = async |requests| {
            stream_outcome(
                &fixture,
                requests,
                async |request| service.renew_from(request).await,
                |answer: &lock_v1::RenewResponse| answer.file_id.clone(),
            )
            .await
        };
        let released = async |requests| {
            stream_outcome(
                &fixture,
                requests,
                async |request| service.release_from(request).await,
                |answer: &lock_v1::ReleaseResponse| answer.file_id.clone(),
            )
            .await
        };
        let files = |indices: &[usize]| -> Vec<Bytes> {
            indices
                .iter()
                .map(|index| file_of(&fixture, *index))
                .collect()
        };
        let missing = |outcome: (Vec<Bytes>, Option<Status>)| {
            assert!(outcome.0.is_empty());
            let status = outcome.1.expect("the stream fails");
            assert_eq!(
                invalid(&status),
                (
                    ErrorReason::MissingRequiredField.as_str_name().into(),
                    "branch".into()
                )
            );
        };
        let another = |outcome: (Vec<Bytes>, Option<Status>)| {
            assert_eq!(outcome.0, files(&[0]), "the first request is answered");
            let status = outcome.1.expect("the stream fails");
            assert_eq!(status.code(), Code::InvalidArgument);
            assert!(
                status.get_error_details().error_info().is_none(),
                "the refusal carries no reason"
            );
        };

        missing(renewed(vec![renew(Bytes::new(), 0)]).await);
        missing(released(vec![release(Bytes::new(), 0)]).await);
        let later = renewed(vec![
            renew(branch.clone(), 0),
            renew(Bytes::new(), 1),
            renew(branch.clone(), 2),
        ])
        .await;
        assert_eq!((later.0, later.1.is_none()), (files(&[0, 1, 2]), true));
        let later = released(vec![
            release(branch.clone(), 0),
            release(Bytes::new(), 1),
            release(branch.clone(), 2),
        ])
        .await;
        assert_eq!(
            (sorted(later.0), later.1.is_none()),
            (files(&[0, 1, 2]), true)
        );
        another(renewed(vec![renew(branch.clone(), 0), renew(id_bytes(other), 1)]).await);
        another(released(vec![release(branch, 0), release(id_bytes(other), 1)]).await);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_that_doesn_t_exist_is_not_found() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let missing = id_bytes(BranchId::from(uuid::Uuid::now_v7()));
        let renewed = answers(
            service
                .renew_from(fixture.requests(
                    vec![lock_v1::RenewRequest {
                        branch: missing.clone(),
                        file_ids: vec![file_of(&fixture, 0)],
                    }],
                    "alice",
                    WRITER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await;
        assert_eq!(
            renewed.err().map(|status| status.code()),
            Some(Code::NotFound)
        );
        let queried = service
            .query(fixture.request(
                lock_v1::QueryRequest {
                    branch: missing,
                    ..Default::default()
                },
                "alice",
                READER,
            ))
            .await;
        assert_eq!(
            queried.err().map(|status| status.code()),
            Some(Code::NotFound)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn release_frees_the_caller_s_locks_only_and_never_concludes() {
    run(|| async {
        let fixture = Fixture::new(5).await;
        let other = fixture.another_branch("other").await;
        fixture.lock(fixture.branch, "alice", &[4], true).await;
        fixture.lock(fixture.branch, "bob", &[1], true).await;
        fixture.lock(other, "alice", &[2], true).await;
        let service = fixture.service_reading_tokens();
        for conclude in [false, true] {
            fixture.lock(fixture.branch, "alice", &[0], true).await;
            let released = answers(
                service
                    .release_from(fixture.requests(
                        vec![lock_v1::ReleaseRequest {
                            branch: id_bytes(fixture.branch),
                            entries: (0..4)
                                .map(|index| lock_v1::Entry {
                                    file_id: file_of(&fixture, index),
                                    node_id: fixture.files[index].1,
                                })
                                .collect(),
                            conclude,
                        }],
                        "alice",
                        WRITER,
                    ))
                    .await
                    .expect("the stream opens")
                    .into_inner(),
            )
            .await
            .expect("the stream ends cleanly");
            let mut released = released;
            released.sort_by(|a, b| a.file_id.cmp(&b.file_id));
            let mut expected: Vec<_> = (0..4)
                .map(|index| lock_v1::ReleaseResponse {
                    file_id: file_of(&fixture, index),
                    released: index == 0,
                    concluded: false,
                    latest: Bytes::new(),
                })
                .collect();
            expected.sort_by(|a, b| a.file_id.cmp(&b.file_id));
            assert_eq!(released, expected, "with conclude {conclude}");
        }
        assert!(fixture.holder(0).await.is_none());
        assert_eq!(&*fixture.holder(1).await.expect("bob's lock").owner, "bob");
        assert_eq!(fixture.holder(2).await.expect("other's lock").branch, other);
        assert!(fixture.holder(4).await.is_some(), "an unnamed lock stays");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_named_twice_in_a_release_is_answered_once_released_and_once_refused() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        fixture.lock(fixture.branch, "alice", &[0, 1], true).await;
        let entry = |index: usize| lock_v1::Entry {
            file_id: file_of(&fixture, index),
            node_id: fixture.files[index].1,
        };
        let released = answers(
            fixture
                .service_reading_tokens()
                .release_from(fixture.requests(
                    vec![lock_v1::ReleaseRequest {
                        branch: id_bytes(fixture.branch),
                        entries: vec![entry(0), entry(0), entry(1)],
                        conclude: false,
                    }],
                    "alice",
                    WRITER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        let mut answered: Vec<(Bytes, bool)> = released
            .into_iter()
            .map(|answer| (answer.file_id, answer.released))
            .collect();
        answered.sort();
        let mut expected = vec![
            (file_of(&fixture, 0), false),
            (file_of(&fixture, 0), true),
            (file_of(&fixture, 1), true),
        ];
        expected.sort();
        assert_eq!(
            answered, expected,
            "each occurrence is answered from its own key's outcome"
        );
    })
    .await;
}

/// A file named three times in a release whose store call releases the first key, refuses the
/// second, which finds no lock, and fails before the third is answered once released and once
/// refused, and its third entry stays unanswered for the client to retry.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_named_three_times_in_a_release_that_fails_answers_only_what_the_store_decided() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        fixture.lock(fixture.branch, "alice", &[0], true).await;
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReleaseFails {
                allowed: 2,
                forwarded: Default::default(),
            },
        });
        let parts = fixture.parts_reading_tokens(CausalStore::Plugin(faulty));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let entry = lock_v1::Entry {
            file_id: file_of(&fixture, 0),
            node_id: fixture.files[0].1,
        };
        let responses = service
            .release_from(fixture.requests(
                vec![lock_v1::ReleaseRequest {
                    branch: id_bytes(fixture.branch),
                    entries: vec![entry.clone(), entry.clone(), entry],
                    conclude: false,
                }],
                "alice",
                WRITER,
            ))
            .await
            .expect("the stream opens")
            .into_inner();
        let (answered, failure) = outcome(responses).await;
        assert_eq!(failure.expect("the stream fails").code(), Code::Unavailable);
        let mut answered: Vec<bool> = answered.iter().map(|answer| answer.released).collect();
        answered.sort();
        assert_eq!(answered, [false, true], "the failed entry stays unanswered");
    })
    .await;
}

/// A file named three times in one release, whose store call reports two releases of it and one
/// refusal, as writes that raced a reacquisition of the lock between them report it, is answered
/// three times, in entry order: released twice, then not released.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_released_twice_and_refused_once_in_one_release_answers_every_entry() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        fixture.lock(fixture.branch, "alice", &[0], true).await;
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReleaseReports(|released| {
                let again = released.released[0].clone();
                released.released.push(again);
                released.refused.pop();
            }),
        });
        let parts = fixture.parts_reading_tokens(CausalStore::Plugin(faulty));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let entry = lock_v1::Entry {
            file_id: file_of(&fixture, 0),
            node_id: fixture.files[0].1,
        };
        let responses = service
            .release_from(fixture.requests(
                vec![lock_v1::ReleaseRequest {
                    branch: id_bytes(fixture.branch),
                    entries: vec![entry.clone(), entry.clone(), entry],
                    conclude: false,
                }],
                "alice",
                WRITER,
            ))
            .await
            .expect("the stream opens")
            .into_inner();
        let (answered, failure) = outcome(responses).await;
        assert!(failure.is_none(), "{failure:?}");
        let answered: Vec<bool> = answered.iter().map(|answer| answer.released).collect();
        assert_eq!(answered, [true, true, false]);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_sends_one_resource_unlocked_for_the_branch_and_user() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        fixture.lock(fixture.branch, "alice", &[0, 1], true).await;
        fixture.lock(fixture.branch, "alice", &[2], false).await;
        let (parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let released = answers(
            service
                .release_from(fixture.requests(
                    vec![lock_v1::ReleaseRequest {
                        branch: id_bytes(fixture.branch),
                        entries: (0..3)
                            .map(|index| lock_v1::Entry {
                                file_id: file_of(&fixture, index),
                                node_id: 0,
                            })
                            .collect(),
                        conclude: false,
                    }],
                    "alice",
                    WRITER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert!(released.iter().all(|answer| answer.released));
        let mut sent = sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "one notification for the branch and user");
        let (branch, user, resources) = &mut sent[0];
        resources.sort_by(|a, b| a.description.cmp(&b.description));
        let mut expected: Vec<LockResource> = [0, 1]
            .iter()
            .map(|index| assemble_resource_for_path(&fixture.files[*index].2, fixture.branch))
            .collect();
        expected.sort_by(|a, b| a.description.cmp(&b.description));
        assert_eq!((*branch, user.as_str()), (fixture.branch, "alice"));
        assert_eq!(*resources, expected, "the reservation isn't announced");
    })
    .await;
}

/// The resources `sent` records, counted, once it records `count`, or after five seconds.
async fn announced_within(sent: &Arc<Mutex<Vec<UnlockedNotice>>>, count: usize) -> usize {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let announced = sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, resources)| resources.len())
            .sum();
        if announced >= count || std::time::Instant::now() > deadline {
            return announced;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A release whose client reads none of its answers, past the 64 its response stream holds, still
/// announces the locks its store call released: the announcement waits on no answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_release_announces_its_unlocks_while_its_client_reads_no_answer() {
    run(|| async {
        const LOCKS: usize = 70;
        let fixture = Fixture::new(LOCKS).await;
        let all: Vec<usize> = (0..LOCKS).collect();
        fixture.lock(fixture.branch, "alice", &all, true).await;
        let (parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let unread = service
            .release_from(fixture.requests(
                vec![lock_v1::ReleaseRequest {
                    branch: id_bytes(fixture.branch),
                    entries: all
                        .iter()
                        .map(|index| lock_v1::Entry {
                            file_id: file_of(&fixture, *index),
                            node_id: 0,
                        })
                        .collect(),
                    conclude: false,
                }],
                "alice",
                WRITER,
            ))
            .await
            .expect("the stream opens");
        assert_eq!(announced_within(&sent, LOCKS).await, LOCKS);
        drop(unread);
    })
    .await;
}

/// A force-release whose client reads none of its answers announces the locks of each batch it
/// released, the batch whose answer finds the response stream full included: of 66 batches each
/// releasing one lock, the 65th waits for room in the stream of 64 answers, announced.
#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_announces_its_unlocks_while_its_client_reads_no_answer() {
    run(|| async {
        const BATCHES: usize = 66;
        const BATCH: usize = 1_024;
        let fixture = Fixture::new(BATCHES).await;
        let all: Vec<usize> = (0..BATCHES).collect();
        fixture.lock(fixture.branch, "bob", &all, true).await;
        let (parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let file_ids = all
            .iter()
            .flat_map(|index| {
                std::iter::once(file_of(&fixture, *index)).chain(
                    fresh_files(BATCH - 1)
                        .into_iter()
                        .map(|(file, _)| id_bytes(file)),
                )
            })
            .collect();
        let unread = service
            .force_release(fixture.request(
                lock_v1::ForceReleaseRequest {
                    scope_id: id_bytes(fixture.scope()),
                    file_ids,
                    owner: String::new(),
                    branch: Bytes::new(),
                },
                "admin",
                ADMIN,
            ))
            .await
            .expect("the force-release runs");
        assert_eq!(announced_within(&sent, 65).await, 65);
        drop(unread);
    })
    .await;
}

impl Fixture {
    /// Commits on `branch`, on top of the fixture's revision, a tree holding the fixture's files
    /// in their order, each with its own id, but file 0 named `renamed` where given and left out
    /// where not. A file keeps its node where the files before it do.
    async fn retree(&self, branch: BranchId, renamed: Option<&str>) {
        let writer = in_memory::repository_in(
            self.immutable.clone(),
            self.mutable.clone(),
            self.repository,
        );
        let state = State::new();
        for (index, (file, _, name)) in self.files.iter().enumerate() {
            let name = match (index, renamed) {
                (0, Some(renamed)) => renamed,
                (0, None) => continue,
                _ => name.as_str(),
            };
            let mut node = in_memory::file(name);
            node.address.context = *file;
            in_memory::add(&state, writer.clone(), ROOT_NODE, node, name).await;
        }
        in_memory::commit(&writer, &state, self.revision, branch).await;
    }
}

/// The paths each `resource_unlocked` names after `branch` releases file 0's lock.
async fn unlocked_paths(fixture: &Fixture, branch: BranchId) -> Vec<String> {
    let (parts, sent) = fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
    let service = Fixture::service_with(parts, AcquireLimits::default());
    let released = answers(
        service
            .release_from(fixture.requests(
                vec![lock_v1::ReleaseRequest {
                    branch: id_bytes(branch),
                    entries: vec![lock_v1::Entry {
                        file_id: file_of(fixture, 0),
                        node_id: 0,
                    }],
                    conclude: false,
                }],
                "alice",
                WRITER,
            ))
            .await
            .expect("the stream opens")
            .into_inner(),
    )
    .await
    .expect("the stream ends cleanly");
    assert!(released[0].released);
    let sent = sent.lock().unwrap();
    sent.iter()
        .flat_map(|(_, _, resources)| {
            resources
                .iter()
                .map(|resource| resource.description.clone())
        })
        .collect()
}

/// A notification sender whose `resource_unlocked` never returns, and wakes `called` when called.
struct NeverUnlocks {
    called: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl NotificationSender for NeverUnlocks {
    async fn branch_created(&self, _: RepositoryId, _: BranchId) {
        unreachable!()
    }

    async fn branch_pushed(&self, _: RepositoryId, _: BranchId, _: &str, _: Hash, _: u64) {
        unreachable!()
    }

    async fn branch_deleted(&self, _: RepositoryId, _: BranchId) {
        unreachable!()
    }

    async fn resource_locked(&self, _: RepositoryId, _: BranchId, _: &str, _: &[LockResource]) {
        unreachable!()
    }

    async fn resource_unlocked(&self, _: RepositoryId, _: BranchId, _: &str, _: &[LockResource]) {
        self.called.notify_one();
        std::future::pending::<()>().await;
    }

    async fn obliterate(&self, _: RepositoryId, _: Address) -> Result<(), NotificationError> {
        unreachable!()
    }

    async fn compliance_check(
        &self,
        _: &str,
        _: RepositoryId,
        _: BranchId,
        _: &str,
        _: Hash,
        _: u64,
        _: Option<String>,
    ) {
        unreachable!()
    }
}

/// Naming a released lock at its branch's latest revision reads the file's node block once,
/// though the latest revision's state keeps no block in its cache: a second read would wait at
/// the gate.
#[tokio::test(flavor = "multi_thread")]
async fn naming_a_released_lock_at_the_latest_reads_its_node_block_once() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let (file, node, path) = fixture.files[0].clone();
        let block = {
            let latest = State::deserialize(fixture.context(), fixture.revision)
                .await
                .expect("the latest revision reads");
            latest
                .node(fixture.context(), node)
                .await
                .expect("the node reads");
            latest
                .block_hash_for_tests(NodeBlock::index(node))
                .expect("the node's block is stored")
        };
        let gate = GatedGetStore::passing_first(fixture.immutable.clone(), [block], 1);
        let mut naming = UnlockNaming::new(gate.clone(), fixture.mutable.clone());
        let context = Arc::new(RepositoryContext::new_server_context(
            gate.clone(),
            fixture.mutable.clone(),
            fixture.repository,
            allow_all_repositories(),
        ));
        let latest = State::deserialize(context.clone(), fixture.revision)
            .await
            .expect("the latest revision reads");
        latest
            .tree(context.clone())
            .await
            .expect("the latest revision's tree reads");
        latest.set_block_cache_limit_for_tests(0);
        naming.repository = Some(context);
        naming.latest.keep(fixture.revision, latest);
        let (notification, sent) = recording_unlocks();
        let mut released = vec![ReleasedLock {
            repository: fixture.repository,
            branch: fixture.branch,
            owner: Arc::from("alice"),
            file,
            node_id: node,
            confirmed: true,
            resolved_revision: fixture.revision,
            transaction: TransactionId::now(),
        }];
        tokio::select! {
            () = notify_unlocked(&notification, &mut naming, &mut released) => {}
            () = gate.wait_for_in_flight(|held| *held > 0) => {
                panic!("the node's block was read again")
            }
        }
        assert_eq!(
            sent.lock().unwrap().clone(),
            vec![(
                fixture.branch,
                "alice".to_string(),
                vec![assemble_resource_for_path(&path, fixture.branch)]
            )]
        );
    })
    .await;
}

/// A confirmed lock of `fixture`'s each file released, held for `alice` on the branch `branch`
/// names for the file's place in `fixture.files`, resolved against the fixture's revision.
fn released_by(fixture: &Fixture, mut branch: impl FnMut(usize) -> BranchId) -> Vec<ReleasedLock> {
    fixture
        .files
        .iter()
        .enumerate()
        .map(|(at, (file, node, _))| ReleasedLock {
            repository: fixture.repository,
            branch: branch(at),
            owner: Arc::from("alice"),
            file: *file,
            node_id: *node,
            confirmed: true,
            resolved_revision: fixture.revision,
            transaction: TransactionId::now(),
        })
        .collect()
}

/// Released locks of one holder branch and user past the most one notification names are
/// announced in notifications of at most that many, each lock once.
#[tokio::test(flavor = "multi_thread")]
async fn released_locks_past_one_notification_are_announced_in_several() {
    run(|| async {
        let fixture = Fixture::new(NOTIFIED_LOCKS + 1).await;
        let mut naming = UnlockNaming::new(fixture.immutable.clone(), fixture.mutable.clone());
        let mut released: Vec<ReleasedLock> = released_by(&fixture, |_| fixture.branch);
        let (notification, sent) = recording_unlocks();
        notify_unlocked(&notification, &mut naming, &mut released).await;
        let sizes: Vec<usize> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, _, resources)| resources.len())
            .collect();
        assert_eq!(sizes, [NOTIFIED_LOCKS, 1]);
    })
    .await;
}

/// Released locks of several holder branches whose latest revisions the mutable store fails to
/// read are named at the revisions they were resolved against, and the call logs one warning that
/// counts the branches.
#[tokio::test]
async fn an_outage_over_several_branches_logs_one_warning_counting_them() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let failing = lore_storage::test_util::HookedStore::wrap(
            fixture.mutable.clone(),
            |call, _, _| match call {
                lore_storage::test_util::StoreCall::Load => Err(lore_storage::StoreError::from(
                    lore_base::error::Disconnected,
                )),
                _ => Ok(()),
            },
            None,
        );
        let mut naming = UnlockNaming::new(fixture.immutable.clone(), failing);
        let mut released: Vec<ReleasedLock> =
            released_by(&fixture, |_| BranchId::from(uuid::Uuid::now_v7()));
        let (notification, sent) = recording_unlocks();
        let (logs, _guard) = crate::log_capture::CapturedLogs::start();
        notify_unlocked(&notification, &mut naming, &mut released).await;
        let warnings: Vec<_> = logs
            .lines()
            .into_iter()
            .filter(|line| line["level"] == "WARN")
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["fields"]["branches"], 3);
        assert_eq!(sent.lock().unwrap().len(), 3);
    })
    .await;
}

/// Released locks of holder branches whose latest revision the store no longer holds are named at
/// the revisions they were resolved against, and the call logs one warning that counts those
/// branches and not the branch whose latest revision it reads.
#[tokio::test]
async fn branches_whose_latest_revision_is_gone_are_counted_in_one_warning() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let context = Arc::new(RepositoryContext::new_server_context(
            fixture.immutable.clone(),
            fixture.mutable.clone(),
            fixture.repository,
            allow_all_repositories(),
        ));
        let branches = [
            BranchId::from(uuid::Uuid::now_v7()),
            BranchId::from(uuid::Uuid::now_v7()),
            fixture.branch,
        ];
        for &branch in &branches[..2] {
            branch::store_latest(
                context.clone(),
                branch,
                Hash::default(),
                Hash::from(rand::random::<[u8; 32]>()),
                lore_revision::branch::BranchLatestStatus::Convergent,
            )
            .await
            .expect("the latest stores");
        }
        let mut naming = UnlockNaming::new(fixture.immutable.clone(), fixture.mutable.clone());
        let mut released: Vec<ReleasedLock> = released_by(&fixture, |at| branches[at]);
        let (notification, sent) = recording_unlocks();
        let (logs, _guard) = crate::log_capture::CapturedLogs::start();
        notify_unlocked(&notification, &mut naming, &mut released).await;
        let warnings: Vec<_> = logs
            .lines()
            .into_iter()
            .filter(|line| line["level"] == "WARN")
            .collect();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["fields"]["branches"], 2);
        assert_eq!(sent.lock().unwrap().len(), 3);
    })
    .await;
}

/// Released locks of one holder branch and user, fewer than one notification names, whose paths
/// together pass the bytes one notification carries, are announced in several notifications, each
/// within those bytes, every lock once.
#[tokio::test(flavor = "multi_thread")]
async fn released_locks_whose_paths_pass_one_notification_s_bytes_are_announced_in_several() {
    run(|| async {
        let directories: Vec<String> = (0..4)
            .map(|level| format!("{level}{}", "d".repeat(899)))
            .collect();
        let fixture = Fixture::below(400, &directories).await;
        let mut naming = UnlockNaming::new(fixture.immutable.clone(), fixture.mutable.clone());
        let mut released: Vec<ReleasedLock> = released_by(&fixture, |_| fixture.branch);
        let (notification, sent) = recording_unlocks();
        notify_unlocked(&notification, &mut naming, &mut released).await;
        let sent = sent.lock().unwrap();
        assert!(sent.len() > 1, "{} notifications", sent.len());
        let announced: usize = sent.iter().map(|(_, _, resources)| resources.len()).sum();
        assert_eq!(announced, 400);
        for (_, _, resources) in sent.iter() {
            let bytes: usize = resources
                .iter()
                .map(|resource| resource.description.len())
                .sum();
            assert!(
                bytes <= NOTIFIED_BYTES,
                "{bytes} bytes of paths in one notification"
            );
        }
    })
    .await;
}

/// A notification of released locks dropped while it sends leaves none of its resources to the
/// next notification of the same stream.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlock_dropped_while_it_sends_leaves_nothing_to_the_next() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let mut naming = UnlockNaming::new(fixture.immutable.clone(), fixture.mutable.clone());
        let released = |index: usize| ReleasedLock {
            repository: fixture.repository,
            branch: fixture.branch,
            owner: Arc::from("alice"),
            file: fixture.files[index].0,
            node_id: fixture.files[index].1,
            confirmed: true,
            resolved_revision: fixture.revision,
            transaction: TransactionId::now(),
        };
        let never = NeverUnlocks {
            called: tokio::sync::Notify::new(),
        };
        let mut dropped = vec![released(0)];
        tokio::select! {
            () = notify_unlocked(&never, &mut naming, &mut dropped) => {
                unreachable!("the send never returns")
            }
            () = never.called.notified() => {}
        }
        let (notification, sent) = recording_unlocks();
        let mut next = vec![released(1)];
        notify_unlocked(&notification, &mut naming, &mut next).await;
        assert_eq!(
            sent.lock().unwrap().clone(),
            vec![(
                fixture.branch,
                "alice".to_string(),
                vec![assemble_resource_for_path(
                    &fixture.files[1].2,
                    fixture.branch
                )]
            )]
        );
    })
    .await;
}

/// A release stream reads its holder branch's latest revision for each batch, so a file the branch
/// renames after the stream's first batch is announced, at its release in a later batch of the
/// stream, by its path at the branch's latest revision then.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlock_names_a_file_renamed_between_two_batches_of_its_stream_by_its_current_path() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let holder = fixture.another_branch("holder").await;
        fixture.lock(holder, "alice", &[0, 1], true).await;
        let (parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let release = |index| lock_v1::ReleaseRequest {
            branch: id_bytes(holder),
            entries: vec![lock_v1::Entry {
                file_id: file_of(&fixture, index),
                node_id: 0,
            }],
            conclude: false,
        };
        let (requests, received) = mpsc::channel(2);
        requests.send(Ok(release(1))).await.unwrap();
        let mut responses = service
            .release_from(fixture.request(ReceiverStream::new(received), "alice", WRITER))
            .await
            .expect("the stream opens")
            .into_inner();
        let first = tokio::time::timeout(ANSWER_WAIT, responses.next())
            .await
            .expect("the stream answers in time")
            .expect("the stream answers the first batch")
            .expect("the first batch is released");
        assert!(first.released);
        until(|| async { sent.lock().unwrap().len() == 1 }).await;
        fixture.retree(holder, Some("renamed.bin")).await;
        requests.send(Ok(release(0))).await.unwrap();
        drop(requests);
        let (rest, failure) = outcome(responses).await;
        assert!(failure.is_none(), "{failure:?}");
        assert!(rest.iter().all(|answer| answer.released));
        until(|| async { sent.lock().unwrap().len() == 2 }).await;
        let paths: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, _, resources)| {
                resources
                    .iter()
                    .map(|resource| resource.description.clone())
            })
            .collect();
        assert_eq!(paths, [fixture.files[1].2.as_str(), "renamed.bin"]);
    })
    .await;
}

/// A released lock whose path alone passes the bytes one notification names is announced in
/// `resource_unlocked` with its path cut to fit and the hash of its full path.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlock_of_a_file_whose_path_passes_one_notification_s_bytes_cuts_its_path() {
    run(|| async {
        let directories: Vec<String> = (0..1_100)
            .map(|level| format!("{level:04}{}", "d".repeat(986)))
            .collect();
        let fixture = Fixture::below(1, &directories).await;
        let (file, node, path) = fixture.files[0].clone();
        assert!(path.len() > NOTIFIED_BYTES);
        let mut naming = UnlockNaming::new(fixture.immutable.clone(), fixture.mutable.clone());
        let mut released = vec![ReleasedLock {
            repository: fixture.repository,
            branch: fixture.branch,
            owner: Arc::from("alice"),
            file,
            node_id: node,
            confirmed: true,
            resolved_revision: fixture.revision,
            transaction: TransactionId::now(),
        }];
        let (notification, sent) = recording_unlocks();
        notify_unlocked(&notification, &mut naming, &mut released).await;
        let sent = sent.lock().unwrap();
        let [(_, _, resources)] = sent.as_slice() else {
            panic!("{} notifications", sent.len());
        };
        let [resource] = resources.as_slice() else {
            panic!("{} resources", resources.len());
        };
        assert!(resource.description.len() <= NOTIFIED_BYTES);
        assert!(path.starts_with(&resource.description));
        assert_eq!(
            resource.hash,
            assemble_resource_for_path(&path, fixture.branch).hash
        );
    })
    .await;
}

/// Released locks of one holder branch and user, more than one notification names and whose paths
/// together pass one notification's bytes several times over, are announced in notifications
/// built as their paths are read: the part `naming` keeps never holds more than one notification's
/// locks, each notification stays within its bytes, and every lock is announced once.
#[tokio::test(flavor = "multi_thread")]
async fn released_locks_are_announced_in_parts_built_as_their_paths_are_read() {
    run(|| async {
        let directories: Vec<String> = (0..4)
            .map(|level| format!("{level}{}", "d".repeat(899)))
            .collect();
        let count = NOTIFIED_LOCKS + NOTIFIED_LOCKS / 2;
        let fixture = Fixture::below(count, &directories).await;
        let mut naming = UnlockNaming::new(fixture.immutable.clone(), fixture.mutable.clone());
        let mut released: Vec<ReleasedLock> = released_by(&fixture, |_| fixture.branch);
        let (notification, sent) = recording_unlocks();
        notify_unlocked(&notification, &mut naming, &mut released).await;
        assert!(
            naming.part.capacity() <= NOTIFIED_LOCKS,
            "the part grew to {} resources",
            naming.part.capacity()
        );
        let sent = sent.lock().unwrap();
        assert!(sent.len() > 2, "{} notifications", sent.len());
        let mut announced: Vec<String> = Vec::with_capacity(count);
        for (_, _, resources) in sent.iter() {
            let bytes: usize = resources
                .iter()
                .map(|resource| resource.description.len())
                .sum();
            assert!(
                bytes <= NOTIFIED_BYTES,
                "{bytes} bytes of paths in one notification"
            );
            announced.extend(
                resources
                    .iter()
                    .map(|resource| resource.description.clone()),
            );
        }
        announced.sort();
        let mut expected: Vec<String> = fixture
            .files
            .iter()
            .map(|(_, _, path)| path.clone())
            .collect();
        expected.sort();
        assert_eq!(announced, expected);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlock_names_a_file_its_branch_no_longer_holds_at_the_revision_it_was_locked_at() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let holder = fixture.another_branch("holder").await;
        fixture.lock(holder, "alice", &[0], true).await;
        fixture.retree(holder, None).await;
        assert_eq!(
            unlocked_paths(&fixture, holder).await,
            [fixture.files[0].2.clone()]
        );
    })
    .await;
}

/// A failed read of the revision a lock was resolved against leaves that batch's lock out of
/// `resource_unlocked`, and a later batch of the stream reads the revision again and names its
/// lock there.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlock_reads_again_a_resolved_revision_whose_read_failed() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let holder = fixture.another_branch("holder").await;
        fixture.lock(holder, "alice", &[0, 1], true).await;
        fixture.retree(holder, None).await;
        let resolved = fixture.revision;
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failing = failed.clone();
        let (mut parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        parts.immutable_store = lore_storage::test_util::HookedImmutableStore::wrap(
            fixture.immutable.clone(),
            move |call, _, address| {
                if call == lore_storage::test_util::ImmutableCall::Get
                    && address.hash == resolved
                    && !failing.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(lore_storage::StoreError::internal("the read fails once"));
                }
                Ok(())
            },
        );
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let release = |index| lock_v1::ReleaseRequest {
            branch: id_bytes(holder),
            entries: vec![lock_v1::Entry {
                file_id: file_of(&fixture, index),
                node_id: 0,
            }],
            conclude: false,
        };
        let released = answers(
            service
                .release_from(fixture.requests(vec![release(0), release(1)], "alice", WRITER))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert!(released.iter().all(|answer| answer.released));
        assert!(failed.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            sent.lock().unwrap().clone(),
            vec![(
                holder,
                "alice".to_string(),
                vec![assemble_resource_for_path(&fixture.files[1].2, holder)]
            )]
        );
    })
    .await;
}

/// A lock whose node holds no file at its branch's latest revision, and whose node at the
/// revision it was resolved against has an empty path, as the root has, is left out of
/// `resource_unlocked` rather than announced with an empty path.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlock_leaves_out_a_lock_whose_resolved_path_is_empty() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let holder = fixture.another_branch("holder").await;
        fixture
            .lock_files(
                fixture.scope(),
                holder,
                "alice",
                &[(fixture.files[0].0, ROOT_NODE)],
                true,
            )
            .await;
        assert_eq!(unlocked_paths(&fixture, holder).await, Vec::<String>::new());
    })
    .await;
}

/// A failed read of a holder branch's latest revision names that batch's locks at the revisions
/// they were resolved against, and a later batch of the stream reads the latest revision again and
/// names its lock at the file's path there.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlock_reads_again_a_holder_latest_whose_read_failed() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let holder = fixture.another_branch("holder").await;
        fixture.lock(holder, "alice", &[0, 1], true).await;
        fixture.retree(holder, Some("renamed.bin")).await;
        let latest = branch::load_latest(fixture.context(), holder)
            .await
            .expect("the holder's latest revision");
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failing = failed.clone();
        let (mut parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        parts.immutable_store = lore_storage::test_util::HookedImmutableStore::wrap(
            fixture.immutable.clone(),
            move |call, _, address| {
                if call == lore_storage::test_util::ImmutableCall::Get
                    && address.hash == latest
                    && !failing.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(lore_storage::StoreError::internal("the read fails once"));
                }
                Ok(())
            },
        );
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let release = |index| lock_v1::ReleaseRequest {
            branch: id_bytes(holder),
            entries: vec![lock_v1::Entry {
                file_id: file_of(&fixture, index),
                node_id: 0,
            }],
            conclude: false,
        };
        let released = answers(
            service
                .release_from(fixture.requests(vec![release(1), release(0)], "alice", WRITER))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert!(released.iter().all(|answer| answer.released));
        assert!(failed.load(std::sync::atomic::Ordering::SeqCst));
        let named: Vec<String> = sent
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(_, _, resources)| resources.iter().map(|r| r.description.clone()))
            .collect();
        assert_eq!(
            named,
            [fixture.files[1].2.clone(), "renamed.bin".to_string()]
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_whose_client_leaves_still_announces_what_it_released() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        fixture.lock(fixture.branch, "alice", &[0], true).await;
        let (parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        drop(
            service
                .release_from(fixture.requests(
                    vec![lock_v1::ReleaseRequest {
                        branch: id_bytes(fixture.branch),
                        entries: vec![lock_v1::Entry {
                            file_id: file_of(&fixture, 0),
                            node_id: 0,
                        }],
                        conclude: false,
                    }],
                    "alice",
                    WRITER,
                ))
                .await
                .expect("the stream opens"),
        );
        until(|| async { !sent.lock().unwrap().is_empty() }).await;
        assert!(fixture.holder(0).await.is_none());
        assert_eq!(
            sent.lock().unwrap().clone(),
            vec![(
                fixture.branch,
                "alice".to_string(),
                vec![assemble_resource_for_path(
                    &fixture.files[0].2,
                    fixture.branch
                )]
            )]
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_reports_the_holder_its_times_and_whether_it_is_confirmed() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let other = fixture.another_branch("other").await;
        let held = fixture.lock(fixture.branch, "alice", &[0], true).await;
        let reserved = fixture.lock(other, "bob", &[1], false).await;
        let held_until = fixture.holder(0).await.expect("a held lock").expires_at;
        let reserved_until = fixture.holder(1).await.expect("a reservation").expires_at;
        assert!(reserved_until < held_until);
        let service = fixture.service();
        let reported = answers(
            service
                .status_from(fixture.requests(
                    vec![lock_v1::StatusRequest {
                        scope_id: id_bytes(fixture.scope()),
                        file_ids: (0..3).map(|index| file_of(&fixture, index)).collect(),
                    }],
                    "carol",
                    READER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert_eq!(
            reported,
            vec![
                lock_v1::StatusResponse {
                    file_id: file_of(&fixture, 0),
                    holder: id_bytes(fixture.branch),
                    holder_owner: "alice".into(),
                    acquired_at: held.millis(),
                    confirmed: true,
                    expires_at: held_until,
                },
                lock_v1::StatusResponse {
                    file_id: file_of(&fixture, 1),
                    holder: id_bytes(other),
                    holder_owner: "bob".into(),
                    acquired_at: reserved.millis(),
                    confirmed: false,
                    expires_at: reserved_until,
                },
                lock_v1::StatusResponse {
                    file_id: file_of(&fixture, 2),
                    ..Default::default()
                },
            ]
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_without_a_scope_fails_with_missing_required_field() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let status = answers(
            fixture
                .service()
                .status_from(fixture.requests(
                    vec![lock_v1::StatusRequest {
                        scope_id: Bytes::new(),
                        file_ids: vec![file_of(&fixture, 0)],
                    }],
                    "alice",
                    READER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect_err("the stream fails");
        assert_eq!(
            invalid(&status),
            (
                ErrorReason::MissingRequiredField.as_str_name().into(),
                "scope_id".into()
            )
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_status_stream_reads_the_one_scope_its_first_request_names() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        fixture
            .lock(fixture.branch, "alice", &[0, 1, 2], true)
            .await;
        let service = fixture.service();
        let scope = id_bytes(fixture.scope());
        let request = |scope: Bytes, index: usize| lock_v1::StatusRequest {
            scope_id: scope,
            file_ids: vec![file_of(&fixture, index)],
        };
        let reported = answers(
            service
                .status_from(fixture.requests(
                    vec![
                        request(scope.clone(), 0),
                        request(Bytes::new(), 1),
                        request(scope.clone(), 2),
                    ],
                    "carol",
                    READER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("a later request may leave the scope out or repeat it");
        assert_eq!(
            reported
                .iter()
                .map(|answer| (answer.file_id.clone(), answer.confirmed))
                .collect::<Vec<_>>(),
            (0..3)
                .map(|index| (file_of(&fixture, index), true))
                .collect::<Vec<_>>()
        );

        let malformed = answers(
            service
                .status_from(fixture.requests(
                    vec![
                        request(scope.clone(), 0),
                        request(Bytes::from_static(&[1, 2, 3]), 1),
                    ],
                    "carol",
                    READER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect_err("a later request with a malformed scope ends the stream");
        assert_eq!(
            invalid(&malformed),
            (
                ErrorReason::InvalidFormat.as_str_name().into(),
                "scope_id".into()
            ),
            "a malformed scope in a later request is refused as malformed"
        );

        let another = id_bytes(Context::from(uuid::Uuid::now_v7()));
        let mut responses = service
            .status_from(fixture.requests(
                vec![request(scope, 0), request(another, 1)],
                "carol",
                READER,
            ))
            .await
            .expect("the stream opens")
            .into_inner();
        let first = responses
            .next()
            .await
            .expect("the first request is answered")
            .expect("the first request is answered");
        assert_eq!(first.file_id, file_of(&fixture, 0));
        let status = answers(responses)
            .await
            .expect_err("a request naming another scope ends the stream");
        assert_eq!(status.code(), Code::InvalidArgument);
        assert!(
            status.get_error_details().error_info().is_none(),
            "the refusal carries no reason"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_past_one_batch_are_answered_in_full() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let files = fresh_files(BATCH + 3);
        fixture
            .lock_files(fixture.scope(), fixture.branch, "alice", &files, true)
            .await;
        let ids: Vec<Bytes> = files.iter().map(|(file, _)| id_bytes(*file)).collect();
        let recorder = Recorder::new();
        let parts = fixture.parts_reading_tokens(CausalStore::Local(fixture.store.clone()));
        let service = LoreCausalLockService::with_instruments(
            parts,
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let renewed = answers(
            service
                .renew_from(fixture.requests(
                    vec![lock_v1::RenewRequest {
                        branch: id_bytes(fixture.branch),
                        file_ids: ids.clone(),
                    }],
                    "alice",
                    WRITER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert_eq!(
            renewed
                .iter()
                .map(|answer| answer.file_id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert!(renewed.iter().all(|answer| answer.expires_at > 0));
        assert_eq!(
            recorder.counter_by("test.lock.renewed", "source"),
            vec![("renew".to_string(), ids.len() as u64)]
        );
        let reported = answers(
            service
                .status_from(fixture.requests(
                    vec![lock_v1::StatusRequest {
                        scope_id: id_bytes(fixture.scope()),
                        file_ids: ids.clone(),
                    }],
                    "alice",
                    READER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert_eq!(
            reported
                .iter()
                .map(|answer| answer.file_id.clone())
                .collect::<Vec<_>>(),
            ids
        );
        assert!(reported.iter().all(|answer| answer.confirmed));
        let released = answers(
            service
                .release_from(fixture.requests(
                    vec![lock_v1::ReleaseRequest {
                        branch: id_bytes(fixture.branch),
                        entries: ids
                            .iter()
                            .map(|file| lock_v1::Entry {
                                file_id: file.clone(),
                                node_id: 0,
                            })
                            .collect(),
                        conclude: false,
                    }],
                    "alice",
                    WRITER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert_eq!(
            sorted(
                released
                    .iter()
                    .map(|answer| answer.file_id.clone())
                    .collect()
            ),
            sorted(ids)
        );
        assert!(released.iter().all(|answer| answer.released));
    })
    .await;
}

/// The files `query` lists, sorted.
async fn listed(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    query: lock_v1::QueryRequest,
) -> Vec<Bytes> {
    let mut files: Vec<Bytes> = answers(
        service
            .query(fixture.request(query, "carol", READER))
            .await
            .expect("the query runs")
            .into_inner(),
    )
    .await
    .expect("the listing ends cleanly")
    .into_iter()
    .map(|answer| answer.file_id)
    .collect();
    files.sort();
    files
}

fn sorted(mut files: Vec<Bytes>) -> Vec<Bytes> {
    files.sort();
    files
}

#[tokio::test(flavor = "multi_thread")]
async fn query_lists_held_locks_only_while_status_reports_a_reservation() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let held = fixture.lock(fixture.branch, "alice", &[0], true).await;
        fixture.lock(fixture.branch, "alice", &[1], false).await;
        let service = fixture.service();
        let listed = answers(
            service
                .query(fixture.request(lock_v1::QueryRequest::default(), "carol", READER))
                .await
                .expect("the query runs")
                .into_inner(),
        )
        .await
        .expect("the listing ends cleanly");
        let holder = fixture.holder(0).await.expect("the lock is held");
        assert_eq!(
            listed,
            vec![lock_v1::QueryResponse {
                file_id: file_of(&fixture, 0),
                scope_id: id_bytes(fixture.scope()),
                holder: id_bytes(fixture.branch),
                holder_owner: "alice".into(),
                acquired_at: held.millis(),
                expires_at: holder.expires_at,
            }]
        );
        let status = answers(
            service
                .status_from(fixture.requests(
                    vec![lock_v1::StatusRequest {
                        scope_id: id_bytes(fixture.scope()),
                        file_ids: vec![file_of(&fixture, 1)],
                    }],
                    "carol",
                    READER,
                ))
                .await
                .expect("the stream opens")
                .into_inner(),
        )
        .await
        .expect("the stream ends cleanly");
        assert!(!status[0].confirmed && status[0].holder == id_bytes(fixture.branch));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn each_query_field_narrows_the_listing() {
    run(|| async {
        let fixture = Fixture::new(4).await;
        let other = fixture.another_branch("other").await;
        let elsewhere = Context::from(uuid::Uuid::now_v7());
        fixture.lock(fixture.branch, "alice", &[0], true).await;
        fixture.lock(fixture.branch, "bob", &[1], true).await;
        fixture.lock(other, "alice", &[2], true).await;
        let in_elsewhere = fresh_files(1);
        fixture
            .lock_files(elsewhere, other, "alice", &in_elsewhere, true)
            .await;
        let service = fixture.service();
        let query =
            |branch: Option<BranchId>, owner: &str, scope: Option<Context>| lock_v1::QueryRequest {
                branch: branch.map_or_else(Bytes::new, id_bytes),
                owner: owner.into(),
                scope_id: scope.map_or_else(Bytes::new, id_bytes),
            };
        let file = |index| file_of(&fixture, index);
        let scope = fixture.scope();
        for (request, expected) in [
            (
                query(None, "", None),
                vec![file(0), file(1), file(2), id_bytes(in_elsewhere[0].0)],
            ),
            (
                query(None, "", Some(scope)),
                vec![file(0), file(1), file(2)],
            ),
            (
                query(None, "", Some(elsewhere)),
                vec![id_bytes(in_elsewhere[0].0)],
            ),
            (
                query(Some(fixture.branch), "", None),
                vec![file(0), file(1)],
            ),
            (query(Some(fixture.branch), "alice", None), vec![file(0)]),
            (
                query(None, "alice", None),
                vec![file(0), file(2), id_bytes(in_elsewhere[0].0)],
            ),
            (query(None, "alice", Some(scope)), vec![file(0), file(2)]),
            (query(Some(other), "", Some(scope)), vec![file(2)]),
            (query(Some(other), "", Some(elsewhere)), vec![]),
            (query(Some(fixture.branch), "carol", Some(scope)), vec![]),
        ] {
            assert_eq!(
                listed(&fixture, &service, request.clone()).await,
                sorted(expected),
                "{request:?}"
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn force_release_without_owner_or_admin_is_refused_before_anything_is_released() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        fixture.lock(fixture.branch, "bob", &[0], true).await;
        let service = fixture.service_reading_tokens();
        for request in [
            lock_v1::ForceReleaseRequest {
                owner: "bob".into(),
                ..Default::default()
            },
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: id_bytes(fixture.scope()),
                file_ids: vec![file_of(&fixture, 0)],
                owner: String::new(),
            },
        ] {
            let status = service
                .force_release(fixture.request(request, "alice", WRITER))
                .await
                .err()
                .expect("the force-release is refused");
            assert_eq!(status.code(), Code::PermissionDenied);
        }
        assert!(fixture.holder(0).await.is_some(), "nothing is released");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_whose_fields_don_t_combine_is_invalid() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        fixture.lock(fixture.branch, "bob", &[0], true).await;
        let service = fixture.service_reading_tokens();
        let scope = id_bytes(fixture.scope());
        let file = file_of(&fixture, 0);
        for request in [
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: Bytes::new(),
                file_ids: vec![file.clone()],
                owner: "bob".into(),
            },
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: scope.clone(),
                file_ids: Vec::new(),
                owner: "bob".into(),
            },
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: Bytes::new(),
                file_ids: vec![file.clone()],
                owner: String::new(),
            },
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: scope.clone(),
                file_ids: Vec::new(),
                owner: String::new(),
            },
            lock_v1::ForceReleaseRequest::default(),
        ] {
            let status = service
                .force_release(fixture.request(request.clone(), "alice", ADMIN))
                .await
                .err()
                .expect("the force-release is refused");
            assert_eq!(status.code(), Code::InvalidArgument, "{request:?}");
        }
        for (request, reason, field) in [
            (
                lock_v1::ForceReleaseRequest {
                    branch: id_bytes(fixture.branch),
                    scope_id: Bytes::new(),
                    file_ids: Vec::new(),
                    owner: "bob".into(),
                },
                ErrorReason::MissingRequiredField,
                "file_ids",
            ),
            (
                lock_v1::ForceReleaseRequest {
                    branch: Bytes::from_static(&[1; 15]),
                    scope_id: scope.clone(),
                    file_ids: vec![file.clone()],
                    owner: String::new(),
                },
                ErrorReason::InvalidFormat,
                "branch",
            ),
        ] {
            let status = service
                .force_release(fixture.request(request.clone(), "alice", ADMIN))
                .await
                .err()
                .expect("the force-release is refused");
            assert_eq!(status.code(), Code::InvalidArgument, "{request:?}");
            assert_eq!(
                error_info(&status),
                (reason.as_str_name().to_string(), field.to_string())
            );
        }
        assert!(fixture.holder(0).await.is_some(), "nothing is released");
    })
    .await;
}

/// Each batch a force-release answers, the files of each.
async fn force_release(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    request: lock_v1::ForceReleaseRequest,
) -> Vec<Vec<Bytes>> {
    force_release_scoped(fixture, service, request)
        .await
        .into_iter()
        .map(|(_, files)| files)
        .collect()
}

/// Each batch a force-release answers: its scope and its files.
async fn force_release_scoped(
    fixture: &Fixture,
    service: &LoreCausalLockService,
    request: lock_v1::ForceReleaseRequest,
) -> Vec<(Bytes, Vec<Bytes>)> {
    answers(
        service
            .force_release(fixture.request(request, "admin", ADMIN))
            .await
            .expect("the force-release runs")
            .into_inner(),
    )
    .await
    .expect("the force-release ends cleanly")
    .into_iter()
    .map(|batch| (batch.scope_id, batch.file_ids))
    .collect()
}

/// A force-release of file ids that names a branch releases each file's lock only while that
/// branch holds it: a lock another branch of the scope holds stays held and is in no answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_naming_a_branch_leaves_another_branch_s_lock_held() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let other = fixture.another_branch("other").await;
        fixture.lock(fixture.branch, "bob", &[0], true).await;
        fixture.lock(other, "bob", &[1], true).await;
        let service = fixture.service_reading_tokens();
        let answered = force_release(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                scope_id: id_bytes(fixture.scope()),
                file_ids: vec![file_of(&fixture, 0), file_of(&fixture, 1)],
                owner: String::new(),
                branch: id_bytes(fixture.branch),
            },
        )
        .await;
        assert_eq!(answered.concat(), [file_of(&fixture, 0)]);
        assert!(fixture.holder(0).await.is_none());
        assert_eq!(
            fixture.holder(1).await.map(|holder| holder.branch),
            Some(other)
        );
    })
    .await;
}

/// A force-release of file ids that names an owner releases each file's lock only while it is
/// held for that user, and with a branch too, only while both hold: a lock held for another user
/// stays held and is in no answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_naming_an_owner_leaves_another_user_s_lock_held() {
    for named_branch in [false, true] {
        run(|| async {
            let fixture = Fixture::new(2).await;
            fixture.lock(fixture.branch, "bob", &[0], true).await;
            fixture.lock(fixture.branch, "carol", &[1], true).await;
            let service = fixture.service_reading_tokens();
            let answered = force_release(
                &fixture,
                &service,
                lock_v1::ForceReleaseRequest {
                    scope_id: id_bytes(fixture.scope()),
                    file_ids: vec![file_of(&fixture, 0), file_of(&fixture, 1)],
                    owner: "bob".into(),
                    branch: if named_branch {
                        id_bytes(fixture.branch)
                    } else {
                        Bytes::new()
                    },
                },
            )
            .await;
            assert_eq!(answered.concat(), [file_of(&fixture, 0)], "{named_branch}");
            assert!(fixture.holder(0).await.is_none());
            assert_eq!(
                fixture
                    .holder(1)
                    .await
                    .map(|holder| holder.owner.to_string())
                    .as_deref(),
                Some("carol"),
                "{named_branch}"
            );
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_by_owner_answers_in_batches_each_lock_once() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let other = fixture.another_branch("other").await;
        let mine = fresh_files(2 * BATCH + 1);
        let (on_branch, on_other) = mine.split_at(BATCH);
        fixture
            .lock_files(fixture.scope(), fixture.branch, "bob", on_branch, true)
            .await;
        fixture
            .lock_files(fixture.scope(), other, "bob", on_other, true)
            .await;
        fixture.lock(fixture.branch, "alice", &[0], true).await;
        let recorder = Recorder::new();
        let parts = fixture.parts_reading_tokens(CausalStore::Local(fixture.store.clone()));
        let service = LoreCausalLockService::with_instruments(
            parts,
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let batches = force_release(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                owner: "bob".into(),
                ..Default::default()
            },
        )
        .await;
        assert!(batches.len() >= 3, "{} batches", batches.len());
        assert!(batches.iter().all(|batch| batch.len() <= BATCH));
        let released = sorted(batches.into_iter().flatten().collect());
        assert_eq!(
            released,
            sorted(mine.iter().map(|(file, _)| id_bytes(*file)).collect()),
            "every lock bob held, each once"
        );
        let keys: Vec<Hash> = mine.iter().map(|(file, _)| fixture.key(*file)).collect();
        let holders = CausalLockStore::holders(&*fixture.store, &keys)
            .await
            .expect("the holders read");
        assert!(holders.iter().all(Option::is_none));
        assert_eq!(
            &*fixture.holder(0).await.expect("alice's lock").owner,
            "alice"
        );
        assert_eq!(
            recorder.counter("test.lock.force_released"),
            mine.len() as u64
        );
    })
    .await;
}

/// A force-release by owner releases the user's reservations with their locks, and counts in
/// `lock.force_released` only the locks.
#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_counts_locks_and_not_reservations() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        fixture.lock(fixture.branch, "bob", &[0], true).await;
        fixture.lock(fixture.branch, "bob", &[1], false).await;
        let recorder = Recorder::new();
        let parts = fixture.parts_reading_tokens(CausalStore::Local(fixture.store.clone()));
        let service = LoreCausalLockService::with_instruments(
            parts,
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );

        let batches = force_release(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                owner: "bob".into(),
                ..Default::default()
            },
        )
        .await;

        let released: usize = batches.iter().map(|batch| batch.len()).sum();
        assert_eq!(released, 2, "the lock and the reservation are released");
        assert_eq!(recorder.counter("test.lock.force_released"), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_by_file_ids_answers_the_held_files_in_batches_and_notifies_each_holder() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let other = fixture.another_branch("other").await;
        fixture.lock(fixture.branch, "alice", &[0], true).await;
        fixture.lock(other, "bob", &[1], true).await;
        let unheld = fresh_files(BATCH);
        let (parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let mut ids: Vec<Bytes> = unheld.iter().map(|(file, _)| id_bytes(*file)).collect();
        ids.extend((0..3).map(|index| file_of(&fixture, index)));
        let batches = force_release(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: id_bytes(fixture.scope()),
                file_ids: ids,
                owner: String::new(),
            },
        )
        .await;
        assert_eq!(
            batches,
            vec![vec![file_of(&fixture, 0), file_of(&fixture, 1)]],
            "the second batch holds the only locks held"
        );
        assert!(fixture.holder(0).await.is_none() && fixture.holder(1).await.is_none());
        let mut sent = sent.lock().unwrap().clone();
        sent.sort_by_key(|(_, user, _)| user.clone());
        assert_eq!(
            sent,
            vec![
                (
                    fixture.branch,
                    "alice".to_string(),
                    vec![assemble_resource_for_path(
                        &fixture.files[0].2,
                        fixture.branch
                    )]
                ),
                (
                    other,
                    "bob".to_string(),
                    vec![assemble_resource_for_path(&fixture.files[1].2, other)]
                ),
            ]
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_past_one_batch_of_file_ids_answers_each_batch_within_the_bound() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let files = fresh_files(BATCH + 1);
        fixture
            .lock_files(fixture.scope(), fixture.branch, "bob", &files, true)
            .await;
        let service = fixture.service_reading_tokens();
        let ids: Vec<Bytes> = files.iter().map(|(file, _)| id_bytes(*file)).collect();
        let batches = force_release(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: id_bytes(fixture.scope()),
                file_ids: ids.clone(),
                owner: String::new(),
            },
        )
        .await;
        assert_eq!(
            batches.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![BATCH, 1]
        );
        assert_eq!(batches.concat(), ids);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_answers_one_scope_at_a_time() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let elsewhere = Context::from(uuid::Uuid::now_v7());
        let mine = fresh_files(BATCH + 1);
        fixture
            .lock_files(fixture.scope(), fixture.branch, "bob", &mine, true)
            .await;
        let shared_file = [mine[0]];
        let only_elsewhere = fresh_files(2);
        fixture
            .lock_files(elsewhere, fixture.branch, "bob", &shared_file, true)
            .await;
        fixture
            .lock_files(elsewhere, fixture.branch, "bob", &only_elsewhere, true)
            .await;
        let service = fixture.service_reading_tokens();
        let batches = force_release_scoped(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                owner: "bob".into(),
                ..Default::default()
            },
        )
        .await;
        assert!(batches.iter().all(|(_, files)| files.len() <= BATCH));
        let mut by_scope: Vec<(Bytes, Bytes)> = batches
            .into_iter()
            .flat_map(|(scope, files)| files.into_iter().map(move |file| (scope.clone(), file)))
            .collect();
        by_scope.sort();
        let mut expected: Vec<(Bytes, Bytes)> = mine
            .iter()
            .map(|(file, _)| (id_bytes(fixture.scope()), id_bytes(*file)))
            .chain(
                shared_file
                    .iter()
                    .chain(&only_elsewhere)
                    .map(|(file, _)| (id_bytes(elsewhere), id_bytes(*file))),
            )
            .collect();
        expected.sort();
        assert_eq!(
            by_scope, expected,
            "each answer lists locks of the scope it names, the file held in both scopes once in each"
        );

        let files = fresh_files(2);
        fixture
            .lock_files(elsewhere, fixture.branch, "bob", &files, true)
            .await;
        let batches = force_release_scoped(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                branch: Bytes::new(),
                scope_id: id_bytes(elsewhere),
                file_ids: files.iter().map(|(file, _)| id_bytes(*file)).collect(),
                owner: String::new(),
            },
        )
        .await;
        assert_eq!(
            batches,
            vec![(
                id_bytes(elsewhere),
                files.iter().map(|(file, _)| id_bytes(*file)).collect()
            )]
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_by_owner_leaves_a_lock_that_changed_hands_after_the_listing() {
    run(|| async {
        let fixture = Arc::new(Fixture::new(5).await);
        let other = fixture.another_branch("other").await;
        fixture.lock(fixture.branch, "bob", &[0, 1, 4], true).await;
        fixture.lock(other, "bob", &[2], true).await;
        fixture.lock(fixture.branch, "bob", &[3], false).await;
        let taken = fixture.clone();
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::AfterHeld(Box::new(move || {
                let fixture = taken.clone();
                Box::pin(async move {
                    let keys = [0, 1, 4].map(|index| fixture.file_key(fixture.files[index].0));
                    CausalLockStore::force_release(&*fixture.store, &keys, None, &mut Vec::new())
                        .await
                        .expect("bob's locks end");
                    fixture.lock(fixture.branch, "carol", &[0], true).await;
                    fixture.lock(other, "carol", &[1], true).await;
                    fixture.lock(other, "bob", &[4], true).await;
                })
            })),
        });
        let parts = fixture.parts_reading_tokens(CausalStore::Plugin(faulty));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let batches = force_release(
            &fixture,
            &service,
            lock_v1::ForceReleaseRequest {
                owner: "bob".into(),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            sorted(batches.concat()),
            sorted(vec![file_of(&fixture, 2), file_of(&fixture, 3)]),
            "bob's lock and reservation are answered, and the locks taken again are not"
        );
        let holders = [
            fixture.holder(0).await,
            fixture.holder(1).await,
            fixture.holder(2).await,
            fixture.holder(3).await,
            fixture.holder(4).await,
        ];
        assert_eq!(
            holders.each_ref().map(|holder| holder
                .as_ref()
                .map(|holder| (holder.branch, holder.owner.to_string()))),
            [
                Some((fixture.branch, "carol".to_string())),
                Some((other, "carol".to_string())),
                None,
                None,
                Some((other, "bob".to_string())),
            ],
            "the locks taken after the listing are kept"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_by_owner_that_fails_on_a_branch_answers_what_it_released_before() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let other = fixture.another_branch("other").await;
        fixture.lock(fixture.branch, "bob", &[0], true).await;
        fixture.lock(other, "bob", &[1], true).await;
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReleaseFails {
                allowed: 1,
                forwarded: Default::default(),
            },
        });
        let (parts, sent) = fixture.parts_recording_unlocks(CausalStore::Plugin(faulty));
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            parts,
            NonZeroUsize::new(4).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let responses = service
            .force_release(fixture.request(
                lock_v1::ForceReleaseRequest {
                    owner: "bob".into(),
                    ..Default::default()
                },
                "admin",
                ADMIN,
            ))
            .await
            .expect("the force-release runs")
            .into_inner();
        let (answers, failure) = outcome(responses).await;
        let failure = failure.expect("the stream fails");
        let answered: Vec<Bytes> = answers
            .into_iter()
            .flat_map(|answer| answer.file_ids)
            .collect();
        assert_eq!(failure.code(), Code::Unavailable);
        let [released] = answered.as_slice() else {
            panic!("one lock is answered: {answered:?}");
        };
        let (first, unreleased, branch) = if *released == file_of(&fixture, 0) {
            (0, 1, fixture.branch)
        } else {
            (1, 0, other)
        };
        until(|| async { sent.lock().unwrap().len() == 1 }).await;
        assert_eq!(
            sent.lock().unwrap()[0],
            (
                branch,
                "bob".to_string(),
                vec![assemble_resource_for_path(&fixture.files[first].2, branch)]
            ),
            "the lock released before the failure is announced"
        );
        assert_eq!(recorder.counter("test.lock.force_released"), 1);
        assert!(fixture.holder(first).await.is_none());
        assert!(fixture.holder(unreleased).await.is_some());
    })
    .await;
}

/// An owner-wide force-release cancelled after the store call that released one scope's locks
/// answers them and leaves the other scope's locks alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_by_owner_cancelled_between_scopes_answers_what_it_released_before() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let other = fixture.another_branch("other").await;
        let elsewhere = Context::from(uuid::Uuid::now_v7());
        fixture.lock(fixture.branch, "bob", &[0], true).await;
        let moved = (fixture.files[1].0, fixture.files[1].1);
        fixture
            .lock_files(elsewhere, other, "bob", &[moved], true)
            .await;
        let cancellation = Cancellation::new();
        let cancel = cancellation.clone();
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::AfterRelease(Box::new(move || {
                cancel.cancel();
                Box::pin(async {})
            })),
        });
        let parts = fixture.parts_reading_tokens(CausalStore::Plugin(faulty));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let responses = with_request_cancellation(
            cancellation,
            service.force_release(fixture.request(
                lock_v1::ForceReleaseRequest {
                    owner: "bob".into(),
                    ..Default::default()
                },
                "admin",
                ADMIN,
            )),
        )
        .await
        .expect("the force-release runs")
        .into_inner();
        let (answers, failure) = outcome(responses).await;
        let failure = failure.expect("the stream fails");
        let answered: Vec<Bytes> = answers
            .into_iter()
            .flat_map(|answer| answer.file_ids)
            .collect();
        assert_eq!(failure.code(), Code::Cancelled);
        let [released] = answered.as_slice() else {
            panic!("one lock is answered: {answered:?}");
        };
        let keys = [
            fixture.key(fixture.files[0].0),
            entry_key(fixture.repository, elsewhere, moved.0),
        ];
        let (first, unreleased) = if *released == file_of(&fixture, 0) {
            (keys[0], keys[1])
        } else {
            (keys[1], keys[0])
        };
        let holders = CausalLockStore::holders(&*fixture.store, &[first, unreleased])
            .await
            .expect("the holders read");
        assert!(holders[0].is_none());
        assert!(
            holders[1].is_some(),
            "the scope after the cancel is left alone"
        );
    })
    .await;
}

/// An owner-wide force-release of a scope's locks held on several branches releases them with one
/// store call, so the store keeps its writes in flight across the branches.
#[tokio::test(flavor = "multi_thread")]
async fn an_owner_wide_force_release_releases_a_scope_s_branches_with_one_store_call() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let branches = [
            fixture.branch,
            fixture.another_branch("second").await,
            fixture.another_branch("third").await,
        ];
        for (index, branch) in branches.into_iter().enumerate() {
            fixture.lock(branch, "bob", &[index], true).await;
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::AfterRelease(Box::new(move || {
                counted.fetch_add(1, Ordering::Relaxed);
                Box::pin(async {})
            })),
        });
        let parts = fixture.parts_reading_tokens(CausalStore::Plugin(faulty));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let responses = service
            .force_release(fixture.request(
                lock_v1::ForceReleaseRequest {
                    owner: "bob".into(),
                    ..Default::default()
                },
                "admin",
                ADMIN,
            ))
            .await
            .expect("the force-release runs")
            .into_inner();
        let (answers, failure) = outcome(responses).await;
        assert!(failure.is_none(), "{failure:?}");
        let answered: usize = answers.iter().map(|answer| answer.file_ids.len()).sum();
        assert_eq!(answered, 3);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        for index in 0..3 {
            assert!(fixture.holder(index).await.is_none());
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_that_fails_partway_has_answered_each_entry_it_released() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let files = fresh_files(IN_FLIGHT * 2);
        fixture
            .lock_files(fixture.scope(), fixture.branch, "alice", &files, true)
            .await;
        let allowed = IN_FLIGHT + 3;
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReleaseFails {
                allowed,
                forwarded: Default::default(),
            },
        });
        let parts = fixture.parts_reading_tokens(CausalStore::Plugin(faulty));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let responses = service
            .release_from(fixture.requests(
                vec![lock_v1::ReleaseRequest {
                    branch: id_bytes(fixture.branch),
                    entries: files
                        .iter()
                        .map(|(file, _)| lock_v1::Entry {
                            file_id: id_bytes(*file),
                            node_id: 0,
                        })
                        .collect(),
                    conclude: false,
                }],
                "alice",
                WRITER,
            ))
            .await
            .expect("the stream opens")
            .into_inner();
        let (answered, failure) = outcome(responses).await;
        let failure = failure.expect("the stream fails");
        assert_eq!(failure.code(), Code::Unavailable);
        assert_eq!(
            answered.len(),
            allowed,
            "every release that ran is answered"
        );
        assert!(answered.iter().all(|answer| answer.released));
        let still_held = files
            .iter()
            .filter(|(file, _)| {
                !answered
                    .iter()
                    .any(|answer| answer.file_id == id_bytes(*file))
            })
            .count();
        let keys: Vec<Hash> = files.iter().map(|(file, _)| fixture.key(*file)).collect();
        let held = CausalLockStore::holders(&*fixture.store, &keys)
            .await
            .expect("the holders read")
            .into_iter()
            .filter(Option::is_some)
            .count();
        assert_eq!(held, still_held, "an unanswered entry still holds its lock");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_by_file_ids_that_fails_partway_answers_and_announces_what_it_released() {
    run(|| async {
        let fixture = Fixture::new(4).await;
        fixture
            .lock(fixture.branch, "bob", &[0, 1, 2, 3], true)
            .await;
        let faulty = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReleaseFails {
                allowed: 2,
                forwarded: Default::default(),
            },
        });
        let (parts, sent) = fixture.parts_recording_unlocks(CausalStore::Plugin(faulty));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let responses = service
            .force_release(fixture.request(
                lock_v1::ForceReleaseRequest {
                    branch: Bytes::new(),
                    scope_id: id_bytes(fixture.scope()),
                    file_ids: (0..4).map(|index| file_of(&fixture, index)).collect(),
                    owner: String::new(),
                },
                "admin",
                ADMIN,
            ))
            .await
            .expect("the force-release runs")
            .into_inner();
        let (answers, failure) = outcome(responses).await;
        assert_eq!(failure.expect("the stream fails").code(), Code::Unavailable);
        let answered: Vec<Bytes> = answers
            .into_iter()
            .flat_map(|answer| answer.file_ids)
            .collect();
        assert_eq!(
            sorted(answered),
            sorted(vec![file_of(&fixture, 0), file_of(&fixture, 1)]),
            "the locks released before the failure are answered"
        );
        until(|| async { sent.lock().unwrap().len() == 1 }).await;
        assert_eq!(
            sent.lock().unwrap()[0].2.len(),
            2,
            "the locks released before the failure are announced"
        );
        assert!(fixture.holder(1).await.is_none());
        assert!(fixture.holder(2).await.is_some());
    })
    .await;
}

/// Archives `branch` through `lore.revision.v1` and through the original revision service, each
/// over `causal`, and answers each one's status code, `Ok` where it archived.
async fn archive(
    fixture: &Fixture,
    causal: &CausalStore,
    branch: BranchId,
) -> [Result<(), Code>; 2] {
    archive_through(fixture, &fixture.mutable, Some(causal), branch).await
}

/// [`archive`] over the mutable store `mutable` in place of the fixture's, and over no causal lock
/// store where `causal` is `None`.
async fn archive_through(
    fixture: &Fixture,
    mutable: &Arc<dyn lore_storage::MutableStore>,
    causal: Option<&CausalStore>,
    branch: BranchId,
) -> [Result<(), Code>; 2] {
    let mut notification = MockNotificationSender::new();
    notification.expect_branch_deleted().returning(|_, _| ());
    let notification: Arc<dyn lore_revision::notification::NotificationSender> =
        Arc::new(notification);
    let authorizer = crate::util::test_support::allow_all_authorizer();
    let hooks = Arc::new(HookDispatcher::empty());
    let provider = CausalLockInstrumentProvider;
    let mut v1 =
        Request::new(lore_proto::lore::revision::v1::BranchDeleteRequest { id: branch.into() });
    v1.metadata_mut().insert_bin(
        REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(fixture.repository.data()),
    );
    let through_v1 = lore_server::grpc::revision::v1::branch_delete::handler(
        v1,
        &authorizer,
        fixture.immutable.clone(),
        mutable.clone(),
        notification.clone(),
        causal,
        &None,
        &hooks,
        &provider,
    )
    .await
    .map(drop)
    .map_err(|status| status.code());
    let mut legacy = Request::new(lore_proto::BranchDeleteRequest {
        branch: branch.into(),
    });
    legacy.metadata_mut().insert_bin(
        REPOSITORY_ID_KEY,
        tonic::metadata::BinaryMetadataValue::from_bytes(fixture.repository.data()),
    );
    let through_legacy = lore_server::grpc::handlers::branch_delete::handler(
        legacy,
        &authorizer,
        fixture.immutable.clone(),
        mutable.clone(),
        notification,
        causal,
        &hooks,
        &provider,
    )
    .await
    .map(drop)
    .map_err(|status| status.code());
    [through_v1, through_legacy]
}

/// An archive of a branch that holds a lock, where whether it is the default branch fails to read,
/// answers what the lock store did, logs the failed read, and leaves the branch live.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_the_lock_store_refuses_keeps_that_answer_beside_a_failed_default_branch_read() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let causal = CausalStore::Local(fixture.store.clone());
        let locked = fixture.child_branch("locked").await;
        fixture.lock(locked, "alice", &[0], true).await;
        let (pointer, _) = lore_revision::repository::mutable_key(
            lore_revision::repository::SALT_LORE,
            lore_revision::repository::METADATA,
            fixture.repository,
        );
        let unavailable = CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::HeldFails(|| {
                lore_revision::lock::LockError::from(lore_base::error::Unavailable)
            }),
        }));
        for (locks, code) in [
            (&causal, Code::FailedPrecondition),
            (&unavailable, Code::Unavailable),
        ] {
            let failing = FailingLoadStore::for_key(
                fixture.mutable.clone(),
                pointer,
                StoreError::internal("a load the test fails"),
            );
            let (logs, _guard) = crate::log_capture::CapturedLogs::start();
            assert_eq!(
                archive_through(&fixture, &failing, Some(locks), locked).await,
                [Err(code); 2]
            );
            let warnings = logs
                .lines()
                .into_iter()
                .filter(|line| {
                    line["level"] == "WARN" && line["fields"]["branch"] == locked.to_string()
                })
                .count();
            assert_eq!(warnings, 2, "{code:?}");
            assert_eq!(
                branch::load_name_to_id_local(fixture.context(), "locked")
                    .await
                    .ok(),
                Some(locked)
            );
        }
    })
    .await;
}

/// A throttled read of a branch's metadata answers `RESOURCE_EXHAUSTED` to a query of the branch's
/// locks and to the check for them an archive makes, and a failed one `UNAVAILABLE` where the lock
/// service reads it.
///
/// The clock is paused, so the back-off passes at once.
#[tokio::test(start_paused = true)]
async fn a_throttled_read_of_a_branch_answers_that_the_store_is_overloaded() {
    run(|| async {
        for (fault, queried, archived) in [
            (
                ReadFault::Throttled,
                Code::ResourceExhausted,
                [Err(Code::ResourceExhausted); 2],
            ),
            (
                ReadFault::Failed,
                Code::Unavailable,
                [Err(Code::Internal), Err(Code::Unavailable)],
            ),
        ] {
            let mut fixture = Fixture::new(1).await;
            let causal = CausalStore::Local(fixture.store.clone());
            let branch = fixture.child_branch("child").await;
            let metadata = branch::metadata_hash(fixture.context(), branch)
                .await
                .expect("the branch has metadata");
            fixture.immutable =
                with_blob_fault(&fixture.immutable, fixture.repository, metadata, fault).await;
            let query = lock_v1::QueryRequest {
                branch: branch.into(),
                ..lock_v1::QueryRequest::default()
            };

            let query = fixture
                .service()
                .query(fixture.request(query, "carol", READER))
                .await
                .map(drop);
            let archive = archive_through(&fixture, &fixture.mutable, Some(&causal), branch).await;

            assert_eq!(query.map_err(|status| status.code()), Err(queried));
            assert_eq!(archive, archived, "{fault:?}");
        }
    })
    .await;
}

/// An archive of a branch whose metadata the store doesn't hold answers `NOT_FOUND`, whether or not
/// the server checks for the branch's locks, and leaves the branch's name.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_of_a_branch_whose_metadata_the_store_lacks_answers_not_found() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let causal = CausalStore::Local(fixture.store.clone());
        let branch = fixture.child_branch("child").await;
        let metadata = branch::metadata_hash(fixture.context(), branch)
            .await
            .expect("the branch has metadata");
        fixture.immutable = with_blob_fault(
            &fixture.immutable,
            fixture.repository,
            metadata,
            ReadFault::Absent,
        )
        .await;

        for locks in [None, Some(&causal)] {
            assert_eq!(
                archive_through(&fixture, &fixture.mutable, locks, branch).await,
                [Err(Code::NotFound); 2],
                "with a check for locks: {}",
                locks.is_some()
            );
        }
        assert_eq!(
            branch::load_name_to_id_local(fixture.context(), "child")
                .await
                .ok(),
            Some(branch)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_holding_a_lock_or_a_reservation_is_not_archived_until_it_is_released() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let causal = CausalStore::Local(fixture.store.clone());
        let locked = fixture.child_branch("locked").await;
        let reserving = fixture.child_branch("reserving").await;
        let free = fixture.child_branch("free").await;
        fixture.lock(locked, "alice", &[0], true).await;
        fixture.lock(reserving, "alice", &[1], false).await;
        for (branch, name) in [(locked, "locked"), (reserving, "reserving")] {
            assert_eq!(
                archive(&fixture, &causal, branch).await,
                [Err(Code::FailedPrecondition); 2]
            );
            assert_eq!(
                branch::load_name_to_id_local(fixture.context(), name)
                    .await
                    .ok(),
                Some(branch),
                "the refused branch keeps its name"
            );
        }
        assert_eq!(archive(&fixture, &causal, free).await, [Ok(()); 2]);
        assert!(
            branch::load_name_to_id_local(fixture.context(), "free")
                .await
                .is_err(),
            "the archived branch gives up its name"
        );
        CausalLockStore::release(
            &*fixture.store,
            Some("alice"),
            &[(locked, fixture.file_key(fixture.files[0].0))],
            &mut Released::default(),
        )
        .await
        .expect("the release runs");
        assert_eq!(archive(&fixture, &causal, locked).await, [Ok(()); 2]);
    })
    .await;
}

/// A lock store over the fixture's whose listing of held locks fails as unavailable.
fn failing_listing(fixture: &Fixture) -> CausalStore {
    CausalStore::Plugin(Arc::new(FaultyCausalStore {
        inner: fixture.store.clone(),
        fault: Fault::HeldFails(|| {
            lore_revision::lock::LockError::from(lore_base::error::Unavailable)
        }),
    }))
}

/// The archive's refusal of a protected branch wins over the lock check: a protected branch that
/// holds a lock, over a lock store whose listing fails, answers as the archive refuses it over no
/// lock store, `FAILED_PRECONDITION` through both services, and keeps its name.
#[tokio::test(flavor = "multi_thread")]
async fn a_protected_branch_holding_a_lock_answers_the_protected_refusal() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let protected = fixture.child_branch("protected").await;
        fixture.lock(protected, "alice", &[0], true).await;
        branch::protect(fixture.context(), protected)
            .await
            .expect("the branch is protected");
        let refused = archive_through(&fixture, &fixture.mutable, None, protected).await;
        assert_eq!(refused, [Err(Code::FailedPrecondition); 2]);
        assert_eq!(
            archive(&fixture, &failing_listing(&fixture), protected).await,
            refused
        );
        assert_eq!(
            branch::load_name_to_id_local(fixture.context(), "protected")
                .await
                .ok(),
            Some(protected)
        );
    })
    .await;
}

/// The archive's refusal of the repository's default branch wins over the lock check: the default
/// branch that holds a lock, over a lock store whose listing fails, answers through each service
/// as the archive refuses it over no lock store, and keeps its name.
#[tokio::test(flavor = "multi_thread")]
async fn the_default_branch_holding_a_lock_answers_the_default_refusal() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let default = fixture.child_branch("default").await;
        fixture.lock(default, "alice", &[0], true).await;
        let context = fixture.context();
        let metadata = lore_revision::repository::RepositoryMetadata {
            name: "repository".into(),
            description: String::new(),
            default_branch: default,
            default_branch_name: "default".into(),
            creator: "creator".into(),
            created: 1,
        };
        let stored = lore_revision::repository::metadata_store(context.clone(), metadata)
            .await
            .expect("the metadata is stored");
        lore_revision::repository::metadata_store_hash(context, stored)
            .await
            .expect("the metadata pointer is stored");
        let refused = archive_through(&fixture, &fixture.mutable, None, default).await;
        assert_eq!(refused[0], Err(Code::FailedPrecondition));
        assert_eq!(
            archive(&fixture, &failing_listing(&fixture), default).await,
            refused
        );
        assert_eq!(
            branch::load_name_to_id_local(fixture.context(), "default")
                .await
                .ok(),
            Some(default)
        );
    })
    .await;
}

/// An archive sent again after one that archived the branch answers the archived record whatever
/// the lock store answers: a lock taken on the branch after its archive, and a lock store whose
/// listing fails, refuse nothing, as the archive has nothing left to do.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_sent_again_answers_the_archived_record_whatever_the_lock_store() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let causal = CausalStore::Local(fixture.store.clone());
        let archived = fixture.child_branch("archived").await;
        assert_eq!(archive(&fixture, &causal, archived).await, [Ok(()); 2]);
        fixture.lock(archived, "alice", &[0], true).await;
        assert_eq!(archive(&fixture, &causal, archived).await, [Ok(()); 2]);
        let failing = CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::HeldFails(|| {
                lore_revision::lock::LockError::from(lore_base::error::Unavailable)
            }),
        }));
        assert_eq!(archive(&fixture, &failing, archived).await, [Ok(()); 2]);
    })
    .await;
}

/// An archive of a live branch that holds a lock fails where the read of the branch's name fails,
/// rather than taking the branch for one archived already and skipping the listing of its locks.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_whose_name_read_fails_fails_rather_than_skipping_the_locks() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let causal = CausalStore::Local(fixture.store.clone());
        let locked = fixture.child_branch("locked").await;
        fixture.lock(locked, "alice", &[0], true).await;
        let failing: Arc<dyn lore_storage::MutableStore> =
            lore_storage::test_util::HookedStore::wrap(
                fixture.mutable.clone(),
                |call, _, key_type| match (call, key_type) {
                    (
                        lore_storage::test_util::StoreCall::Load,
                        lore_base::types::KeyType::BranchId,
                    ) => Err(lore_storage::StoreError::from(
                        lore_base::error::Disconnected,
                    )),
                    _ => Ok(()),
                },
                None,
            );
        let archived = archive_through(&fixture, &failing, Some(&causal), locked).await;
        assert!(archived.iter().all(Result::is_err), "{archived:?}");
        assert_eq!(
            branch::load_name_to_id_local(fixture.context(), "locked")
                .await
                .ok(),
            Some(locked)
        );
    })
    .await;
}

/// An archive of a branch whose metadata records a restore it settles lists the branch's locks,
/// though the branch's name no longer maps to it: a branch that holds a lock is refused.
#[tokio::test(flavor = "multi_thread")]
async fn an_archive_that_settles_a_restore_refuses_a_branch_that_holds_a_lock() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let causal = CausalStore::Local(fixture.store.clone());
        let restoring = fixture.child_branch("restoring").await;
        assert_eq!(archive(&fixture, &causal, restoring).await, [Ok(()); 2]);
        fixture.lock(restoring, "alice", &[0], true).await;
        let mut metadata = branch::metadata(fixture.context(), restoring)
            .await
            .expect("the archived branch has metadata");
        metadata
            .set_string(branch::RESTORING, "restored")
            .expect("recording a stopped restore");
        let stopped = metadata
            .serialize(fixture.context())
            .await
            .expect("storing the metadata");
        branch::mutable_store_metadata(fixture.context(), restoring, stopped)
            .await
            .expect("storing the metadata hash");
        assert_eq!(
            archive(&fixture, &causal, restoring).await,
            [Err(Code::FailedPrecondition); 2]
        );
    })
    .await;
}

/// An owner-wide force release that announces more than [`IN_FLIGHT`] locks in each of two
/// scopes, every one resolved against one revision that neither holder branch holds as its
/// latest, reads that revision once: a second read would wait at the gate.
#[tokio::test(flavor = "multi_thread")]
async fn locks_of_several_branches_resolved_against_one_revision_read_it_once() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let elsewhere = Context::from(uuid::Uuid::now_v7());
        let mut holders = Vec::new();
        for (scope, name) in [(fixture.scope(), "first"), (elsewhere, "second")] {
            let holder = fixture.child_branch(name).await;
            fixture.retree(holder, None).await;
            fixture
                .lock_files(scope, holder, "alice", &fresh_files(IN_FLIGHT + 8), true)
                .await;
            holders.push(holder);
        }
        let gate = GatedGetStore::passing_first(fixture.immutable.clone(), [fixture.revision], 1);
        let (mut parts, sent) =
            fixture.parts_recording_unlocks(CausalStore::Local(fixture.store.clone()));
        parts.immutable_store = gate.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let request = lock_v1::ForceReleaseRequest {
            owner: "alice".into(),
            ..Default::default()
        };

        let released = tokio::select! {
            released = force_release_scoped(&fixture, &service, request) => released,
            () = gate.wait_for_in_flight(|held| *held > 0) => {
                panic!("the resolved revision was read again")
            }
        };

        assert_eq!(
            released.iter().map(|(_, files)| files.len()).sum::<usize>(),
            2 * (IN_FLIGHT + 8)
        );
        assert_eq!(gate.in_flight(), 0);
        drop(sent);
    })
    .await;
}

/// An owner-wide force release whose locks, held on several branches, span more than one window
/// of a listing that names the branches in turn reads each holder branch's latest revision once:
/// a second read would wait at the gate.
#[tokio::test(flavor = "multi_thread")]
async fn a_force_release_over_several_windows_reads_each_holder_branch_once() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let mut latests = Vec::new();
        for name in ["first", "second", "third"] {
            let holder = fixture.child_branch(name).await;
            fixture.retree(holder, None).await;
            fixture
                .lock_files(
                    fixture.scope(),
                    holder,
                    "alice",
                    &fresh_files(BATCH / 2),
                    true,
                )
                .await;
            latests.push(
                branch::load_latest(fixture.context(), holder)
                    .await
                    .expect("the holder branch has a latest revision"),
            );
        }
        let gate = GatedGetStore::passing_first(fixture.immutable.clone(), latests, 3);
        let interleaved = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::InterleavedHeld,
        });
        let (mut parts, sent) = fixture.parts_recording_unlocks(CausalStore::Plugin(interleaved));
        parts.immutable_store = gate.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let request = lock_v1::ForceReleaseRequest {
            owner: "alice".into(),
            ..Default::default()
        };

        let released = tokio::select! {
            released = force_release_scoped(&fixture, &service, request) => released,
            () = gate.wait_for_in_flight(|held| *held > 0) => {
                panic!("a holder branch's latest revision was read again")
            }
        };

        assert!(released.len() > 1, "the locks span several windows");
        assert_eq!(
            released.iter().map(|(_, files)| files.len()).sum::<usize>(),
            3 * (BATCH / 2)
        );
        assert_eq!(gate.in_flight(), 0);
        drop(sent);
    })
    .await;
}
