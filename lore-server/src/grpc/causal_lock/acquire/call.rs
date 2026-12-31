// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Acquisitions a call inside the server drives, for files it has resolved, without a client's
//! stream: all of a call's files or none, on every branch it names.
//!
//! A call first takes a place ([`CallPlace`]), before it resolves its files, so that a call that
//! waits holds no tree and no reservation. Its one deadline runs from when it asks for the place.
//! Under it the call either reserves its files and stops, for a caller that writes its locks to
//! another store while no one else can take them in this one
//! ([`LoreCausalLockService::reserve_files`]), or takes their locks here
//! ([`LoreCausalLockService::lock_files`]).
//!
//! A call runs one [`Acquisition`] for each branch, whose transaction has one repository, scope and
//! branch: it reserves on all of them, one after another in one order every call shares, before it
//! confirms any. What it does on its branches besides runs on all of them at once, as far as its
//! places allow the writes.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures::FutureExt;
use futures::StreamExt;
use futures::future::Either;
use lore_base::cancellation::no_cancel;
use lore_base::cancellation::unless_cancelled;
use lore_base::error::Cancelled;
use lore_base::types::Context;
use lore_proto::lore::lock::v1 as lock_v1;
use lore_proto::lore::lock::v1::Outcome;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::IN_FLIGHT;
use lore_revision::lock::causal::LockHolder;
use lore_revision::lock::causal::Reservation;
use lore_revision::lock::causal::TransactionId;
use lore_revision::lock::causal::transaction::Transaction;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::node::NodeID;
use lore_revision::repository::RepositoryContext;
use lore_revision::scope::ScopeId;
use lore_revision::state::State;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tonic::Code;
use tonic::Status;
use tracing::warn;

use super::super::LoreCausalLockService;
use super::super::Shared;
use super::super::metrics::Surface;
use super::super::metrics::TransactionEnd;
use super::Acquisition;
use super::Answers;
use super::Failure;
use super::ROUND;
use super::WALK_GROUP;
use super::read_status;
use super::shut_down;
use crate::grpc::check_request_cancelled;
use crate::grpc::lock_service::LockHook;
use crate::grpc::lock_service::handle_lock_error;
use crate::util::core_hop::outliving_request;

/// The places of the calls that lock files, and as many of those that release or renew locks, so
/// that a release never waits behind a call that waits for another's reservation. Each place of a
/// call that locks has up to [`IN_FLIGHT`] store writes in flight.
pub const CALL_PLACES: usize = 64;

/// How long a call goes on beginning to reserve again the files whose reservation it lost, in
/// milliseconds ([`ReservedFiles::keep`]).
const RESERVE_AGAIN_MS: u64 = 5_000;

/// The places of the calls inside the server that work on locks.
pub(crate) struct CallPlaces {
    /// Those of the calls that lock files.
    locks: Arc<Semaphore>,
    /// Those of the calls that release or renew locks.
    releases: Arc<Semaphore>,
    /// The branches, of all calls that lock files, that are walked as their files are reserved,
    /// checked before their confirm, or announced at once: each can hold a walk's blocks or a
    /// notification's resources, and a call that has one place can have files on several branches.
    steps: Semaphore,
}

impl Default for CallPlaces {
    /// [`CALL_PLACES`] of each.
    fn default() -> Self {
        Self {
            locks: Arc::new(Semaphore::new(CALL_PLACES)),
            releases: Arc::new(Semaphore::new(CALL_PLACES)),
            steps: Semaphore::new(CALL_PLACES),
        }
    }
}

/// The places of a call that locks files, one for each branch it names, which it gives back as this
/// drops, and the deadline of the call.
pub struct CallPlace {
    places: OwnedSemaphorePermit,
    ends_at: Instant,
}

/// The place of a call that releases or renews locks, as [`CallPlace`] is that of one that locks.
pub struct ReleasePlace(CallPlace);

impl ReleasePlace {
    /// See [`CallPlace::before_deadline`].
    pub async fn before_deadline<T>(
        &self,
        wait: impl Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        self.0.before_deadline(wait).await
    }
}

