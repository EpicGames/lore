// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Acquisitions that a call inside the server drives: all of a call's files or none, on one branch
//! or several, stopped at their reservations or confirmed, within the call's place and deadline.

use std::sync::atomic::AtomicBool;

use lore_base::cancellation::Cancellation;
use lore_base::types::KeyType;
use lore_revision::lock::causal::CausalLockStore;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::ReleasedLock;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::transaction::CONFIRM_MARGIN_MS;
use lore_revision::lock::causal::transaction::DEADLINE_MARGIN_MS;
use lore_revision::revision::caught_up::WALK_GROUP;
use lore_server::grpc::causal_lock::acquire::call::BranchFiles;
use lore_server::grpc::causal_lock::acquire::call::CALL_PLACES;
use lore_server::grpc::causal_lock::acquire::call::CallPlace;
use lore_server::grpc::causal_lock::acquire::call::LockedFiles;
use lore_server::grpc::causal_lock::acquire::call::NotLocked;
use lore_server::grpc::lock_service::LockHook;
use lore_server::hooks::HookPoint;
use lore_server::hooks::context::METADATA_CALLER;
use lore_server::hooks::context::METADATA_LOCK_COUNT;
use lore_storage::test_util::CallGate;
use lore_storage::test_util::HookedImmutableStore;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;

use super::*;
use crate::grpc::stalled_notification::StalledNotification;
use crate::util::hook_recorder::context_recording_dispatcher;

/// How long a call has from when it asks for its place, by default.
const DEADLINE: Duration = Duration::from_secs(20);

/// How long a call has from then until it can no longer confirm.
const LAST_CONFIRM: Duration = Duration::from_secs(25);

impl Fixture {
    /// The files at `indices`, as a call locks them on `branch`, whose latest is the fixture's
    /// revision.
    async fn branch_files(&self, branch: BranchId, indices: &[usize]) -> BranchFiles {
        self.branch_files_through(self.context(), branch, indices)
            .await
    }

    /// [`Self::branch_files`], read through `repository`.
    async fn branch_files_through(
        &self,
        repository: Arc<RepositoryContext>,
        branch: BranchId,
        indices: &[usize],
    ) -> BranchFiles {
        let latest = in_memory::revision_state(&repository, self.revision).await;
        BranchFiles {
            named: (repository.id, branch),
            repository,
            branch,
            scope: self.scope(),
            latest,
            files: indices
                .iter()
                .map(|index| (self.files[*index].0, self.files[*index].1))
                .collect(),
        }
    }

    /// Another repository of `count` files, with stores of its own but this one's causal lock store.
    async fn sharing_locks(&self, count: usize) -> Self {
        let mut other = Self::new(count).await;
        other.store = self.store.clone();
        other
    }

    /// Holds file `index`'s lock for `user` on `branch`, confirmed where `confirmed`, and answers the
    /// transaction that took it.
    async fn hold_file(
        &self,
        branch: BranchId,
        user: &str,
        index: usize,
        confirmed: bool,
    ) -> TransactionId {
        let transaction = TransactionId::now();
        self.hold_file_under(transaction, branch, user, index, confirmed)
            .await;
        transaction
    }

    /// [`Self::hold_file`] under `transaction`.
    async fn hold_file_under(
        &self,
        transaction: TransactionId,
        branch: BranchId,
        user: &str,
        index: usize,
        confirmed: bool,
    ) {
        let (file, node_id, _) = self.files[index];
        let reservation = Reservation {
            key: self.key(file),
            file,
            granted_content: None,
            node_id,
            resolved_revision: self.revision,
        };
        self.store
            .reserve_one(
                transaction,
                branch,
                &user.into(),
                self.repository,
                self.scope(),
                &reservation,
            )
            .expect("the file is free");
        if confirmed {
            let entries = [(reservation.key, None)];
            let not_confirmed = self.store.confirm(transaction, &entries).await;
            assert_eq!(not_confirmed.expect("the lock confirms"), []);
        }
    }

    /// The transaction, user and confirmation of each file's lock, `None` where it has none.
    async fn held(&self) -> Vec<Option<(TransactionId, String, bool)>> {
        let mut held = Vec::with_capacity(self.files.len());
        for index in 0..self.files.len() {
            let holder = self.holder(index).await;
            held.push(
                holder.map(|lock| (lock.transaction, lock.owner.to_string(), lock.confirmed)),
            );
        }
        held
    }

    /// Ends file `index`'s lock or reservation, whoever has it.
    async fn release_file(&self, index: usize) {
        let file = [self.file_key(self.files[index].0)];
        let mut released = Vec::new();
        let release = self.store.force_release(&file, None, &mut released);
        release.await.expect("the file is released");
    }

    /// Whether no file has a lock or a reservation.
    async fn is_free(&self) -> bool {
        self.held().await.iter().all(Option::is_none)
    }
}

async fn lock_place(service: &LoreCausalLockService) -> CallPlace {
    service.lock_place(1).await.expect("a place is free")
}

/// Locks `branches` for alice in a call with a place of its own.
async fn lock(
    service: &LoreCausalLockService,
    branches: Vec<BranchFiles>,
) -> Result<Vec<LockedFiles>, NotLocked> {
    let place = service.lock_place(branches.len()).await;
    let place = place.map_err(NotLocked::Failed)?;
    service.lock_files(&place, "alice", branches, None).await
}

/// A file a call was refused for: its outcome, and the branch and user of its holder.
type RefusedFile = (Context, Outcome, Bytes, String);

/// The repository, branch and files that `refused` says a call was refused for.
fn refusal<T>(refused: Result<T, NotLocked>) -> (RepositoryId, BranchId, Vec<RefusedFile>) {
    match refused {
        Err(NotLocked::Refused {
            repository,
            branch,
            files,
        }) => (
            repository,
            branch,
            files
                .into_iter()
                .map(|file| {
                    (
                        Context::from(&file.file_id[..]),
                        file.outcome(),
                        file.holder,
                        file.holder_owner,
                    )
                })
                .collect(),
        ),
        Err(other) => panic!("the call is refused, not ended by {other:?}"),
        Ok(_) => panic!("the call is refused"),
    }
}

/// The status a call failed with.
fn failed<T>(outcome: Result<T, NotLocked>) -> Status {
    match outcome {
        Err(NotLocked::Failed(status)) => status,
        Err(other) => panic!("the call fails, not {other:?}"),
        Ok(_) => panic!("the call fails"),
    }
}

/// A contention on file `index` of `fixture` with `branch`'s lock for `user`.
fn contended(fixture: &Fixture, index: usize, branch: BranchId, user: &str) -> RefusedFile {
    (
        fixture.files[index].0,
        Outcome::Contention,
        Bytes::copy_from_slice(branch.data()),
        user.to_string(),
    )
}

/// A service over `fixture`'s stores whose causal lock store does as `fault` says, and the store.
fn faulty_service(
    fixture: &Fixture,
    fault: Fault,
) -> (LoreCausalLockService, Arc<FaultyCausalStore>) {
    let store = Arc::new(FaultyCausalStore {
        inner: fixture.store.clone(),
        fault,
    });
    let parts = fixture.parts(CausalStore::Plugin(store.clone()));
    (
        Fixture::service_with(parts, AcquireLimits::default()),
        store,
    )
}

/// Runs `call` as a request that `cancellation` cancels.
async fn cancelled_by<T>(cancellation: &Cancellation, call: impl Future<Output = T>) -> T {
    let execution =
        lore_server::util::core_hop::with_request_cancellation(cancellation.clone(), async {
            lore_server::util::setup_execution("test", String::new(), String::new())
        })
        .await;
    LORE_CONTEXT.scope(execution, call).await
}

/// A step that cancels `cancellation` once it has run `after` times.
fn cancel_after(cancellation: &Cancellation, after: usize) -> Fault {
    let cancellation = cancellation.clone();
    let runs = AtomicUsize::new(0);
    Fault::BeforeReserve(Box::new(move || {
        if runs.fetch_add(1, Ordering::Relaxed) == after {
            cancellation.cancel();
        }
        Box::pin(std::future::ready(()))
    }))
}