impl CallPlace {
    /// Waits for `places` of `semaphore`, all at once and in the order asked, for a call whose
    /// deadline is `allowed` from now.
    async fn take(
        semaphore: &Arc<Semaphore>,
        places: usize,
        allowed: Duration,
    ) -> Result<Self, Status> {
        let ends_at = Instant::now() + allowed;
        let taken = semaphore
            .clone()
            .acquire_many_owned(places.clamp(1, CALL_PLACES) as u32);
        let places = before(ends_at, async {
            unless_cancelled(taken)
                .await
                .map_err(|_cancelled| Status::cancelled(Cancelled.to_string()))?
                .map_err(|_closed| Status::internal("The places of the lock calls are closed"))
        })
        .await?;
        Ok(Self { places, ends_at })
    }

    /// Awaits `wait`, no longer than to the call's deadline, at which it is dropped and the call
    /// fails with `RESOURCE_EXHAUSTED`: for what the call waits for once it has its place.
    pub async fn before_deadline<T>(
        &self,
        wait: impl Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        before(self.ends_at, wait).await
    }
}

/// `wait`, dropped at `ends_at`, where it fails as [`out_of_time`].
///
/// Not an `async fn`, which would hold `wait` twice.
fn before<T>(
    ends_at: Instant,
    wait: impl Future<Output = Result<T, Status>>,
) -> impl Future<Output = Result<T, Status>> {
    tokio::time::timeout_at(ends_at, wait)
        .map(|ended| ended.unwrap_or_else(|_elapsed| Err(out_of_time())))
}

/// The status of a call its deadline ended for no fault of its files: `RESOURCE_EXHAUSTED`, which a
/// client retries.
fn out_of_time() -> Status {
    Status::resource_exhausted("The server is locking as many files as it can. Try again")
}

/// The files a call locks on one branch, resolved at its latest revision.
#[derive(Clone)]
pub struct BranchFiles {
    /// The repository, through a view whose reads are strict and enter no link.
    pub repository: Arc<RepositoryContext>,
    pub branch: BranchId,
    /// The branch's scope.
    pub scope: ScopeId,
    /// The state of the branch's latest revision.
    pub latest: Arc<State>,
    /// The repository and the branch the call named the files by, which are others than
    /// `repository` and `branch` for files below a link. The call has a place for each that it
    /// names, and the `Lock` hook reports them.
    pub named: (RepositoryId, BranchId),
    /// Each file's id and its node in `latest`, in any order.
    pub files: Vec<(Context, NodeID)>,
}

impl BranchFiles {
    /// The order in which every call reserves on the branches it names, so that no two calls each
    /// hold a file the other waits for, but for two cases, in which they wait until a deadline
    /// refuses one: where both name two branches of one scope, which share their files' locks, and
    /// where one reserves files again that it lost ([`ReservedFiles::keep`]).
    fn order(&self, other: &Self) -> Ordering {
        let key = |files: &Self| (files.repository.id, files.scope, files.branch);
        key(self).cmp(&key(other))
    }
}

/// Why a call took no lock. Unless it is a [`ReservedFiles::keep`] that failed, the call holds no
/// reservation then, but one the store failed to cancel, until it lapses, and no lock, but one the
/// store failed to release, until its lease ends.
#[derive(Debug)]
pub enum NotLocked {
    /// The call names a file on two branches of one scope, which share its lock, so it would wait
    /// on itself.
    NamedTwice {
        /// The repository the file is in.
        repository: RepositoryId,
        file: Context,
    },
    /// Files the user can't lock on a branch: another branch or user holds each, or has reserved it
    /// for longer than the call waits, or the branch doesn't have it, or, for
    /// [`LoreCausalLockService::lock_files`], the original lock service holds a lock on its path in
    /// the scope, the user's own included.
    Refused {
        repository: RepositoryId,
        branch: BranchId,
        /// The result of each such file, with the holder of a file someone else has.
        files: Vec<lock_v1::EntryResult>,
    },
    /// A branch moved on one of the files since the call resolved them. A call that resolves them
    /// again can try again with its place, under the same deadline.
    BranchMoved,
    /// The call failed, or its deadline ended it.
    Failed(Status),
}

impl From<Failure> for NotLocked {
    fn from(failure: Failure) -> Self {
        match failure.end {
            TransactionEnd::BranchMoved => Self::BranchMoved,
            TransactionEnd::TimedOut => Self::Failed(out_of_time()),
            _ => Self::Failed(failure.status),
        }
    }
}

/// The locks a call took on one branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockedFiles {
    pub repository: RepositoryId,
    pub branch: BranchId,
    /// The transaction that took them, which carries when.
    pub transaction: TransactionId,
    /// The files, in ascending order of file id. A file the user held there before isn't one.
    pub files: Vec<Context>,
}

impl LoreCausalLockService {
    /// Places for a call that locks files on `branches` branches: one for each, all at once, and at
    /// most the [`CALL_PLACES`] there are. The call's deadline runs from now, as long as the bounds
    /// of an `Acquire` stream's transaction allow it to reserve, 20 seconds by default. Fails with
    /// `RESOURCE_EXHAUSTED` where the call gets no place by then, and with `CANCELLED` once its
    /// request is cancelled.
    pub async fn lock_place(&self, branches: usize) -> Result<CallPlace, Status> {
        let Shared {
            calls,
            limits,
            metrics,
            ..
        } = &*self.shared;
        let place = CallPlace::take(&calls.locks, branches, limits.bounds.deadline).await;
        if place
            .as_ref()
            .is_err_and(|status| status.code() == Code::ResourceExhausted)
        {
            metrics.refused(Surface::Original, TransactionEnd::NoPlace, 0);
        }
        place
    }

    /// A place for a call that releases or renews locks, as [`Self::lock_place`] gives one to a
    /// call that locks: calls of either kind never wait for a place of the other's.
    pub async fn release_place(&self) -> Result<ReleasePlace, Status> {
        let Shared { calls, limits, .. } = &*self.shared;
        let place = CallPlace::take(&calls.releases, 1, limits.bounds.deadline).await;
        place.map(ReleasePlace)
    }

    /// Reserves every file of `branches` for `user`, and stops there: until the call cancels them
    /// ([`ReservedFiles::cancel`]) or they lapse, no other branch and no other user takes their
    /// locks in the causal store. Any file can be reserved, a mergeable one too, whatever its chain
    /// latest, and none is looked up in the original lock service's store. A file `user` holds a
    /// lock on for its branch counts as already held, and one another user or branch holds refuses
    /// the call, whatever the caller may do with it. `branches` names each branch once.
    ///
    /// The caller has checked what an `Acquire` stream's `Open` does: that its request may push to
    /// each branch, that none is archived, and that the files are no more than a request may name,
    /// as the call keeps an entry and a result of each.
    ///
    /// An `Acquire` stream that waits for one of the reservations has looked the file up in the
    /// original lock service's store by then, and doesn't again: where the call has written a lock
    /// there meanwhile, the stream takes the file all the same once the reservation ends.
    ///
    /// Per file one read of its node, from blocks `latest` keeps, and one store write; a call that
    /// is refused writes once more for each file it had reserved.
    pub async fn reserve_files(
        &self,
        place: CallPlace,
        user: &str,
        branches: Vec<BranchFiles>,
    ) -> Result<ReservedFiles, NotLocked> {
        let call = Call {
            reserves_only: true,
            ..Call::new(&self.shared, user)
        };
        let mut call = call.reserve(&place, branches).await?;
        call.end_as_reserved();
        Ok(ReservedFiles {
            call,
            _place: place,
        })
    }

    /// Takes the lock of every file of `branches` for `user`, or none of them. Reports them to
    /// `hook`, once for each repository and branch the call named them by, with how many it newly
    /// granted, and announces them with `resource_locked`.
    ///
    /// Reserves them as [`Self::reserve_files`] does, with the same left to its caller, except that
    /// a lock the original lock service holds on a file's path in its scope refuses the call too,
    /// and runs the caught-up check, which refuses nothing. Then confirms them, each only while it
    /// has [`CONFIRM_MARGIN_MS`](lore_revision::lock::causal::transaction::CONFIRM_MARGIN_MS) left.
    /// Where one can't be confirmed, it releases those it took and fails, with `RESOURCE_EXHAUSTED`
    /// where a reservation ran out or was released. Answers the locks it took, in the order it
    /// reserved on their branches. It has to be awaited to its end, also once the request is
    /// cancelled, which it stops for by itself: dropped as it confirms, it leaves the locks
    /// confirmed by then until their leases end.
    ///
    /// Costs two store writes a file, and where the original store may hold a lock of the repository,
    /// a path and a query of that store a file.
    pub async fn lock_files(
        &self,
        place: &CallPlace,
        user: &str,
        branches: Vec<BranchFiles>,
        hook: Option<LockHook>,
    ) -> Result<Vec<LockedFiles>, NotLocked> {
        Call::new(&self.shared, user)
            .reserve(place, branches)
            .await?
            .confirm(hook)
            .await
    }
}