/// A call takes the lock of each of its files for its user, answers them with the transaction that
/// took them, and announces them once.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_takes_the_lock_of_each_of_its_files() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let (notification, announced) = recording_notifications();
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let files = fixture.branch_files(fixture.branch, &[2, 0, 1, 0]).await;
        let locked = lock(&service, vec![files]).await.expect("the call locks");
        let [locked] = &locked[..] else {
            panic!("the call locks on one branch");
        };
        assert_eq!(locked.repository, fixture.repository);
        assert_eq!(locked.branch, fixture.branch);
        assert!(
            fixture
                .files
                .iter()
                .map(|(file, _, _)| file)
                .eq(&locked.files)
        );
        let held = (locked.transaction, "alice".to_string(), true);
        assert_eq!(fixture.held().await, vec![Some(held); 3]);
        let announced = announced.lock().unwrap();
        let [(branch, user, resources)] = &announced[..] else {
            panic!("the locks are announced once");
        };
        assert_eq!((*branch, user.as_str()), (fixture.branch, "alice"));
        assert_eq!(resources.len(), 3);
    })
    .await;
}

/// A file someone else holds refuses the call, which names the holder and keeps nothing, however the
/// call was to end.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_someone_else_holds_refuses_the_whole_call() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let service = fixture.service();
        let other = fixture.another_branch("other").await;
        fixture.hold_file(other, "bob", 1, true).await;
        let held = fixture.held().await;
        let files = fixture.branch_files(fixture.branch, &[0, 1, 2]).await;
        let expected = (
            fixture.repository,
            fixture.branch,
            vec![contended(&fixture, 1, other, "bob")],
        );
        assert_eq!(refusal(lock(&service, vec![files.clone()]).await), expected);
        assert_eq!(fixture.held().await, held);
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", vec![files]).await;
        assert_eq!(refusal(reserved), expected);
        assert_eq!(fixture.held().await, held);
    })
    .await;
}

/// A lock the user holds on the branch counts as already held and is left out of the answer. One that
/// another user holds there refuses the call, which asks the authorizer nothing, though an `Acquire`
/// stream grants it to a caller who may act for that user.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_user_s_own_lock_counts_as_already_held() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Tier::Resource.authorizer();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        fixture.hold_file(fixture.branch, "alice", 0, true).await;
        let files = fixture.branch_files(fixture.branch, &[0, 1]).await;
        let locked = lock(&service, vec![files.clone()]).await;
        let locked = locked.expect("the call locks");
        assert_eq!(locked[0].files, [fixture.files[1].0]);
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", vec![files.clone()]);
        let reserved = reserved.await.expect("the call reserves");
        let held = |index: usize| (fixture.repository, fixture.branch, fixture.files[index].0);
        assert_eq!(reserved.already_held(), [held(0), held(1)]);
        reserved.cancel().await;

        let mut admin = fixture
            .open(&service, fixture.open_message(fixture.branch), |request| {
                let actions = ["write", "admin"];
                as_user(request, fixture.repository, "carol", &actions)
            })
            .await
            .expect("the acquisition opens");
        fixture.entry(&admin, 0).await;
        assert!(admin.result().await.already_held);
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.authorizer = Arc::new(crate::authnz::repository_authorizer::RefusingAuthorizer(
            Status::unavailable("the authorizer can't answer"),
        ));
        let unanswered = Fixture::service_with(parts, AcquireLimits::default());
        let contended = [0, 1].map(|index| contended(&fixture, index, fixture.branch, "alice"));
        for service in [service, unanswered] {
            let place = lock_place(&service).await;
            let refused = service.lock_files(&place, "carol", vec![files.clone()], None);
            assert_eq!(refusal(refused.await).2, contended);
        }
    })
    .await;
}

/// A call locks a mergeable file, which an `Acquire` stream answers as not unmergeable, and doesn't
/// lock one its branch doesn't have.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_locks_a_mergeable_file_and_none_the_branch_lacks() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        fixture.store_metadata("").await;
        let service = fixture.service();
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        assert_eq!(outcome(&client.result().await), Outcome::NotUnmergeable);
        let files = fixture.branch_files(fixture.branch, &[0]).await;
        assert!(lock(&service, vec![files]).await.is_ok());
        assert!(fixture.holder(0).await.is_some_and(|lock| lock.confirmed));

        let mut files = fixture.branch_files(fixture.branch, &[1]).await;
        let unknown = Context::from([0xff; 16]);
        files.files.push((unknown, fixture.files[0].1));
        let refused = refusal(lock(&service, vec![files]).await);
        let missing = (unknown, Outcome::NotInBranch, Bytes::new(), String::new());
        assert_eq!(refused.2, [missing]);
        assert!(fixture.holder(1).await.is_none());
    })
    .await;
}