/// The files a call has reserved, with its place. The call ends with [`Self::cancel`], whatever
/// comes of it: dropped without it, the reservations stay until they lapse.
#[must_use = "the files stay reserved until `cancel`"]
pub struct ReservedFiles {
    call: Call,
    _place: CallPlace,
}

impl ReservedFiles {
    /// The files the user held a lock on already, which the call hasn't reserved, each with its
    /// repository and branch.
    pub fn already_held(&self) -> Vec<(RepositoryId, BranchId, Context)> {
        let mut held = Vec::new();
        for Share { acquisition, .. } in &self.call.shares {
            let results = acquisition.results();
            held.extend(results.filter(|result| result.already_held).map(|result| {
                (
                    acquisition.transaction.repository,
                    acquisition.branch,
                    Context::from(&result.file_id[..]),
                )
            }));
        }
        held
    }

    /// Makes sure that the call has each file reserved but those of [`Self::already_held`], once it
    /// has written what the reservations guard: reads them back, strongly consistent and all at
    /// once, and reserves again those that ran out or were released, under another transaction for
    /// each branch. It begins those for [`RESERVE_AGAIN_MS`], as the call's deadline is over by the
    /// time a reservation runs out, and drops and cancels one the store hasn't answered once it could
    /// no longer be confirmed ([`Transaction::confirms_until`]), 5 seconds later. Fails where it
    /// can't, as [`NotLocked`] says: someone else can hold the file then, so the call takes back what
    /// it wrote. It gives up the files of a branch it was taking again as it failed, which another
    /// call of this tries again; the others stay reserved until it cancels them. Runs to its end
    /// whatever the request's cancellation, as it follows a write.
    ///
    /// One read a file, and one store write for each that is reserved again.
    pub async fn keep(&mut self) -> Result<(), NotLocked> {
        self.call.keep().await
    }

    /// Cancels every reservation the call holds, and gives its place back: one store write a file.
    /// A reservation it can't cancel is logged, and lapses.
    pub async fn cancel(self) {
        self.call.cancel().await;
    }
}

/// A call's acquisition on one branch, with how it ends unless it confirms.
struct Share {
    acquisition: Acquisition,
    /// See [`BranchFiles::named`].
    named: (RepositoryId, BranchId),
    end: TransactionEnd,
}

/// A call while it has its files reserved.
struct Call {
    shared: Arc<Shared>,
    user: Arc<str>,
    /// How many places the call has.
    places: usize,
    /// Whether the call stops at its reservations ([`Acquisition::reserves_only`]).
    reserves_only: bool,
    /// One for each branch, in the order reserved, then one for each branch the call reserved files
    /// of again.
    shares: Vec<Share>,
    /// Files whose reservation the call lost and hasn't taken again.
    lost: Vec<BranchFiles>,
}

impl Call {
    /// A call for `user` that locks its files, and has reserved none.
    fn new(shared: &Arc<Shared>, user: &str) -> Self {
        Self {
            shared: shared.clone(),
            user: user.into(),
            places: 1,
            reserves_only: false,
            shares: Vec::new(),
            lost: Vec::new(),
        }
    }

    /// Reserves the files of `branches`, branch after branch in [`BranchFiles::order`], or none of
    /// them. Fails with `INTERNAL` where `place` holds fewer places than the call names branches
    /// ([`BranchFiles::named`]).
    async fn reserve(
        mut self,
        place: &CallPlace,
        mut branches: Vec<BranchFiles>,
    ) -> Result<Self, NotLocked> {
        for BranchFiles { files, .. } in &mut branches {
            files.sort_unstable();
            files.dedup_by_key(|(file, _)| *file);
        }
        let named: BTreeSet<_> = branches.iter().map(|files| files.named).collect();
        self.places = place.places.num_permits();
        if self.places < named.len().min(CALL_PLACES) {
            let status = Status::internal("A call takes a place for each branch it names");
            return Err(NotLocked::Failed(status));
        }
        branches.sort_unstable_by(BranchFiles::order);
        refuse_named_twice(&branches)?;
        self.shares.reserve_exact(branches.len());
        for files in &branches {
            if let Err(refused) = self.share(files, place.ends_at).await {
                self.cancel().await;
                return Err(refused);
            }
        }
        Ok(self)
    }

    /// Reserves `files`, in ascending order of file id, in a transaction of their own, which ends
    /// at `ends_at`, and keeps its share whatever comes of it.
    async fn share(&mut self, files: &BranchFiles, ends_at: Instant) -> Result<(), NotLocked> {
        let transaction = Transaction::new(
            TransactionId::now(),
            files.branch,
            self.user.clone(),
            files.repository.id,
            files.scope,
            self.shared.limits.bounds.clone(),
        )
        .ending_at(ends_at);
        self.shares.push(Share {
            acquisition: Acquisition {
                surface: Surface::Original,
                names_owner: true,
                reserves_only: self.reserves_only,
                ..Acquisition::new(
                    self.shared.clone(),
                    files.repository.clone(),
                    files.latest.clone(),
                    transaction,
                    Answers::Call(Vec::new()),
                )
            },
            named: files.named,
            end: TransactionEnd::Cancelled,
        });
        let at = self.shares.len() - 1;
        let share = &mut self.shares[at];
        let reserved = share.acquisition.reserve_files(&files.files).await;
        share.refuse_unless_granted(reserved)
    }

    /// See [`ReservedFiles::keep`].
    async fn keep(&mut self) -> Result<(), NotLocked> {
        let mut keys = Vec::new();
        let mut reserved = Vec::with_capacity(self.shares.len());
        for Share { acquisition, .. } in &self.shares {
            let entries: Vec<usize> = acquisition.taking().collect();
            keys.extend(entries.iter().map(|index| acquisition.entries[*index].key));
            reserved.push(entries);
        }
        let _kept = no_cancel();
        let holders = if keys.is_empty() {
            Vec::new()
        } else {
            let holders = self.shared.causal.holders(&keys).await;
            holders.map_err(|error| NotLocked::Failed(handle_lock_error(&error)))?
        };
        let mut holders = holders.into_iter();
        for (share, entries) in self.shares.iter_mut().zip(reserved) {
            let held = holders.by_ref().take(entries.len());
            let acquisition = &mut share.acquisition;
            let files = acquisition.forget_lost(entries.into_iter().zip(held));
            if !files.is_empty() {
                self.lost.push(BranchFiles {
                    repository: acquisition.repository.clone(),
                    branch: acquisition.branch,
                    scope: acquisition.transaction.scope,
                    latest: acquisition.pinned.clone(),
                    named: share.named,
                    files,
                });
            }
        }
        self.lost.sort_by(|a, b| b.order(a));
        let ends_at = Instant::now() + Duration::from_millis(RESERVE_AGAIN_MS);
        while let Some(files) = self.lost.pop() {
            self.reserve_again(files, ends_at).await?;
        }
        self.end_as_reserved();
        Ok(())
    }

    /// [`Self::share`] of files the call lost. Where it fails, the call gives up those it reserved,
    /// and all of them are lost still.
    async fn reserve_again(
        &mut self,
        files: BranchFiles,
        ends_at: Instant,
    ) -> Result<(), NotLocked> {
        let reserved = self.share(&files, ends_at).await;
        if reserved.is_err()
            && let Some(mut share) = self.shares.pop()
        {
            share.cancel().await;
            self.lost.push(files);
        }
        reserved
    }

    /// Has each acquisition recorded as one that ended with its files reserved, as asked.
    fn end_as_reserved(&mut self) {
        for share in &mut self.shares {
            share.end = TransactionEnd::Reserved;
        }
    }