/// A call that stops at its reservations holds each file unconfirmed until it cancels them, whatever
/// the file's chain latest, and whatever the original lock service's store holds on its path, which
/// refuses a call that confirms.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_can_stop_at_its_reservations() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        fixture.seed_behind(0).await;
        let legacy = Arc::new(LocalLockStore::default());
        let resource = assemble_resource_for_path(&fixture.files[1].2, fixture.branch);
        legacy
            .lock_resources("alice", fixture.repository, &[resource])
            .await
            .expect("the original lock is taken");
        let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let files = fixture.branch_files(fixture.branch, &[0, 1]).await;

        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", vec![files.clone()]);
        let mut reserved = reserved.await.expect("the call reserves");
        assert_eq!(reserved.already_held(), []);
        let held = fixture.held().await;
        assert!(held.iter().flatten().count() == 2);
        assert!(
            held.iter()
                .flatten()
                .all(|(_, user, confirmed)| user == "alice" && !confirmed)
        );
        reserved.keep().await.expect("the files are still reserved");
        assert_eq!(fixture.held().await, held, "nothing is reserved again");
        reserved.cancel().await;
        assert!(fixture.is_free().await);

        let refused = refusal(lock(&service, vec![files]).await);
        assert_eq!(refused.2, [contended(&fixture, 1, fixture.branch, "alice")]);
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A store call that fails fails the call with its status, and leaves no lock: a reservation the store
/// didn't take, one it took and answered with a failure, a confirm it stopped after one lock, and one
/// it made and answered with a failure as it went out of reach.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_store_call_fails_the_call_and_leaves_nothing() {
    run(|| async {
        let faults = [
            Fault::ReserveFails(|| lore_base::error::Unavailable.into()),
            Fault::ReserveAppliesThenFails(|| lore_base::error::Unavailable.into()),
            Fault::ConfirmFailsAfterOne,
            Fault::OutageAtConfirm,
        ];
        for (at, fault) in faults.into_iter().enumerate() {
            let fixture = Fixture::new(3).await;
            let (service, _) = faulty_service(&fixture, fault);
            let files = fixture.branch_files(fixture.branch, &[0, 1, 2]).await;
            let status = failed(lock(&service, vec![files]).await);
            assert_eq!(status.code(), Code::Unavailable, "fault {at}");
            assert!(fixture.is_free().await, "fault {at}");
        }

        let fixture = Fixture::new(2).await;
        let fault = Fault::HoldersFail(|| lore_base::error::Unavailable.into());
        let (service, _) = faulty_service(&fixture, fault);
        let files = fixture.branch_files(fixture.branch, &[0, 1]).await;
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", vec![files]).await;
        let mut reserved = reserved.expect("the call reserves");
        assert_eq!(failed(reserved.keep().await).code(), Code::Unavailable);
        reserved.cancel().await;
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A request cancelled while it reserves, at any of its reservations on either of its branches, or
/// before it confirms, fails as cancelled and leaves no reservation.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_leaves_no_reservation() {
    run(|| async {
        for after in [0, 1, 2, 3] {
            let first = Fixture::new(2).await;
            let second = first.sharing_locks(2).await;
            let cancellation = Cancellation::new();
            let (service, _) = faulty_service(&first, cancel_after(&cancellation, after));
            let branches = vec![
                first.branch_files(first.branch, &[0, 1]).await,
                second.branch_files(second.branch, &[0, 1]).await,
            ];
            let outcome = cancelled_by(&cancellation, lock(&service, branches)).await;
            assert_eq!(failed(outcome).code(), Code::Cancelled, "after {after}");
            assert!(first.is_free().await && second.is_free().await);
        }

        let fixture = Fixture::new(1).await;
        let cancellation = Cancellation::new();
        let cancel = cancellation.clone();
        let mutable = HookedStore::wrap(
            fixture.mutable.clone(),
            move |call, _: Hash, _: KeyType| {
                if call == StoreCall::Load {
                    cancel.cancel();
                }
                Ok(())
            },
            None,
        );
        let repository = Arc::new(RepositoryContext::new_server_context(
            fixture.immutable.clone(),
            mutable,
            fixture.repository,
            allow_all_repositories(),
        ));
        let files = fixture
            .branch_files_through(repository, fixture.branch, &[0])
            .await;
        let outcome = cancelled_by(&cancellation, lock(&fixture.service(), vec![files])).await;
        assert_eq!(failed(outcome).code(), Code::Cancelled);
        assert!(cancellation.is_cancelled(), "as it checks its branch");
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A fixture of `count` files whose locks lapse by a clock the test moves.
async fn on_a_manual_clock(count: usize) -> (Fixture, Clock) {
    let clock = Clock::manual(lore_revision::util::time::timestamp());
    let mut fixture = Fixture::new(count).await;
    fixture.store = Arc::new(LocalCausalLockStore::new(
        Lease::default(),
        clock.clone(),
        CausalLockMetrics::new(&CausalLockInstrumentProvider),
    ));
    (fixture, clock)
}

/// A reservation that was released before the call reads it back is reserved again, under another
/// transaction, and so is one that ran out, though the call's deadline is over by then. The call then
/// cancels both.
#[tokio::test(start_paused = true)]
async fn a_reservation_lost_before_it_is_read_back_is_taken_again() {
    run(|| async {
        let (fixture, clock) = on_a_manual_clock(3).await;
        let service = fixture.service();
        let files = fixture.branch_files(fixture.branch, &[0, 1, 2]).await;
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", vec![files]).await;
        let mut reserved = reserved.expect("the call reserves");
        let before = fixture.held().await;
        let mut released: Vec<ReleasedLock> = Vec::new();
        let file = fixture.file_key(fixture.files[1].0);
        CausalLockStore::force_release(&*fixture.store, &[file], None, &mut released)
            .await
            .expect("the file is released");
        reserved.keep().await.expect("the file is reserved again");
        let after = fixture.held().await;
        assert_eq!((&after[0], &after[2]), (&before[0], &before[2]));
        let again = after[1].as_ref().expect("the file is reserved");
        assert_ne!(Some(again), before[1].as_ref());
        assert!(!again.2);

        let lasts = Lease::default().reservation_ms + 1;
        clock.advance(lasts);
        tokio::time::advance(Duration::from_millis(lasts)).await;
        assert!(fixture.is_free().await);
        reserved.keep().await.expect("the files are reserved again");
        let last = fixture.held().await;
        assert!(last.iter().flatten().all(|(id, _, _)| *id > again.0));
        assert_eq!(last.iter().flatten().count(), 3);
        reserved.cancel().await;
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A file someone else locked, or keeps reserved past the time the call has to take it again, refuses
/// the call, which names its holder alone, and gives up the branch's other file that it was taking
/// again. A lock of the call's own user on the branch refuses nothing.
#[tokio::test(start_paused = true)]
async fn a_lost_reservation_that_someone_else_has_refuses_the_call() {
    run(|| async {
        for (confirmed, own) in [(true, false), (false, false), (true, true)] {
            let (fixture, clock) = on_a_manual_clock(2).await;
            let service = fixture.service();
            let other = fixture.another_branch("other").await;
            let files = fixture.branch_files(fixture.branch, &[0, 1]).await;
            let place = lock_place(&service).await;
            let reserved = service.reserve_files(place, "alice", vec![files]).await;
            let mut reserved = reserved.expect("the call reserves");
            clock.advance(Lease::default().reservation_ms + 1);
            let (branch, user) = if own {
                (fixture.branch, "alice")
            } else {
                (other, "bob")
            };
            let taken = fixture.hold_file(branch, user, 1, confirmed).await;

            let started = tokio::time::Instant::now();
            let kept = reserved.keep().await;
            let waited = started.elapsed();
            if own {
                kept.expect("the user holds the file");
            } else {
                assert_eq!(refusal(kept).2, [contended(&fixture, 1, other, "bob")]);
            }
            let waits = !confirmed;
            assert_eq!(waited >= Duration::from_secs(5), waits);
            assert!(waited < Duration::from_secs(6));
            assert_eq!(fixture.holder(0).await.is_some(), own);
            reserved.cancel().await;
            assert!(fixture.holder(0).await.is_none());
            let holder = fixture.holder(1).await.expect("the other lock stays");
            assert_eq!(holder.transaction, taken);
        }
    })
    .await;
}

/// A file a call lost stays lost until the call has it again: another `keep` fails while someone else
/// has it, and takes it once they don't.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_a_call_lost_stays_lost_until_it_has_it_again() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = fixture.service();
        let other = fixture.another_branch("other").await;
        let files = fixture.branch_files(fixture.branch, &[0, 1]).await;
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", vec![files]).await;
        let mut reserved = reserved.expect("the call reserves");
        fixture.release_file(1).await;
        fixture.hold_file(other, "bob", 1, true).await;
        for _ in 0..2 {
            let kept = reserved.keep().await;
            assert_eq!(refusal(kept).2, [contended(&fixture, 1, other, "bob")]);
        }
        fixture.release_file(1).await;
        reserved.keep().await.expect("the file is free again");
        for lock in fixture.held().await {
            let (_, user, confirmed) = lock.expect("the file is reserved");
            assert_eq!((user.as_str(), confirmed), ("alice", false));
        }
        reserved.cancel().await;
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A cancelled call still takes a file again that it lost: what it wrote under the reservation stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_call_keeps_its_files_all_the_same() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let cancellation = Cancellation::new();
        let call = async {
            let files = fixture.branch_files(fixture.branch, &[0]).await;
            let place = lock_place(&service).await;
            let reserved = service.reserve_files(place, "alice", vec![files]).await;
            let mut reserved = reserved.expect("the call reserves");
            fixture.release_file(0).await;
            cancellation.cancel();
            reserved.keep().await.expect("the file is free");
            assert!(fixture.holder(0).await.is_some());
            reserved.cancel().await;
        };
        cancelled_by(&cancellation, call).await;
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A call that loses a reservation in one of its repositories takes that one again, and keeps the one
/// it has in the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_takes_again_the_reservation_it_lost_in_one_repository_alone() {
    run(|| async {
        for losing in 0..2 {
            let (first, second) = two_repositories().await;
            let service = first.service();
            let place = service.lock_place(2).await.expect("places are free");
            let branches = one_each([&first, &second]).await;
            let reserved = service.reserve_files(place, "alice", branches).await;
            let mut reserved = reserved.expect("the call reserves");
            let fixtures = [&first, &second];
            let transaction = async |at: usize| {
                let holder = fixtures[at].holder(0).await;
                holder.expect("the file is reserved").transaction
            };
            let before = [transaction(0).await, transaction(1).await];
            fixtures[losing].release_file(0).await;
            reserved.keep().await.expect("both files are free");
            let after = [transaction(0).await, transaction(1).await];
            assert_ne!(after[losing], before[losing]);
            assert_eq!(after[1 - losing], before[1 - losing]);
            reserved.cancel().await;
            assert!(first.is_free().await && second.is_free().await);
        }
    })
    .await;
}

/// A call that lost its reservations in both of its repositories takes them again in the order it
/// reserved in, which every call shares.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_takes_again_what_it_lost_in_the_order_it_reserved_in() {
    run(|| async {
        let (first, second) = two_repositories().await;
        let service = first.service();
        let place = service.lock_place(2).await.expect("places are free");
        let branches = one_each([&first, &second]).await;
        let reserved = service.reserve_files(place, "alice", branches).await;
        let mut reserved = reserved.expect("the call reserves");
        first.release_file(0).await;
        second.release_file(0).await;
        reserved.keep().await.expect("both files are free");
        let [one, other] = [first.holder(0).await, second.holder(0).await]
            .map(|holder| holder.expect("the file is reserved").transaction);
        assert!(one < other, "the later transaction reserved in the first");
        reserved.cancel().await;
    })
    .await;
}

/// A reservation the store fails to cancel stays until it lapses.
#[tokio::test(flavor = "multi_thread")]
async fn a_reservation_that_can_t_be_cancelled_lapses() {
    run(|| async {
        let (fixture, clock) = on_a_manual_clock(1).await;
        let fault = Fault::CancelFailsOnce(AtomicBool::new(true));
        let (service, _) = faulty_service(&fixture, fault);
        let files = fixture.branch_files(fixture.branch, &[0]).await;
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", vec![files]).await;
        reserved.expect("the call reserves").cancel().await;
        assert!(!fixture.is_free().await);
        clock.advance(Lease::default().reservation_ms + 1);
        assert!(fixture.is_free().await);
    })
    .await;
}

/// Two repositories with one file each, whose locks one store holds, the one a call reserves in first
/// before the other.
async fn two_repositories() -> (Fixture, Fixture) {
    let fixture = Fixture::new(1).await;
    let other = fixture.sharing_locks(1).await;
    if fixture.repository < other.repository {
        (fixture, other)
    } else {
        (other, fixture)
    }
}

/// The one file of each of `repositories`, on its branch.
async fn one_each(repositories: [&Fixture; 2]) -> Vec<BranchFiles> {
    vec![
        repositories[0]
            .branch_files(repositories[0].branch, &[0])
            .await,
        repositories[1]
            .branch_files(repositories[1].branch, &[0])
            .await,
    ]
}

/// A call over two repositories takes both files' locks, whichever it names first. Where the second is
/// refused, or its confirm fails, it has neither, and announces neither.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_over_two_repositories_locks_in_both_or_in_none() {
    run(|| async {
        let (first, second) = two_repositories().await;
        let service = first.service();
        let locked = lock(&service, one_each([&second, &first]).await).await;
        let locked = locked.expect("the call locks");
        assert_eq!(
            [locked[0].repository, locked[1].repository],
            [first.repository, second.repository]
        );
        for fixture in [&first, &second] {
            assert!(fixture.holder(0).await.is_some_and(|lock| lock.confirmed));
        }

        let (first, second) = two_repositories().await;
        let service = first.service();
        let other = second.another_branch("other").await;
        second.hold_file(other, "bob", 0, true).await;
        let refused = lock(&service, one_each([&first, &second]).await).await;
        let expected = vec![contended(&second, 0, other, "bob")];
        assert_eq!(
            refusal(refused),
            (second.repository, second.branch, expected)
        );
        assert!(first.is_free().await);

        let (first, second) = two_repositories().await;
        let (notification, announced) = recording_notifications();
        let mut parts = first.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner: first.store.clone(),
            fault: Fault::ConfirmFailsSecond(AtomicUsize::new(0)),
        })));
        parts.notification = Arc::new(notification);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let status = failed(lock(&service, one_each([&first, &second]).await).await);
        assert_eq!(status.code(), Code::Unavailable);
        assert!(first.is_free().await && second.is_free().await);
        assert!(announced.lock().unwrap().is_empty());
    })
    .await;
}

/// A call whose reservation is released before it confirms takes no lock, and can be tried again.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_lost_a_reservation_confirms_none() {
    run(|| async {
        let (first, second) = two_repositories().await;
        let store = second.store.clone();
        let file = second.file_key(second.files[0].0);
        let (service, _) = faulty_service(
            &first,
            Fault::BeforeConfirm(Box::new(move || {
                let store = store.clone();
                Box::pin(async move {
                    let mut released = Vec::new();
                    CausalLockStore::force_release(&*store, &[file], None, &mut released)
                        .await
                        .expect("the file is released");
                })
            })),
        );
        let status = failed(lock(&service, one_each([&first, &second]).await).await);
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert!(first.is_free().await && second.is_free().await);
    })
    .await;
}

/// A call that waits in its second repository for an older reservation gives up at its one deadline,
/// counted from when it asked for its place, naming the holder, and keeps nothing in the first.
#[tokio::test(start_paused = true)]
async fn a_call_that_waits_for_others_ends_at_its_one_deadline() {
    run(|| async {
        let (first, second) = two_repositories().await;
        let service = first.service();
        let asked = tokio::time::Instant::now();
        let place = service.lock_place(2).await.expect("places are free");
        tokio::time::advance(Duration::from_secs(8)).await;
        let mut others = Vec::new();
        for fixture in [&first, &second] {
            let other = fixture.another_branch("other").await;
            fixture.hold_file(other, "bob", 0, false).await;
            others.push(other);
        }
        let branches = one_each([&first, &second]).await;
        let releases_first = async {
            tokio::time::sleep(Duration::from_secs(6)).await;
            let mut released = Vec::new();
            let file = first.file_key(first.files[0].0);
            CausalLockStore::force_release(&*first.store, &[file], None, &mut released)
                .await
                .expect("the first file is released");
        };
        let calling = service.lock_files(&place, "alice", branches, None);
        let (refused, ()) = futures::join!(calling, releases_first);
        assert_eq!(
            refusal(refused).2,
            [contended(&second, 0, others[1], "bob")]
        );
        let took = asked.elapsed();
        assert!(took >= DEADLINE && took < DEADLINE + Duration::from_secs(1));
        assert!(first.is_free().await);
    })
    .await;
}

/// A call whose branch moved on a file since it resolved it takes no lock, and can try again with its
/// place: under the same deadline, past which it takes none.
#[tokio::test(start_paused = true)]
async fn a_second_try_after_a_branch_moved_runs_under_the_same_deadline() {
    run(|| async {
        let mut fixture = Fixture::new(1).await;
        let service = fixture.service();
        let place = lock_place(&service).await;
        let stale = fixture.branch_files(fixture.branch, &[0]).await;
        fixture.change_files(0..1, 7).await;
        let first = service.lock_files(&place, "alice", vec![stale], None).await;
        assert!(matches!(first, Err(NotLocked::BranchMoved)), "{first:?}");
        assert!(fixture.is_free().await);

        let files = fixture.branch_files(fixture.branch, &[0]).await;
        tokio::time::advance(DEADLINE - Duration::from_secs(1)).await;
        let second = service.lock_files(&place, "alice", vec![files.clone()], None);
        assert_eq!(second.await.expect("the call locks")[0].files.len(), 1);

        let mut released = Vec::new();
        let file = fixture.file_key(fixture.files[0].0);
        CausalLockStore::force_release(&*fixture.store, &[file], None, &mut released)
            .await
            .expect("the file is released");
        tokio::time::advance(Duration::from_secs(1)).await;
        let third = service.lock_files(&place, "alice", vec![files], None).await;
        assert_eq!(failed(third).code(), Code::ResourceExhausted);
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A call confirms only while each of its reservations has the margin of a confirm left: where the
/// checks before it take it past that, it takes no lock, and gives its place back then.
#[tokio::test(start_paused = true)]
async fn a_call_confirms_only_while_its_reservations_last() {
    run(|| async {
        let last = DEADLINE + Duration::from_millis(DEADLINE_MARGIN_MS)
            - Duration::from_millis(CONFIRM_MARGIN_MS);
        for (late, locks) in [
            (Duration::ZERO, true),
            (Duration::from_millis(1), false),
            (DEADLINE, false),
        ] {
            let fixture = Fixture::new(1).await;
            let latest_reads_at = last + late;
            let mutable = HookedStore::wrap(
                fixture.mutable.clone(),
                |_, _: Hash, _: KeyType| Ok(()),
                lore_storage::test_util::answered(move |_, _, call, _, _| async move {
                    if call == StoreCall::Load {
                        tokio::time::sleep(latest_reads_at).await;
                    }
                    Ok(())
                }),
            );
            let repository = Arc::new(RepositoryContext::new_server_context(
                fixture.immutable.clone(),
                mutable,
                fixture.repository,
                allow_all_repositories(),
            ));
            let files = fixture
                .branch_files_through(repository, fixture.branch, &[0])
                .await;
            let started = tokio::time::Instant::now();
            let outcome = lock(&fixture.service(), vec![files]).await;
            assert!(started.elapsed() <= last + Duration::from_millis(1));
            if locks {
                assert!(outcome.is_ok(), "{outcome:?}");
            } else {
                assert_eq!(failed(outcome).code(), Code::ResourceExhausted);
                assert!(fixture.is_free().await);
            }
        }
    })
    .await;
}

/// A call that fails gives back only what it took itself: where its reservation has run out and its
/// user has taken the file in another transaction meanwhile, that lock stays, also in a store that has
/// no release conditional on the transaction.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_fails_leaves_what_its_user_took_since() {
    run(|| async {
        for by_holder in [false, true] {
            let (fixture, clock) = on_a_manual_clock(2).await;
            let fixture = Arc::new(fixture);
            let taken = Arc::new(Mutex::new(None));
            let (holder, second) = (fixture.clone(), taken.clone());
            let takes_again = Fault::BeforeConfirm(Box::new(move || {
                let (holder, second, clock) = (holder.clone(), second.clone(), clock.clone());
                Box::pin(async move {
                    clock.advance(Lease::default().reservation_ms + 1);
                    let transaction = holder.hold_file(holder.branch, "alice", 0, true).await;
                    *second.lock().unwrap() = Some(transaction);
                })
            }));
            let releases = if by_holder {
                Fault::ReleaseTakenByHolder
            } else {
                Fault::ReleaseReports(|_released| {})
            };
            let mut store: Arc<dyn CausalLockStore> = fixture.store.clone();
            for fault in [releases, Fault::ConfirmFailsAfterOne, takes_again] {
                store = Arc::new(FaultyCausalStore {
                    inner: store,
                    fault,
                });
            }
            let parts = fixture.parts(CausalStore::Plugin(store));
            let service = Fixture::service_with(parts, AcquireLimits::default());
            let files = fixture.branch_files(fixture.branch, &[0, 1]).await;
            let status = failed(lock(&service, vec![files]).await);
            assert_eq!(status.code(), Code::Unavailable);
            let second = taken.lock().unwrap().expect("alice took the file again");
            let kept = Some((second, "alice".to_string(), true));
            assert_eq!(fixture.held().await, [kept, None]);
        }
    })
    .await;
}

/// A call that can't release what it confirmed fails with why it couldn't confirm the rest, and
/// leaves its user that lock alone: its other reservations are cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_can_t_release_a_lock_leaves_no_reservation() {
    run(|| async {
        let fixture = Fixture::new(3).await;
        let releasing = FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::ReleaseFails {
                allowed: 0,
                forwarded: AtomicUsize::new(0),
            },
        };
        let parts = fixture.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner: Arc::new(releasing),
            fault: Fault::ConfirmFailsAfterOne,
        })));
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let files = fixture.branch_files(fixture.branch, &[0, 1, 2]).await;
        let status = failed(lock(&service, vec![files]).await);
        assert_eq!(status.code(), Code::Unavailable);
        let held = fixture.held().await;
        let stays = held[0].as_ref().expect("the lock confirmed stays");
        assert_eq!((stays.1.as_str(), stays.2), ("alice", true));
        assert_eq!(held[1..], [None, None]);
    })
    .await;
}