    /// Confirms every reservation, once nothing on any branch refuses the call, and reports the
    /// locks taken to `hook` and announces them. Where one can't be confirmed, it confirms no
    /// other, and no lock the call took stays.
    async fn confirm(mut self, hook: Option<LockHook>) -> Result<Vec<LockedFiles>, NotLocked> {
        if let Err(refused) = self.check_shares().await {
            self.cancel().await;
            return Err(refused);
        }
        match self.confirm_shares().await {
            Ok(taken) => {
                if let Some(hook) = hook {
                    self.report(&hook, &taken);
                }
                Ok(self.announce(taken).await)
            }
            Err(refused) => {
                self.take_back().await;
                Err(refused)
            }
        }
    }

    /// Fails where something on a branch refuses the call ([`Acquisition::check_before_confirm`]).
    /// Where the call's time runs out as it compares a branch's trees, the comparison, which only
    /// reads, goes on until its next change after the call has ended.
    async fn check_shares(&mut self) -> Result<(), NotLocked> {
        let shared = &self.shared;
        let checks = self.shares.iter_mut().map(|share| async {
            let until = share.acquisition.transaction.confirms_until();
            let checking = async {
                let _step = shared.calls.steps.acquire().await;
                share.acquisition.check_before_confirm().await
            };
            let checked = in_time(until, checking).await;
            share.refuse_unless_granted(checked)
        });
        let checked = at_once(CALL_PLACES, checks.collect()).await;
        checked.into_iter().collect()
    }

    /// Confirms the reservations of each share, and answers the entries it took of each. Once those
    /// of one share can't be confirmed, it begins with no other.
    async fn confirm_shares(&mut self) -> Result<Vec<Vec<usize>>, NotLocked> {
        let writing = self.writing_at_once();
        let failed = AtomicBool::new(false);
        let confirms = self.shares.iter_mut().map(|share| async {
            if failed.load(atomic::Ordering::Relaxed) {
                return Err(NotLocked::Failed(out_of_time()));
            }
            let confirmed = share.acquisition.confirm_files().await;
            confirmed.map_err(|failure| {
                failed.store(true, atomic::Ordering::Relaxed);
                share.end = failure.end;
                failure.into()
            })
        });
        let confirmed = at_once(writing, confirms.collect()).await;
        confirmed.into_iter().collect()
    }

    /// Reports the entries `taken` of each share to `hook`, once for each repository and branch the
    /// call named their files by.
    fn report(&self, hook: &LockHook, taken: &[Vec<usize>]) {
        let mut granted: BTreeMap<(RepositoryId, BranchId), usize> = BTreeMap::new();
        for (Share { named, .. }, taken) in self.shares.iter().zip(taken) {
            *granted.entry(*named).or_default() += taken.len();
        }
        for ((repository, branch), count) in granted {
            hook.granted_on(repository, branch, &self.user, count);
        }
    }

    /// Announces the entries `taken` of each share, and records each acquisition as confirmed.
    /// Answers the locks of each share that took some.
    async fn announce(&mut self, taken: Vec<Vec<usize>>) -> Vec<LockedFiles> {
        let shared = &self.shared;
        let mut locked = Vec::with_capacity(taken.len());
        let mut announced = Vec::with_capacity(taken.len());
        for (Share { acquisition, .. }, taken) in self.shares.iter_mut().zip(taken) {
            acquisition.record_end(TransactionEnd::Confirmed);
            if taken.is_empty() {
                continue;
            }
            let files = taken.iter();
            locked.push(LockedFiles {
                repository: acquisition.transaction.repository,
                branch: acquisition.branch,
                transaction: acquisition.transaction.id,
                files: files
                    .map(|index| acquisition.entries[*index].file)
                    .collect(),
            });
            announced.push(outliving_request(async {
                let _step = shared.calls.steps.acquire().await;
                acquisition.notify(taken).await;
            }));
        }
        at_once(CALL_PLACES, announced).await;
        locked
    }

    /// Cancels every reservation the call holds, and records how each of its acquisitions ended.
    async fn cancel(mut self) {
        let writing = self.writing_at_once();
        at_once(writing, self.shares.iter_mut().map(Share::cancel).collect()).await;
    }

    /// On how many branches the call writes at once, so that it has no more writes in flight than
    /// its places allow, [`IN_FLIGHT`] each: on all of them where they have no more files together,
    /// and otherwise on as many as it has places.
    fn writing_at_once(&self) -> usize {
        let files = self
            .shares
            .iter()
            .map(|share| share.acquisition.entries.len());
        if files.sum::<usize>() <= self.places * IN_FLIGHT {
            CALL_PLACES
        } else {
            self.places
        }
    }