/// A call that is about to confirm as the server shuts down takes no lock, and fails as unavailable.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_confirms_nothing_once_the_server_shuts_down() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
        let shutdown = parts.shutdown.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        shutdown.cancel();
        let files = fixture.branch_files(fixture.branch, &[0, 1]).await;
        let status = failed(lock(&service, vec![files]).await);
        assert_eq!(status.code(), Code::Unavailable);
        assert!(fixture.is_free().await);
    })
    .await;
}

/// A call confirms on all of its branches at once where its places allow the writes of all their files,
/// and otherwise on as many as it has places.
#[tokio::test(start_paused = true)]
async fn a_call_confirms_on_as_many_branches_at_once_as_its_places_allow() {
    run(|| async {
        let confirm = Duration::from_secs(1);
        let half = IN_FLIGHT / 2 + 1;
        for (count, places, rounds) in [(1, 1, 1), (half, 1, 2), (half, 2, 1)] {
            let first = Fixture::new(count).await;
            let second = first.sharing_locks(count).await;
            let (service, _) = faulty_service(
                &first,
                Fault::BeforeConfirm(Box::new(move || Box::pin(tokio::time::sleep(confirm)))),
            );
            let all: Vec<usize> = (0..count).collect();
            let mut branches = vec![
                first.branch_files(first.branch, &all).await,
                second.branch_files(second.branch, &all).await,
            ];
            branches[1].named = branches[0].named;
            let place = service.lock_place(places).await.expect("places are free");
            let started = tokio::time::Instant::now();
            let locked = service.lock_files(&place, "alice", branches, None).await;
            assert_eq!(locked.expect("the call locks").len(), 2);
            assert_eq!(
                started.elapsed(),
                rounds * confirm,
                "{count} files, {places} places"
            );
        }
    })
    .await;
}

/// A call announces the locks it took on all of its branches at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_announces_its_branches_at_once() {
    run(|| async {
        let (first, second) = two_repositories().await;
        let mut parts = first.parts(CausalStore::Local(first.store.clone()));
        let notification = Arc::new(StalledNotification::default());
        parts.notification = notification.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let branches = one_each([&first, &second]).await;
        let mut locking = std::pin::pin!(lock(&service, branches));
        let both = async {
            while notification.locks.load(Ordering::Relaxed) < 2 {
                assert!(futures::poll!(&mut locking).is_pending());
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(ANSWER_WAIT, both)
            .await
            .expect("neither announcement waits for the other to end");
        notification.release.cancel();
        assert_eq!(locking.await.expect("the call locks").len(), 2);
    })
    .await;
}

/// The branches of all calls that are announced at once are no more than the places, though each call
/// has one place for all of its branches.
#[tokio::test(flavor = "multi_thread")]
async fn the_branches_announced_at_once_stay_within_the_places() {
    run(|| async {
        let first = Fixture::new(1).await;
        let mut parts = first.parts(CausalStore::Local(first.store.clone()));
        let notification = Arc::new(StalledNotification::default());
        parts.notification = notification.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let each = CALL_PLACES / 2 + 8;
        let mut calls = Vec::new();
        for _ in 0..2 {
            let (_, branches) = below_one_branch(&first, each, 1).await;
            calls.push(branches);
        }
        let locking = calls.into_iter().map(|branches| async {
            let place = lock_place(&service).await;
            service.lock_files(&place, "alice", branches, None).await
        });
        let mut locking = std::pin::pin!(futures::future::join_all(locking));
        let announced = || notification.locks.load(Ordering::Relaxed);
        let all_places = async {
            while announced() < CALL_PLACES {
                assert!(futures::poll!(&mut locking).is_pending());
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(ANSWER_WAIT, all_places)
            .await
            .expect("as many are announced as there are places");
        for _ in 0..64 {
            assert!(futures::poll!(&mut locking).is_pending());
            tokio::task::yield_now().await;
        }
        assert_eq!(announced(), CALL_PLACES);
        notification.release.cancel();
        for locked in locking.await {
            assert_eq!(locked.expect("the call locks").len(), each);
        }
        assert_eq!(announced(), 2 * each);
    })
    .await;
}

/// A call reports its locks to the hook it is given, once for the repository and branch it named the
/// files by, those below a link included, with how many it newly granted, for its user and the caller
/// the hook is of. A call that takes no lock reports nothing. The one branch it names takes one place.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_reports_its_new_locks_to_its_hook() {
    run(|| async {
        let outer = Fixture::new(3).await;
        let linked = outer.sharing_locks(1).await;
        let (dispatcher, mut contexts) = context_recording_dispatcher(&[HookPoint::Lock]);
        let service = outer.service();
        outer.hold_file(outer.branch, "alice", 2, true).await;
        let request = as_user(
            tonic::Request::new(()),
            outer.repository,
            "carol",
            &["write"],
        );
        let hook = LockHook::of_request(&dispatcher, &request);
        drop(dispatcher);
        assert!(hook.is_some());
        let mut branches = vec![
            outer.branch_files(outer.branch, &[0, 1, 2]).await,
            linked.branch_files(linked.branch, &[0]).await,
        ];
        branches[1].named = branches[0].named;
        let place = lock_place(&service).await;
        let again = branches.clone();
        let locked = service.lock_files(&place, "alice", branches, hook.clone());
        locked.await.expect("the call locks");
        let held = service.lock_files(&place, "alice", again.clone(), hook.clone());
        assert_eq!(held.await.expect("alice holds the files"), []);
        let refused = service.lock_files(&place, "bob", again, hook).await;
        assert!(refused.is_err());
        let mut reported = Vec::new();
        let all = async {
            while let Some(context) = contexts.recv().await {
                reported.push(context);
            }
        };
        tokio::time::timeout(ANSWER_WAIT, all)
            .await
            .expect("no call keeps the hook");
        let [context] = &reported[..] else {
            panic!("the hook runs once, not {} times", reported.len());
        };
        assert_eq!(context.repository(), outer.repository);
        assert_eq!(context.branch(), Some(outer.branch));
        assert_eq!(context.user(), Some("alice"));
        assert_eq!(context.get_metadata(METADATA_LOCK_COUNT), Some("3"));
        assert_eq!(context.get_metadata(METADATA_CALLER), Some("carol"));
    })
    .await;
}

/// A call locks files on two branches of one scope that name different files, in the one transaction
/// each branch has.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_locks_different_files_on_two_branches_of_one_scope() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let other = fixture.another_branch("other").await;
        let branches = vec![
            fixture.branch_files(fixture.branch, &[1]).await,
            fixture.branch_files(other, &[0]).await,
        ];
        let locked = lock(&fixture.service(), branches).await;
        assert_eq!(locked.expect("the call locks").len(), 2);
        for (index, branch) in [(0, other), (1, fixture.branch)] {
            let held = fixture.holder(index).await.expect("the file is locked");
            assert_eq!((held.branch, held.confirmed), (branch, true));
        }
    })
    .await;
}

/// A call of more files than a round takes, or on more branches than there are places, locks them all,
/// or none where someone else has the last, or keeps the first reserved until the call's deadline.
#[tokio::test(start_paused = true)]
async fn a_call_past_a_round_or_the_places_locks_all_or_none() {
    run(|| async {
        const FILES: usize = 1_100;
        let fixture = Fixture::new(FILES).await;
        let service = fixture.service();
        let other = fixture.another_branch("other").await;
        let all: Vec<usize> = (0..FILES).collect();
        let files = fixture.branch_files(fixture.branch, &all).await;
        for (index, confirmed) in [(FILES - 1, true), (0, false)] {
            fixture.hold_file(other, "bob", index, confirmed).await;
            let refused = refusal(lock(&service, vec![files.clone()]).await);
            assert_eq!(refused.2, [contended(&fixture, index, other, "bob")]);
            assert_eq!(fixture.held().await.iter().flatten().count(), 1);
            fixture.release_file(index).await;
        }
        let locked = lock(&service, vec![files]).await.expect("the call locks");
        assert_eq!(locked[0].files.len(), FILES);

        let fixture = Fixture::new(CALL_PLACES + 6).await;
        let service = fixture.service();
        let mut branches = Vec::new();
        for index in 0..CALL_PLACES + 6 {
            let branch = fixture.another_branch(&format!("branch-{index}")).await;
            branches.push(fixture.branch_files(branch, &[index]).await);
        }
        let locked = lock(&service, branches).await.expect("the call locks");
        assert_eq!(locked.len(), CALL_PLACES + 6);
    })
    .await;
}

/// A call that names more branches than it has places reserves nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_on_more_branches_than_it_has_places_fails() {
    run(|| async {
        let (first, second) = two_repositories().await;
        let service = first.service();
        let place = lock_place(&service).await;
        let branches = one_each([&first, &second]).await;
        let status = failed(service.lock_files(&place, "alice", branches, None).await);
        assert_eq!(status.code(), Code::Internal);
        assert!(first.is_free().await && second.is_free().await);
    })
    .await;
}

/// A call that holds back as many files as a walk takes walks them as it reserves, no longer than its
/// reservations can still be confirmed.
#[tokio::test(start_paused = true)]
async fn a_call_that_walks_as_it_reserves_ends_in_time() {
    run(|| async {
        let count = WALK_GROUP + 1;
        let fixture = Fixture::new(count).await;
        for index in 0..count {
            fixture.seed_behind(index).await;
        }
        let stalls = Arc::new(AtomicBool::new(false));
        let stalling = stalls.clone();
        let gate = CallGate::new(move |_, _| stalling.load(Ordering::Relaxed));
        let immutable = HookedImmutableStore::wrap_gated(
            fixture.immutable.clone(),
            None,
            Some(gate.clone()),
            |_, _, _| Ok(()),
        );
        let repository = Arc::new(RepositoryContext::new_server_context(
            immutable,
            fixture.mutable.clone(),
            fixture.repository,
            allow_all_repositories(),
        ));
        let all: Vec<usize> = (0..count).collect();
        let files = fixture
            .branch_files_through(repository.clone(), fixture.branch, &all)
            .await;
        for block in 0..files.latest.block_count() {
            let read = files.latest.block(repository.clone(), block).await;
            read.expect("the block reads");
        }
        let stall = Fault::BeforeReserve(Box::new(move || {
            stalls.store(true, Ordering::Relaxed);
            Box::pin(std::future::ready(()))
        }));
        let (service, _) = faulty_service(&fixture, stall);
        let started = tokio::time::Instant::now();
        let status = failed(lock(&service, vec![files]).await);
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert_eq!(started.elapsed(), LAST_CONFIRM, "the walk stalls");
        assert!(fixture.is_free().await);
    })
    .await;
}

/// While as many branches are announced as there are places, a call that has to walk what it holds back
/// as it reserves waits, and reserves no more files.
#[tokio::test(start_paused = true)]
async fn a_walk_as_a_call_reserves_waits_for_the_branches_announced() {
    run(|| async {
        let count = WALK_GROUP + 1;
        let fixture = Fixture::new(count).await;
        for index in 0..count {
            fixture.seed_behind(index).await;
        }
        let store = Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: Fault::slow_reserve(Duration::ZERO),
        });
        let mut parts = fixture.parts(CausalStore::Plugin(store.clone()));
        let notification = Arc::new(StalledNotification::default());
        parts.notification = notification.clone();
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let (_, branches) = below_one_branch(&fixture, CALL_PLACES, 1).await;
        let place = lock_place(&service).await;
        let announcing = service.lock_files(&place, "alice", branches, None);
        let mut announcing = std::pin::pin!(announcing);
        let all_places = async {
            while notification.locks.load(Ordering::Relaxed) < CALL_PLACES {
                assert!(futures::poll!(&mut announcing).is_pending());
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::time::timeout(ANSWER_WAIT, all_places)
            .await
            .expect("as many are announced as there are places");
        let before = store.completed_reservations();
        let all: Vec<usize> = (0..count).collect();
        let files = fixture.branch_files(fixture.branch, &all).await;
        let locking = tokio::time::timeout(3 * DEADLINE, lock(&service, vec![files])).await;
        let status = failed(locking.expect("the call ends"));
        assert_eq!(status.code(), Code::ResourceExhausted);
        assert_eq!(store.completed_reservations() - before, WALK_GROUP);
        notification.release.cancel();
        assert!(announcing.await.is_ok());
    })
    .await;
}

/// A call gives its place back once its reservations can no longer be confirmed, also where a store
/// hasn't answered by then: the original lock service's, or this one's a reservation it applied.
#[tokio::test(start_paused = true)]
async fn a_call_waits_for_no_store_past_its_time() {
    run(|| async {
        let delay = 3 * DEADLINE;
        for stalls_legacy in [true, false] {
            let fixture = Fixture::new(1).await;
            let service = if stalls_legacy {
                let mut parts = fixture.parts(CausalStore::Local(fixture.store.clone()));
                parts.legacy = Some(Arc::new(CountingLockStore {
                    delay,
                    ..Default::default()
                }));
                Fixture::service_with(parts, AcquireLimits::default())
            } else {
                faulty_service(&fixture, Fault::ReserveShedAfter { delay, key: None }).0
            };
            let files = fixture.branch_files(fixture.branch, &[0]).await;
            let started = tokio::time::Instant::now();
            let status = failed(lock(&service, vec![files]).await);
            assert_eq!(status.code(), Code::ResourceExhausted);
            assert_eq!(started.elapsed(), LAST_CONFIRM);
            assert!(fixture.is_free().await);
        }
    })
    .await;
}

/// A call that gave its reservations up to an older one, and runs out of time as it takes them again,
/// leaves none of them, that of a file it was refused before included.
#[tokio::test(start_paused = true)]
async fn a_call_cut_off_as_it_reserves_again_leaves_nothing_reserved() {
    run(|| async {
        const FILES: usize = 1_100;
        let fixture = Fixture::new(FILES).await;
        let other = fixture.another_branch("other").await;
        let legacy = Arc::new(LocalLockStore::default());
        let refused = assemble_resource_for_path(&fixture.files[0].2, other);
        legacy
            .lock_resources("dave", fixture.repository, &[refused])
            .await
            .expect("the legacy lock is taken");
        fixture.hold_file(other, "bob", FILES - 1, false).await;
        let released = Arc::new(AtomicBool::new(false));
        let (again, begun) = (released.clone(), AtomicUsize::new(0));
        let stall = Fault::BeforeReserve(Box::new(move || {
            let stalls = again.load(Ordering::Relaxed)
                && begun.fetch_add(1, Ordering::Relaxed) == FILES - 100;
            let delay = if stalls { 3 * DEADLINE } else { Duration::ZERO };
            Box::pin(tokio::time::sleep(delay))
        }));
        let mut parts = fixture.parts(CausalStore::Plugin(Arc::new(FaultyCausalStore {
            inner: fixture.store.clone(),
            fault: stall,
        })));
        parts.legacy = Some(legacy as Arc<dyn LockStore>);
        let service = Fixture::service_with(parts, AcquireLimits::default());
        let all: Vec<usize> = (0..FILES).collect();
        let files = fixture.branch_files(fixture.branch, &all).await;
        let releasing = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            fixture.release_file(FILES - 1).await;
            released.store(true, Ordering::Relaxed);
        };
        let started = tokio::time::Instant::now();
        let ((), locked) = tokio::join!(biased; releasing, lock(&service, vec![files]));
        assert_eq!(failed(locked).code(), Code::ResourceExhausted);
        assert_eq!(started.elapsed(), LAST_CONFIRM);
        assert!(fixture.is_free().await);
    })
    .await;
}