    /// [`Self::cancel`] for a call that may have confirmed some of its reservations, whose locks it
    /// releases.
    async fn take_back(mut self) {
        let writing = self.writing_at_once();
        let releases = self
            .shares
            .iter_mut()
            .map(|share| share.acquisition.release_taken());
        at_once(writing, releases.collect()).await;
        self.cancel().await;
    }
}

/// What each of `steps`, one for each branch of a call, answers, in their order, with at most
/// `most` of them under way at once.
async fn at_once<T>(most: usize, steps: Vec<impl Future<Output = T>>) -> Vec<T> {
    futures::stream::iter(steps).buffered(most).collect().await
}

impl Share {
    /// Cancels every reservation the acquisition holds, and records how it ended.
    async fn cancel(&mut self) {
        self.acquisition.cancel_remaining().await;
        self.acquisition.record_end(self.end);
    }

    /// Why the call takes no lock, where `outcome` failed or a file of the share isn't granted, and
    /// records how the share ends then. A file no one else has, whose reservation the share only
    /// gave up with that of a file it waited for, isn't named.
    fn refuse_unless_granted(&mut self, outcome: Result<(), Failure>) -> Result<(), NotLocked> {
        if let Err(failure) = outcome {
            self.end = failure.end;
            return Err(failure.into());
        }
        let acquisition = &self.acquisition;
        let mut refused: Vec<lock_v1::EntryResult> = acquisition
            .results()
            .filter(|result| result.outcome() != Outcome::Granted)
            .cloned()
            .collect();
        if refused.is_empty() {
            return Ok(());
        }
        let someone_else_s = |result: &lock_v1::EntryResult| {
            result.outcome() != Outcome::Contention || !result.holder.is_empty()
        };
        if refused.iter().any(someone_else_s) {
            refused.retain(someone_else_s);
        }
        Err(NotLocked::Refused {
            repository: acquisition.transaction.repository,
            branch: acquisition.branch,
            files: refused,
        })
    }
}

/// The failure of a call whose reservations have lapsed, may before the store answers a confirm, or
/// are another's.
fn lapsed() -> Failure {
    Failure {
        end: TransactionEnd::TimedOut,
        status: out_of_time(),
    }
}

/// `step`, dropped at `until`, when the reservations of the call can no longer be confirmed, where
/// it fails as [`lapsed`].
///
/// Not an `async fn`, which would hold `step` twice.
fn in_time(
    until: Option<Instant>,
    step: impl Future<Output = Result<(), Failure>>,
) -> impl Future<Output = Result<(), Failure>> {
    match until {
        Some(until) => Either::Left(
            tokio::time::timeout_at(until, step)
                .map(|ended| ended.unwrap_or_else(|_elapsed| Err(lapsed()))),
        ),
        None => Either::Right(step),
    }
}

/// Refuses a call that names a file on two of `branches`, in [`BranchFiles::order`], that are of
/// one scope of one repository. Lists files only where two are.
fn refuse_named_twice(branches: &[BranchFiles]) -> Result<(), NotLocked> {
    let scopes = branches.chunk_by(|a, b| (a.repository.id, a.scope) == (b.repository.id, b.scope));
    for sharing in scopes.filter(|branches| branches.len() > 1) {
        let files = sharing.iter().flat_map(|named| &named.files);
        let mut named: Vec<Context> = files.map(|(file, _)| *file).collect();
        named.sort_unstable();
        if let Some(twice) = named.windows(2).find(|pair| pair[0] == pair[1]) {
            return Err(NotLocked::NamedTwice {
                repository: sharing[0].repository.id,
                file: twice[0],
            });
        }
    }
    Ok(())
}

impl Acquisition {
    /// Takes `files`, in ascending order of file id, as its entries, a round at a time, and
    /// reserves them, until it has them all or gives up. Reads the pinned revision's tree where it
    /// isn't in memory, whose size decides which nodes the revision has.
    async fn reserve_files(&mut self, files: &[(Context, NodeID)]) -> Result<(), Failure> {
        let tree = async {
            let tree = self.pinned.tree(self.repository.clone()).await;
            Ok(tree.map(drop).map_err(|error| read_status(&error))?)
        };
        in_time(self.transaction.confirms_until(), tree).await?;
        self.entries.reserve_exact(files.len());
        for round in files.chunks(ROUND) {
            self.taken += round.len() as u32;
            self.taking.extend_from_slice(round);
            let until = self.transaction.confirms_until();
            in_time(until, self.resolve_taken()).await?;
            in_time(until, self.reserve()).await?;
            if self.gave_up {
                break;
            }
            if self.walking.len() >= WALK_GROUP {
                let shared = self.shared.clone();
                let walk = async {
                    let _step = shared.calls.steps.acquire().await;
                    self.flush_walk().await
                };
                in_time(until, walk).await?;
            }
        }
        Ok(())
    }

    /// The last result of each file the call wasn't newly granted, in ascending order of file id.
    fn results(&self) -> impl Iterator<Item = &lock_v1::EntryResult> {
        let results = match &self.answers {
            Answers::Call(results) => Some(results.iter()),
            Answers::Client(_) | Answers::Ended => None,
        };
        results.into_iter().flatten()
    }

    /// Of the reserved entries `held` lists by index, each with the lock its key has now, gives up
    /// those the transaction doesn't hold, and answers their files.
    fn forget_lost(
        &mut self,
        held: impl Iterator<Item = (usize, Option<LockHolder>)>,
    ) -> Vec<(Context, NodeID)> {
        let mut files = Vec::new();
        for (index, holder) in held {
            if holder.is_some_and(|holder| holder.transaction == self.transaction.id) {
                continue;
            }
            let entry = &self.entries[index];
            files.push((entry.file, entry.node_id));
            self.decided.set(index);
            self.open_count -= 1;
        }
        self.report_open();
        files
    }

    /// Walks what is held back, and fails where a reserved file changed on the branch, the request
    /// is cancelled or the server shuts down. An `Acquire` stream's confirm begins with the same
    /// steps in a body of its own, whose future would grow by awaiting them through this.
    async fn check_before_confirm(&mut self) -> Result<(), Failure> {
        self.flush_walk().await?;
        self.refuse_branch_moved().await?;
        check_request_cancelled()?;
        if self.shared.shutdown.is_cancelled() {
            return Err(shut_down());
        }
        Ok(())
    }

    /// Confirms every reservation, and answers their entries. Fails as timed out where they may
    /// lapse before the store answers, or one has, or is another's. The entries it may have
    /// confirmed all the same are those [`Self::release_taken`] releases.
    async fn confirm_files(&mut self) -> Result<Vec<usize>, Failure> {
        if self
            .transaction
            .confirms_until()
            .is_some_and(|until| Instant::now() > until)
        {
            return Err(lapsed());
        }
        let (indices, not_confirmed) = self.confirm_reserved().await?;
        if not_confirmed.is_empty() {
            return Ok(indices);
        }
        for index in indices {
            if not_confirmed
                .binary_search(&self.entries[index].key)
                .is_ok()
            {
                self.decided.set(index);
            }
        }
        Err(lapsed())
    }

    /// Releases the lock of each entry the transaction confirmed or may have, and of each it still
    /// has reserved, where it is still the transaction's, to the end whatever the request's
    /// cancellation. Where it can't, that is logged, its reservations are left to
    /// [`Self::cancel_remaining`], and a lock it confirmed stays until its lease ends or its user
    /// releases it.
    async fn release_taken(&mut self) {
        let mut indices: Vec<usize> = self.taking().collect();
        indices.append(&mut self.partly_confirmed);
        if indices.is_empty() {
            return;
        }
        let entries = indices.iter().map(|index| &self.entries[*index]);
        let keys: Vec<FileKey> = entries
            .map(|&Reservation { key, file, .. }| FileKey { key, file })
            .collect();
        let _rollback = no_cancel();
        let Shared { causal, .. } = &*self.shared;
        match causal.release_taken(self.transaction.id, &keys).await {
            Ok(()) => self.mark_decided(&indices),
            Err(error) => warn!(
                ?error,
                "Failed to release the locks of a call that couldn't take all of its files"
            ),
        }
    }
}