/// The files of `count` branches of `per_branch` files each, in repositories that share `first`'s
/// store, named by one branch, as files below its links are.
async fn below_one_branch(
    first: &Fixture,
    count: usize,
    per_branch: usize,
) -> (Vec<Fixture>, Vec<BranchFiles>) {
    let all: Vec<usize> = (0..per_branch).collect();
    let mut fixtures = Vec::new();
    let mut branches = Vec::new();
    for _ in 0..count {
        let fixture = first.sharing_locks(per_branch).await;
        let mut files = fixture.branch_files(fixture.branch, &all).await;
        files.named = (first.repository, first.branch);
        fixtures.push(fixture);
        branches.push(files);
    }
    (fixtures, branches)
}

/// A call whose places don't allow it to confirm on all of its branches at once confirms on no other
/// once one has failed, or once the reservations of the next have too little time left.
#[tokio::test(start_paused = true)]
async fn a_call_confirms_on_no_branch_after_one_that_fails_or_takes_too_long() {
    run(|| async {
        let last = DEADLINE + Duration::from_millis(DEADLINE_MARGIN_MS);
        for (fails, takes, code) in [
            (true, Duration::ZERO, Code::Unavailable),
            (false, last, Code::ResourceExhausted),
        ] {
            let first = Fixture::new(1).await;
            let (fixtures, branches) = below_one_branch(&first, 3, IN_FLIGHT / 2 + 1).await;
            let confirms = Arc::new(AtomicUsize::new(0));
            let counted = confirms.clone();
            let counts = Fault::BeforeConfirm(Box::new(move || {
                counted.fetch_add(1, Ordering::Relaxed);
                Box::pin(tokio::time::sleep(takes))
            }));
            let confirming = if fails {
                Fault::ConfirmFailsAfterOne
            } else {
                Fault::ReleaseReports(|_released| {})
            };
            let mut store: Arc<dyn CausalLockStore> = first.store.clone();
            for fault in [confirming, counts] {
                store = Arc::new(FaultyCausalStore {
                    inner: store,
                    fault,
                });
            }
            let parts = first.parts(CausalStore::Plugin(store));
            let service = Fixture::service_with(parts, AcquireLimits::default());
            let place = lock_place(&service).await;
            let outcome = service.lock_files(&place, "alice", branches, None).await;
            assert_eq!(failed(outcome).code(), code);
            assert_eq!(confirms.load(Ordering::Relaxed), 1);
            for fixture in &fixtures {
                assert!(fixture.is_free().await);
            }
        }
    })
    .await;
}

/// The branches of all calls that are checked at once are no more than the places, though each call
/// has one place for all of its branches.
#[tokio::test(start_paused = true)]
async fn the_branches_checked_at_once_stay_within_the_places() {
    run(|| async {
        let first = Fixture::new(1).await;
        let service = first.service();
        let (checking, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut calls = Vec::new();
        for _ in 0..2 {
            let (fixtures, mut branches) = below_one_branch(&first, CALL_PLACES / 2 + 8, 1).await;
            for (fixture, files) in fixtures.iter().zip(&mut branches) {
                let (checking, peak) = (checking.clone(), peak.clone());
                let mutable = HookedStore::wrap(
                    fixture.mutable.clone(),
                    |_, _: Hash, _: KeyType| Ok(()),
                    lore_storage::test_util::answered(move |_, _, call, _, _| {
                        let (checking, peak) = (checking.clone(), peak.clone());
                        async move {
                            if call == StoreCall::Load {
                                let now = checking.fetch_add(1, Ordering::Relaxed) + 1;
                                peak.fetch_max(now, Ordering::Relaxed);
                                tokio::time::sleep(Duration::from_millis(10)).await;
                                checking.fetch_sub(1, Ordering::Relaxed);
                            }
                            Ok(())
                        }
                    }),
                );
                files.repository = Arc::new(RepositoryContext::new_server_context(
                    fixture.immutable.clone(),
                    mutable,
                    fixture.repository,
                    allow_all_repositories(),
                ));
            }
            calls.push(branches);
        }
        let locking = calls.into_iter().map(|branches| async {
            let place = lock_place(&service).await;
            service.lock_files(&place, "alice", branches, None).await
        });
        for locked in futures::future::join_all(locking).await {
            assert_eq!(locked.expect("the call locks").len(), CALL_PLACES / 2 + 8);
        }
        assert_eq!(peak.load(Ordering::Relaxed), CALL_PLACES);
    })
    .await;
}

/// Two calls that each name two branches of one scope, and the same two files the other way round, wait
/// for each other's reservations: neither waits past its deadline, and none leaves a lock behind but of
/// a call that locked.
#[tokio::test(start_paused = true)]
async fn calls_on_two_branches_of_one_scope_that_wait_for_each_other_end() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let other = fixture.another_branch("other").await;
        let (service, _) = faulty_service(&fixture, Fault::slow_reserve(Duration::from_millis(1)));
        let started = tokio::time::Instant::now();
        let calls = [("alice", [0, 1]), ("bob", [1, 0])].map(|(user, files)| {
            let (service, fixture) = (&service, &fixture);
            async move {
                let branches = vec![
                    fixture.branch_files(fixture.branch, &files[..1]).await,
                    fixture.branch_files(other, &files[1..]).await,
                ];
                let place = service.lock_place(2).await.expect("places are free");
                service.lock_files(&place, user, branches, None).await
            }
        });
        let outcomes = futures::future::join_all(calls).await;
        assert!(started.elapsed() <= DEADLINE + Duration::from_secs(1));
        let locked = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
        assert!(locked <= 1, "each file has one lock");
        assert_eq!(fixture.held().await.iter().flatten().count(), 2 * locked);
    })
    .await;
}

/// A call that names one file on two branches of one scope is refused before it reserves anything. On
/// two branches of two scopes, each of which locks the file on its own, it locks it on both. A file
/// named twice on one branch is one file.
#[tokio::test(start_paused = true)]
async fn a_file_named_on_two_branches_of_one_scope_is_refused_at_once() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let (service, store) = faulty_service(&fixture, Fault::slow_reserve(Duration::ZERO));
        let other = fixture.another_branch("other").await;
        let mut branches = vec![
            fixture.branch_files(fixture.branch, &[0, 1]).await,
            fixture.branch_files(other, &[1]).await,
        ];
        let started = tokio::time::Instant::now();
        match lock(&service, branches.clone()).await {
            Err(NotLocked::NamedTwice { repository, file }) => {
                assert_eq!(repository, fixture.repository);
                assert_eq!(file, fixture.files[1].0);
            }
            other => panic!("the call is refused, not {other:?}"),
        }
        assert_eq!(started.elapsed(), Duration::ZERO);
        assert_eq!(store.completed_reservations(), 0);

        branches[1].scope = ScopeId::from(uuid::Uuid::now_v7());
        branches[1].files.extend_from_within(..);
        let locked = lock(&service, branches).await.expect("the call locks");
        let files = [&fixture.files[..], &fixture.files[1..]]
            .map(|files| files.iter().map(|(file, ..)| *file).collect::<Vec<_>>());
        let locked = |branch: BranchId| {
            let on_branch = locked.iter().find(|locked| locked.branch == branch);
            on_branch
                .expect("the call locks on the branch")
                .files
                .clone()
        };
        assert_eq!([locked(fixture.branch), locked(other)], files);
    })
    .await;
}

/// Two calls that name the same two repositories in opposite orders reserve in one order, so neither
/// holds a file of one while it waits for the other's in the other: one takes both locks and the other
/// is refused, without either waiting out its deadline.
#[tokio::test(start_paused = true)]
async fn calls_that_name_the_same_repositories_don_t_wait_for_each_other() {
    run(|| async {
        let (first, second) = two_repositories().await;
        let (service, _) = faulty_service(&first, Fault::slow_reserve(Duration::from_millis(1)));
        let forward = one_each([&first, &second]).await;
        let backward = one_each([&second, &first]).await;
        let started = tokio::time::Instant::now();
        let [one, two] = [("alice", forward), ("bob", backward)].map(|(user, branches)| {
            let service = &service;
            async move {
                let place = service.lock_place(2).await.expect("places are free");
                service.lock_files(&place, user, branches, None).await
            }
        });
        let (one, two) = futures::join!(one, two);
        assert!(one.is_ok() != two.is_ok(), "{one:?} {two:?}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let user = if one.is_ok() { "alice" } else { "bob" };
        for fixture in [&first, &second] {
            let held = fixture.holder(0).await.expect("the file is locked");
            assert_eq!((&*held.owner, held.confirmed), (user, true));
        }
    })
    .await;
}

/// While as many calls lock files as there are places, another waits, holding nothing, until one gives
/// its place back; a call that releases locks and an `Acquire` stream get through meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_past_the_places_waits_and_a_release_gets_through() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        let service = fixture.service();
        let mut places = Vec::new();
        for _ in 0..CALL_PLACES {
            places.push(lock_place(&service).await);
        }
        let files = fixture.branch_files(fixture.branch, &[0]).await;
        let mut waiting = std::pin::pin!(lock(&service, vec![files]));
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(fixture.is_free().await);

        let release = service.release_place().await;
        assert!(release.is_ok());
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 1).await;
        assert_eq!(outcome(&client.result().await), Outcome::Granted);

        places.pop();
        assert!(waiting.await.is_ok());
    })
    .await;
}

/// The calls that lock files have as many reservations in flight as their places allow, and no more,
/// however many calls there are.
#[tokio::test(start_paused = true)]
async fn the_reservations_in_flight_stay_within_the_places() {
    run(|| async {
        let fixture = Fixture::new(6 * 40).await;
        let (service, store) =
            faulty_service(&fixture, Fault::slow_reserve(Duration::from_millis(5)));
        let mut taken = Vec::new();
        for _ in 0..CALL_PLACES - 2 {
            taken.push(lock_place(&service).await);
        }
        let mut calls = tokio::task::JoinSet::new();
        for call in 0..6 {
            let service = service.clone();
            let indices: Vec<usize> = (call * 40..(call + 1) * 40).collect();
            let files = fixture.branch_files(fixture.branch, &indices).await;
            lore_base::lore_spawn!(calls, async move {
                assert!(lock(&service, vec![files]).await.is_ok());
            });
        }
        calls.join_all().await;
        assert_eq!(store.completed_reservations(), fixture.files.len());
        assert_eq!(store.peak_reservations(), 2 * IN_FLIGHT);
    })
    .await;
}

/// A call that names several branches takes a place for each, all at once: it waits while fewer are
/// free, and takes none of those meanwhile. One that names more branches than there are places takes
/// them all.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_takes_a_place_for_each_branch_all_at_once() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let all = service.lock_place(10 * CALL_PLACES).await;
        let all = all.expect("the call gets through");
        let mut next = std::pin::pin!(service.lock_place(3));
        assert!(futures::poll!(&mut next).is_pending());
        drop(all);
        let three = next.await.expect("the places are free");

        let mut rest = Vec::new();
        for _ in 3..CALL_PLACES {
            rest.push(lock_place(&service).await);
        }
        let mut two = std::pin::pin!(service.lock_place(2));
        assert!(futures::poll!(&mut two).is_pending());
        rest.pop();
        assert!(futures::poll!(&mut two).is_pending(), "one place is free");
        rest.pop();
        assert!(two.await.is_ok());
        drop(three);
    })
    .await;
}

/// A call that gets no place in time fails with `RESOURCE_EXHAUSTED` at its deadline, as one does that
/// waits too long for something else once it has its place, and one whose request is cancelled stops
/// waiting.
#[tokio::test(start_paused = true)]
async fn a_call_waits_no_longer_than_to_its_deadline_or_its_cancel() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let service = fixture.service();
        let place = lock_place(&service).await;
        let mut places = Vec::new();
        for _ in 1..CALL_PLACES {
            places.push(lock_place(&service).await);
        }
        let mut releases = Vec::new();
        for _ in 0..CALL_PLACES {
            releases.push(service.release_place().await.expect("a place is free"));
        }
        for releasing in [false, true] {
            let started = tokio::time::Instant::now();
            let refused = if releasing {
                service.release_place().await.err()
            } else {
                service.lock_place(1).await.err()
            };
            let status = refused.expect("the call gets no place");
            assert_eq!(status.code(), Code::ResourceExhausted);
            assert!(started.elapsed() <= DEADLINE + Duration::from_millis(1));
        }
        let waited = place.before_deadline(std::future::pending::<Result<(), Status>>());
        let status = waited.await.expect_err("the deadline is over");
        assert_eq!(status.code(), Code::ResourceExhausted);

        let cancellation = Cancellation::new();
        let mut waiting = std::pin::pin!(cancelled_by(&cancellation, service.lock_place(1)));
        assert!(futures::poll!(&mut waiting).is_pending());
        let started = tokio::time::Instant::now();
        cancellation.cancel();
        let status = waiting.await.err().expect("the call gets no place");
        assert_eq!(status.code(), Code::Cancelled);
        assert_eq!(started.elapsed(), Duration::ZERO);
    })
    .await;
}

/// The samples of a call's acquisition name the original lock service, also in the instruments that
/// name no service for an `Acquire` stream's.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_s_metrics_name_the_service_that_asked() {
    run(|| async {
        let fixture = Fixture::new(2).await;
        fixture.seed_behind(0).await;
        fixture.seed_behind(1).await;
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            NonZeroUsize::new(1).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let mut client = fixture.open_on(&service, fixture.branch).await;
        fixture.entry(&client, 0).await;
        client.confirm().await;
        client.confirmed().await;
        assert!(client.ends().await);
        let files = fixture.branch_files(fixture.branch, &[1]).await;
        assert!(lock(&service, vec![files]).await.is_ok());

        let named = |surface: &str| vec![("lore.lock.v1".to_string(), 1), (surface.to_string(), 1)];
        let unnamed = vec![(String::new(), 1), ("urc.lock".to_string(), 1)];
        for lengths in ["acquire.transaction", "acquire.batch_size"] {
            let counted = recorder.length_count_by(&format!("test.{lengths}"), "surface");
            assert_eq!(counted, named("urc.lock"), "{lengths}");
        }
        assert_eq!(
            recorder.counter_by("test.acquire.outcome", "surface"),
            named("urc.lock")
        );
        assert_eq!(
            recorder.length_count_by("test.acquire.relation", "surface"),
            unnamed
        );
        assert_eq!(
            recorder.counter_by("test.advisory.allowed", "surface"),
            unnamed
        );
    })
    .await;
}

/// The sample of a call's transaction says how it ended: confirmed, its files reserved as asked,
/// refused, or without a place.
#[tokio::test(start_paused = true)]
async fn a_call_s_metrics_say_how_it_ended() {
    run(|| async {
        let fixture = Fixture::new(1).await;
        let recorder = Recorder::new();
        let service = LoreCausalLockService::with_instruments(
            fixture.parts(CausalStore::Local(fixture.store.clone())),
            NonZeroUsize::new(1).unwrap(),
            AcquireLimits::default(),
            &recorder,
        );
        let files = vec![fixture.branch_files(fixture.branch, &[0]).await];
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", files.clone()).await;
        reserved.expect("the call reserves").cancel().await;
        let place = lock_place(&service).await;
        let reserved = service.reserve_files(place, "alice", files.clone()).await;
        let mut reserved = reserved.expect("the call reserves");
        fixture.release_file(0).await;
        reserved.keep().await.expect("the call reserves it again");
        reserved.cancel().await;
        let place = lock_place(&service).await;
        assert!(
            service
                .lock_files(&place, "bob", files.clone(), None)
                .await
                .is_ok()
        );
        let refused = service.reserve_files(place, "alice", files).await;
        assert!(refused.is_err());
        let all = service.lock_place(CALL_PLACES).await;
        assert!(service.lock_place(1).await.is_err());
        drop(all);
        let ended = recorder.length_count_by("test.acquire.transaction", "outcome");
        let ends = [
            ("cancelled", 1),
            ("cap_refused", 1),
            ("confirmed", 1),
            ("reserved", 3),
        ];
        assert_eq!(ended, ends.map(|(end, count)| (end.to_string(), count)));
    })
    .await;
}
