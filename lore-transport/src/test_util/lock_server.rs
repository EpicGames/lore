// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! A lock server that serves the causal lock service, `lore.lock.v1`, and the original one,
//! `urc.lock`, as the test scripts them, and a lock client over it on a loopback listener.

use std::collections::HashMap;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;

use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use lore_base::types::RepositoryId;
use lore_proto::lock as legacy;
use lore_proto::lock::lock_service_server::LockService as LegacyLockService;
use lore_proto::lock::lock_service_server::LockServiceServer as LegacyLockServiceServer;
use lore_proto::lore::lock::v1;
use lore_proto::lore::lock::v1::acquire_request;
use lore_proto::lore::lock::v1::acquire_response;
use lore_proto::lore::lock::v1::causal_lock_service_server::CausalLockService;
use lore_proto::lore::lock::v1::causal_lock_service_server::CausalLockServiceServer;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;
use tonic::transport::server::TcpIncoming;

use crate::auth::AuthEndpoint;
use crate::connection::SuppliedCredentials;
use crate::grpc::REPOSITORY_ID_KEY;
use crate::traits::Lock;

/// How the server answers the `Confirm` of an acquisition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmReply {
    /// It holds every granted entry and answers `Confirmed`.
    Answer,
    /// It holds every granted entry, then fails the stream with `UNAVAILABLE` before `Confirmed`.
    DropAfterHolding,
    /// It holds every granted entry and sends its `NotTaken` batches, then fails the stream with
    /// `UNAVAILABLE` before `Confirmed`.
    DropAfterNotTaken,
    /// It fails the stream with `UNAVAILABLE` and holds nothing.
    DropWithoutHolding,
    /// It fails the stream as one whose lock store is unavailable and holds nothing.
    Outage,
    /// It fails the stream with `INTERNAL` and holds nothing.
    Fail,
    /// It fails the stream with `FAILED_PRECONDITION` and `ERROR_REASON_BRANCH_MOVED`, and holds
    /// nothing.
    BranchMoved,
}

/// What one `Acquire` stream received.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Acquisition {
    /// The repository the request metadata named.
    pub repository: RepositoryId,
    /// The `Open`.
    pub open: v1::Open,
    /// The entries, in the order they arrived.
    pub entries: Vec<v1::Entry>,
    /// Whether `EndOfEntries` arrived.
    pub ended_entries: bool,
    /// Whether `Confirm` arrived.
    pub confirmed: bool,
    /// Whether the client closed its half without `Confirm`.
    pub closed: bool,
}

/// The scope the server names in its answer to a `ForceRelease` of an owner's locks: it keeps no
/// scope for a lock it holds.
const OWNER_SCOPE: [u8; 16] = [0x5c; 16];

/// A held lock: its repository and file, and the branch holding it.
type Held = HashMap<(RepositoryId, Bytes), Bytes>;

/// A lock server whose causal service answers each entry with the outcome the test sets for its
/// file, or for every other file, `GRANTED` by default, and a confirm as the test sets for the
/// repository, by default with `Confirmed`, after which it holds every granted entry for the
/// acquisition's branch but those answered `already_held` and those the test lapses or leaves
/// unmoved, which its `NotTaken` batches name, 1,024 ids a batch unless told otherwise, before
/// `Confirmed` counts them. `Status`, `Release`, `ForceRelease` and `Query` answer from what it
/// holds, `ForceRelease` in one message for each file it releases: of a request naming files, each
/// held on the request's branch and for its owner where it names them, and of one naming an owner
/// and no files, every lock of the repository. `Query` lists the locks of the branch and the owner
/// a request names. It records each acquisition, release, status and forced release request. Told
/// to, it withholds the results of entries, refuses an acquisition past a cap on its entries as
/// Lore Server does, fails an acquisition at its open or once it has answered some of its entries,
/// answers an acquisition's results last first, fails `Status`, cuts a `ForceRelease` short and
/// then holds a lock it released for another branch and user, and moves a lock to another branch
/// and user as a `Release` stream opens or a `ForceRelease` arrives. Every call comes from the user
/// it serves as, for whom it holds every lock but those the test holds for another user; its
/// `Release` releases only that user's, and it refuses `ForceRelease` when told to, as for a caller
/// with neither `Owner` nor `Admin`. Its original service holds the lock on each path it is asked
/// to lock, answering those it didn't hold, and gives up each it is asked to unlock, answering
/// those it held, or `NOT_FOUND` where it held none. It refuses a lock request with the status the
/// test sets once it has answered the number the test lets through, or when the request names the
/// path the test sets, fails every unlock request, each that names the path the test sets, or the
/// next one, and loses the answer of the next one that releases a lock. It counts its requests. Its
/// `Status` reads one scope a stream, and its `Release` and `Renew` one branch, as [`stream_key`]
/// reads them. Its `Renew` renews that user's locks until [`RENEWED_UNTIL`], first dropping the
/// lock the test names and leaving out the file it sets, or fails for the repository the test sets.
/// Its `Release` answers each request's entries last first. It cuts a `Release` short, leaves a
/// `Release` or `ForceRelease` open after its first answer, and replaces a result at a confirm when
/// told to, it records each `Query` request, and it fails every request of both services with the
/// status the test sets.
#[derive(Default)]
pub struct ScriptedLockServer {
    outcomes: Mutex<HashMap<Bytes, v1::EntryResult>>,
    other_outcome: Mutex<v1::EntryResult>,
    outcomes_from: Mutex<Vec<(usize, Bytes, v1::EntryResult)>>,
    confirms: Mutex<HashMap<RepositoryId, ConfirmReply>>,
    acquisitions: Mutex<Vec<Acquisition>>,
    held: Mutex<Held>,
    releases: Mutex<Vec<(RepositoryId, v1::ReleaseRequest)>>,
    statuses: Mutex<Vec<(RepositoryId, v1::StatusRequest)>>,
    legacy_locks_refused_past: Mutex<Option<(usize, Status)>>,
    legacy_locks_refused_of: Mutex<Vec<(String, Status)>>,
    serving_scope: Mutex<Option<Bytes>>,
    legacy_held: Mutex<HashSet<String>>,
    legacy_owners: Mutex<Vec<String>>,
    legacy_unlocks_failing: Mutex<Option<(Option<String>, Status)>>,
    legacy_unlock_answer_lost: Mutex<Option<Status>>,
    legacy_unlock_failing_once: Mutex<Option<Status>>,
    legacy_locks: Mutex<usize>,
    legacy_unlocks: Mutex<usize>,
    withholding: std::sync::atomic::AtomicBool,
    caps: Mutex<Vec<(usize, u32)>>,
    failures: Mutex<HashMap<usize, Status>>,
    failures_after: Mutex<HashMap<usize, (usize, Status)>>,
    lapsed: Mutex<Vec<Bytes>>,
    unconfirmed: Mutex<Vec<Bytes>>,
    unmoved: Mutex<Vec<Bytes>>,
    failing_status: std::sync::atomic::AtomicBool,
    failing: Mutex<Option<Status>>,
    failed: std::sync::atomic::AtomicUsize,
    cutting_force_release: Mutex<Option<Status>>,
    cutting_release: Mutex<Option<Status>>,
    on_cut: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    stalling: std::sync::atomic::AtomicBool,
    last_first_from: Mutex<Option<usize>>,
    replaced_at_confirm: Mutex<HashMap<Bytes, v1::EntryResult>>,
    queries: Mutex<Vec<v1::QueryRequest>>,
    force_releases: Mutex<Vec<v1::ForceReleaseRequest>>,
    replacing_after_cut: Mutex<Option<(Bytes, Bytes, String)>>,
    caller: Mutex<String>,
    not_taken_batch: Mutex<Option<usize>>,
    miscounting: std::sync::atomic::AtomicBool,
    others: Mutex<HashMap<(RepositoryId, Bytes), String>>,
    refusing_force_release: std::sync::atomic::AtomicBool,
    handing_over: Mutex<Option<(Bytes, Bytes, String)>>,
    throttling: std::sync::atomic::AtomicBool,
    renewals: Mutex<Vec<v1::RenewRequest>>,
    failing_renewals_of: Mutex<Option<(RepositoryId, Status)>>,
    gone_at_renewal: Mutex<Option<(RepositoryId, Bytes)>>,
    unanswered_renewal: Mutex<Option<Bytes>>,
    lacking_branch: Mutex<Option<Bytes>>,
    handing_over_at_force: Mutex<Option<(usize, Bytes, Bytes, String)>>,
    legacy_holders: Mutex<HashMap<String, String>>,
    legacy_statuses: Mutex<usize>,
    legacy_statuses_failing: Mutex<Option<(String, Status)>>,
    statuses_gathering: Mutex<Option<Arc<tokio::sync::Barrier>>>,
}

/// When a lock a [`ScriptedLockServer`] renews expires, in Unix milliseconds.
pub const RENEWED_UNTIL: u64 = 1_800_000_000_000;

/// When each lock a `Query` or a `Status` answers expires.
pub const HELD_UNTIL: u64 = RENEWED_UNTIL - 1_000;

/// The user a call comes from, in place of the one the server serves as.
#[derive(Clone, Copy)]
struct CallFrom(&'static str);

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The repository the metadata of `request` names, zero where it names none.
fn repository_of<T>(request: &Request<T>) -> RepositoryId {
    request
        .metadata()
        .get_bin(REPOSITORY_ID_KEY)
        .and_then(|value| value.to_bytes().ok())
        .map_or_default(|bytes| RepositoryId::from(bytes.as_ref()))
}

impl ScriptedLockServer {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Answers each entry of `file_id` with `result`, whose file id the server sets.
    pub fn answer(&self, file_id: impl Into<Bytes>, result: v1::EntryResult) {
        locked(&self.outcomes).insert(file_id.into(), result);
    }

    /// Answers each entry of `file_id` in the `from`th acquisition, counting from 0, and those after
    /// it with `result`, whose file id the server sets, in place of what [`Self::answer`] set.
    pub fn answer_from(&self, from: usize, file_id: impl Into<Bytes>, result: v1::EntryResult) {
        locked(&self.outcomes_from).push((from, file_id.into(), result));
    }

    /// Answers each entry of a file [`Self::answer`] gave no result for with `result`, whose file
    /// id the server sets.
    pub fn answer_others(&self, result: v1::EntryResult) {
        *locked(&self.other_outcome) = result;
    }

    /// Answers each confirm of an acquisition in `repository` as `reply`.
    pub fn confirm_with(&self, repository: RepositoryId, reply: ConfirmReply) {
        locked(&self.confirms).insert(repository, reply);
    }

    /// Answers no entry of an acquisition from now on, so the acquisition waits for its results.
    pub fn withhold_results(&self) {
        self.withholding
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Refuses each acquisition from the `from`th on, counting from 0, past `cap` entries: at its
    /// open where it declares more, and otherwise at the first entry past the cap.
    pub fn cap_entries_from(&self, from: usize, cap: u32) {
        locked(&self.caps).push((from, cap));
    }

    /// Fails the `at`th acquisition, counting from 0, with `status` at its open.
    pub fn fail_acquisition(&self, at: usize, status: Status) {
        locked(&self.failures).insert(at, status);
    }

    /// Fails the `at`th acquisition, counting from 0, with `status` once it has answered `results`
    /// of its entries.
    pub fn fail_acquisition_after(&self, at: usize, results: usize, status: Status) {
        locked(&self.failures_after).insert(at, (results, status));
    }

    /// Names `file_id` in a `NotTaken` batch's `not_confirmed` at each confirm that would hold it,
    /// and holds it not.
    pub fn lapse(&self, file_id: impl Into<Bytes>) {
        locked(&self.lapsed).push(file_id.into());
    }

    /// Reports `file_id`, wherever the server holds it, as a reservation not yet confirmed in
    /// `Status`.
    pub fn report_unconfirmed(&self, file_id: impl Into<Bytes>) {
        locked(&self.unconfirmed).push(file_id.into());
    }

    /// Names `file_id` in a `NotTaken` batch's `not_moved` at each confirm that would hold it, and
    /// holds it not.
    pub fn leave_unmoved(&self, file_id: impl Into<Bytes>) {
        locked(&self.unmoved).push(file_id.into());
    }

    /// Names at most `ids` file ids in each `NotTaken` batch, rather than 1,024.
    pub fn batch_not_taken(&self, ids: usize) {
        *locked(&self.not_taken_batch) = Some(ids);
    }

    /// Counts one more file not confirmed in each `Confirmed` than its `NotTaken` batches named.
    pub fn miscount_not_taken(&self) {
        self.miscounting
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails every `Status` request with `UNAVAILABLE` from now on.
    pub fn fail_status(&self) {
        self.failing_status
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Answers each causal `Status` stream only once `count` of them have opened, so that streams
    /// that wait for one another never end.
    pub fn gather_statuses(&self, count: usize) {
        *locked(&self.statuses_gathering) = Some(Arc::new(tokio::sync::Barrier::new(count)));
    }

    /// Fails every request of both lock services with `status` from now on.
    pub fn fail_requests(&self, status: Status) {
        *locked(&self.failing) = Some(status);
    }

    /// How many requests [`Self::fail_requests`] failed.
    pub fn failed_requests(&self) -> usize {
        self.failed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `request`, failed as [`Self::fail_requests`] says.
    #[allow(clippy::result_large_err)]
    fn admit(&self, request: Request<()>) -> Result<Request<()>, Status> {
        let Some(status) = locked(&self.failing).clone() else {
            return Ok(request);
        };
        self.failed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(status)
    }

    /// Ends the next `ForceRelease` with `status` after the message of the first file it releases,
    /// as a connection that drops part way does with `UNAVAILABLE`.
    pub fn cut_next_force_release(&self, status: Status) {
        *locked(&self.cutting_force_release) = Some(status);
    }

    /// Holds the lock on `file_id` for `branch` and the user `owner` when the `ForceRelease` that
    /// [`Self::cut_next_force_release`] cuts ends, as an acquisition made between two attempts of a
    /// forced release does.
    pub fn replace_after_cut(&self, file_id: impl Into<Bytes>, branch: Bytes, owner: &str) {
        *locked(&self.replacing_after_cut) = Some((file_id.into(), branch, owner.to_owned()));
    }

    /// Ends the next `Renew`, `Status` or `Query` stream after its first answer with a throttle,
    /// `RESOURCE_EXHAUSTED` with no reason.
    pub fn throttle_next_answers(&self) {
        self.throttling
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Fails every `Renew` for `repository` with `status`.
    pub fn fail_renewals_of(&self, repository: RepositoryId, status: Status) {
        *locked(&self.failing_renewals_of) = Some((repository, status));
    }

    /// Drops the lock on `file_id` of `repository` as the next `Renew` arrives, as one that expires
    /// after a `Query` listed it does.
    pub fn drop_at_renewal(&self, repository: RepositoryId, file_id: impl Into<Bytes>) {
        *locked(&self.gone_at_renewal) = Some((repository, file_id.into()));
    }

    /// Refuses every `Renew` and `Query` naming `branch` with `NOT_FOUND`, as a server without the
    /// branch does.
    pub fn lack_branch(&self, branch: Bytes) {
        *locked(&self.lacking_branch) = Some(branch);
    }

    /// Fails where the test had the server lack `branch`.
    fn having_branch(&self, branch: &Bytes) -> Result<(), Status> {
        if locked(&self.lacking_branch).as_ref() == Some(branch) {
            return Err(Status::not_found("no such branch"));
        }
        Ok(())
    }

    /// Leaves the file `file_id` out of the answers of every `Renew`.
    pub fn leave_renewal_unanswered(&self, file_id: impl Into<Bytes>) {
        *locked(&self.unanswered_renewal) = Some(file_id.into());
    }

    /// Every `Renew` request so far.
    pub fn renewals(&self) -> Vec<v1::RenewRequest> {
        locked(&self.renewals).clone()
    }

    /// Ends the next `Release` with `status` after answering its first entry, as a connection that
    /// drops part way does with `UNAVAILABLE`.
    pub fn cut_next_release(&self, status: Status) {
        *locked(&self.cutting_release) = Some(status);
    }

    /// Runs `run` when the server cuts the `Release` or `ForceRelease` that
    /// [`Self::cut_next_release`] or [`Self::cut_next_force_release`] names, before the client reads
    /// any of its answers.
    pub fn on_cut(&self, run: impl FnOnce() + Send + 'static) {
        *locked(&self.on_cut) = Some(Box::new(run));
    }

    /// From the `from`th acquisition on, holds back each entry's result until `EndOfEntries`, then
    /// answers them last first.
    pub fn answer_last_first_from(&self, from: usize) {
        *locked(&self.last_first_from) = Some(from);
    }

    /// Leaves the next `Release` or `ForceRelease` stream open after its first answer, with
    /// nothing more to answer, as a server that stops part way does.
    pub fn stall_next_answers(&self) {
        self.stalling
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// `answers`, left open after the first where [`Self::stall_next_answers`] asked for it.
    fn stalled<T: Send + 'static>(&self, answers: Vec<Result<T, Status>>) -> Answers<T> {
        if !self
            .stalling
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Box::pin(futures::stream::iter(answers));
        }
        let first = answers.into_iter().next();
        Box::pin(futures::stream::iter(first).chain(futures::stream::pending()))
    }

    /// At each confirm, sends `result` for `file_id` before `Confirmed`, as a yield's retry does,
    /// and holds the file only where `result` grants it.
    pub fn replace_at_confirm(&self, file_id: impl Into<Bytes>, result: v1::EntryResult) {
        locked(&self.replaced_at_confirm).insert(file_id.into(), result);
    }

    /// Every `Query` request so far.
    pub fn queries(&self) -> Vec<v1::QueryRequest> {
        locked(&self.queries).clone()
    }

    /// How many `ForceRelease` requests the server answered.
    pub fn force_releases(&self) -> usize {
        locked(&self.force_releases).len()
    }

    /// The `ForceRelease` requests the server answered, in the order they arrived.
    pub fn force_release_requests(&self) -> Vec<v1::ForceReleaseRequest> {
        locked(&self.force_releases).clone()
    }

    /// The cap on the entries of the `at`th acquisition, if it has one.
    fn cap_of(&self, at: usize) -> Option<u32> {
        locked(&self.caps)
            .iter()
            .rev()
            .find(|(from, _)| *from <= at)
            .map(|(_, cap)| *cap)
    }

    /// Answers `answered` lock requests of the original service, and refuses those after with
    /// `status`.
    pub fn refuse_legacy_locks_past(&self, answered: usize, status: Status) {
        *locked(&self.legacy_locks_refused_past) = Some((answered, status));
    }

    /// Refuses with `status` each lock request of the original service that names `path`, with the
    /// status given first where a request names several such paths.
    pub fn refuse_legacy_locks_of(&self, path: &str, status: Status) {
        locked(&self.legacy_locks_refused_of).push((path.to_owned(), status));
    }

    /// Answers `Query` with `scope` as each lock's scope, and has a `ForceRelease` naming files in
    /// another scope release none.
    pub fn serve_scope(&self, scope: Bytes) {
        *locked(&self.serving_scope) = Some(scope);
    }

    /// Holds the lock of the original service on `path`.
    pub fn hold_legacy(&self, path: &str) {
        locked(&self.legacy_held).insert(path.to_owned());
    }

    /// Holds the lock of the original service on `path` for the user `owner`, as its `Status`
    /// answers. It answers a lock held for no user the test names as the caller's.
    pub fn hold_legacy_for(&self, path: &str, owner: &str) {
        locked(&self.legacy_holders).insert(path.to_owned(), owner.to_owned());
        self.hold_legacy(path);
    }

    /// Fails with `status` each `Status` request of the original service that names `path`.
    pub fn fail_legacy_statuses_of(&self, path: &str, status: Status) {
        *locked(&self.legacy_statuses_failing) = Some((path.to_owned(), status));
    }

    /// How many `Status` requests the original service answered or failed.
    pub fn legacy_statuses(&self) -> usize {
        *locked(&self.legacy_statuses)
    }

    /// The paths the original service holds the lock on, sorted.
    pub fn legacy_held(&self) -> Vec<String> {
        let mut held = Vec::from_iter(locked(&self.legacy_held).iter().cloned());
        held.sort_unstable();
        held
    }

    /// The user each lock request of the original service for a named user asked for, in the order
    /// they arrived.
    pub fn legacy_owners(&self) -> Vec<String> {
        locked(&self.legacy_owners).clone()
    }

    /// Fails every unlock request of the original service with `status`, releasing nothing.
    pub fn fail_legacy_unlocks(&self, status: Status) {
        *locked(&self.legacy_unlocks_failing) = Some((None, status));
    }

    /// Fails with `status` each unlock request of the original service that names `path`,
    /// releasing nothing it names.
    pub fn fail_legacy_unlocks_of(&self, path: &str, status: Status) {
        *locked(&self.legacy_unlocks_failing) = Some((Some(path.to_owned()), status));
    }

    /// Fails the next unlock request of the original service with `status`, releasing nothing.
    pub fn fail_next_legacy_unlock(&self, status: Status) {
        *locked(&self.legacy_unlock_failing_once) = Some(status);
    }

    /// Answers the next unlock request of the original service that releases a lock with `status`,
    /// as where its answer is lost.
    pub fn lose_next_legacy_unlock_answer(&self, status: Status) {
        *locked(&self.legacy_unlock_answer_lost) = Some(status);
    }

    /// Holds the lock on `file_id` of `repository` for `branch`.
    pub fn hold(&self, repository: RepositoryId, file_id: impl Into<Bytes>, branch: Bytes) {
        locked(&self.held).insert((repository, file_id.into()), branch);
    }

    /// Holds the lock on `file_id` of `repository` for `branch` and the user `owner`.
    pub fn hold_for(
        &self,
        repository: RepositoryId,
        file_id: impl Into<Bytes>,
        branch: Bytes,
        owner: &str,
    ) {
        let file_id = file_id.into();
        locked(&self.others).insert((repository, file_id.clone()), owner.to_owned());
        self.hold(repository, file_id, branch);
    }

    /// Moves the lock on `file_id` to `branch` and the user `owner` in the repository of the next
    /// `Release` stream as it opens, as a lock that changes hands after a read of it.
    pub fn hand_over_at_release(&self, file_id: impl Into<Bytes>, branch: Bytes, owner: &str) {
        *locked(&self.handing_over) = Some((file_id.into(), branch, owner.to_owned()));
    }

    /// Moves the lock on `file_id` to `branch` and the user `owner` in the repository of the
    /// `ForceRelease` that arrives after `passing` others, as it arrives.
    pub fn hand_over_at_force_release(
        &self,
        passing: usize,
        file_id: impl Into<Bytes>,
        branch: Bytes,
        owner: &str,
    ) {
        *locked(&self.handing_over_at_force) =
            Some((passing, file_id.into(), branch, owner.to_owned()));
    }

    /// The user the lock on `file_id` of `repository` is held for, if a branch holds it.
    pub fn owner(&self, repository: RepositoryId, file_id: &[u8]) -> Option<String> {
        let key = (repository, Bytes::copy_from_slice(file_id));
        let held = locked(&self.held).contains_key(&key);
        held.then(|| self.owner_of(&key))
    }

    /// Serves every call as coming from the user `caller`, empty by default.
    pub fn serve_as(&self, caller: &str) {
        *locked(&self.caller) = caller.to_owned();
    }

    /// Refuses every `ForceRelease` with `PERMISSION_DENIED`, as for a caller with neither `Owner`
    /// nor `Admin`.
    pub fn refuse_force_release(&self) {
        self.refusing_force_release
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The user the lock on `key` is held for: the one the test held it for, else the caller.
    fn owner_of(&self, key: &(RepositoryId, Bytes)) -> String {
        locked(&self.others)
            .get(key)
            .cloned()
            .unwrap_or_else(|| locked(&self.caller).clone())
    }

    /// Every acquisition so far, in the order they opened.
    pub fn acquisitions(&self) -> Vec<Acquisition> {
        locked(&self.acquisitions).clone()
    }

    /// The branch holding the lock on `file_id` of `repository`, if one does.
    pub fn holder(&self, repository: RepositoryId, file_id: &[u8]) -> Option<Bytes> {
        locked(&self.held)
            .get(&(repository, Bytes::copy_from_slice(file_id)))
            .cloned()
    }

    /// Every release request so far, with its repository.
    pub fn releases(&self) -> Vec<(RepositoryId, v1::ReleaseRequest)> {
        locked(&self.releases).clone()
    }

    /// Every status request so far, with its repository.
    pub fn statuses(&self) -> Vec<(RepositoryId, v1::StatusRequest)> {
        locked(&self.statuses).clone()
    }

    /// The lock and unlock requests the original service answered or refused.
    pub fn legacy_requests(&self) -> (usize, usize) {
        (*locked(&self.legacy_locks), *locked(&self.legacy_unlocks))
    }

    /// A gRPC lock client for `repository` over the server, served on a loopback listener for the
    /// rest of the test.
    pub async fn lock(self: &Arc<Self>, repository: RepositoryId) -> Arc<dyn Lock> {
        self.connect(repository, None).await
    }

    /// [`Self::lock`], whose every `Release` comes from the user `caller`, whoever the server
    /// serves as.
    pub async fn lock_as(
        self: &Arc<Self>,
        repository: RepositoryId,
        caller: &'static str,
    ) -> Arc<dyn Lock> {
        self.connect(repository, Some(CallFrom(caller))).await
    }

    /// The client [`Self::lock`] answers, whose calls carry `from`.
    async fn connect(
        self: &Arc<Self>,
        repository: RepositoryId,
        from: Option<CallFrom>,
    ) -> Arc<dyn Lock> {
        let address = self.serve(from);
        let connection = crate::grpc::connect(Weak::new(), &format!("http://{address}"), false)
            .await
            .expect("connect to the lock server");
        crate::grpc::lock_client(
            connection,
            &AuthEndpoint::none(),
            "",
            repository,
            &Arc::new(SuppliedCredentials::default()),
        )
        .await
        .expect("the lock client")
    }

    /// Serves both lock services on a loopback listener for the rest of the test, in a task of
    /// the process rather than of a call, each call carrying `from`, and returns its address.
    fn serve(self: &Arc<Self>, from: Option<CallFrom>) -> SocketAddr {
        let incoming = TcpIncoming::bind("127.0.0.1:0".parse().expect("the loopback address"))
            .expect("bind a loopback listener");
        let address = incoming.local_addr().expect("the listener's address");
        let (causal, original) = (self.clone(), self.clone());
        lore_base::lore_spawn_nocontext!(
            tonic::transport::Server::builder()
                .add_service(CausalLockServiceServer::with_interceptor(
                    Serving(self.clone()),
                    move |mut request: Request<()>| {
                        if let Some(from) = from {
                            request.extensions_mut().insert(from);
                        }
                        causal.admit(request)
                    },
                ))
                .add_service(LegacyLockServiceServer::with_interceptor(
                    Serving(self.clone()),
                    move |request| original.admit(request),
                ))
                .serve_with_incoming(incoming)
        );
        address
    }

    /// The result of an entry of `file_id` in the `at`th acquisition.
    fn result_of(&self, file_id: &Bytes, at: usize) -> v1::EntryResult {
        let from = locked(&self.outcomes_from)
            .iter()
            .rev()
            .find(|(from, file, _)| *from <= at && file == file_id)
            .map(|(_, _, result)| result.clone());
        let mut result = from.unwrap_or_else(|| {
            locked(&self.outcomes)
                .get(file_id)
                .cloned()
                .unwrap_or_else(|| locked(&self.other_outcome).clone())
        });
        result.file_id = file_id.clone();
        result
    }

    /// `answers` as the stream of a streaming answer, ended after the first with a throttle where
    /// [`Self::throttle_next_answers`] asked for it.
    fn answering<T: Send + 'static>(&self, answers: Vec<T>) -> Answers<T> {
        if !self
            .throttling
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return streamed(answers);
        }
        let first = answers.into_iter().next().map(Ok);
        let throttle = Err(Status::resource_exhausted("slow down"));
        Box::pin(futures::stream::iter(first.into_iter().chain([throttle])))
    }

    /// Answers the confirm of the `at`th acquisition, of `repository`, whose granted entries are
    /// `granted`, on `responses`, as [`Self::confirm_with`] set for the repository: the results
    /// [`Self::replace_at_confirm`] set, then the locks it holds, its `NotTaken` batches and
    /// `Confirmed`, or the failure the reply names.
    async fn confirm(
        &self,
        repository: RepositoryId,
        at: usize,
        granted: &mut Vec<Bytes>,
        responses: &mpsc::Sender<Result<v1::AcquireResponse, Status>>,
    ) {
        let reply = locked(&self.confirms)
            .get(&repository)
            .copied()
            .unwrap_or(ConfirmReply::Answer);
        let branch = {
            let mut acquisitions = locked(&self.acquisitions);
            acquisitions[at].confirmed = true;
            acquisitions[at].open.branch.clone()
        };
        let replaced = locked(&self.replaced_at_confirm).clone();
        for (file_id, result) in &replaced {
            if !granted.contains(file_id) {
                continue;
            }
            let mut result = result.clone();
            result.file_id = file_id.clone();
            if result.outcome != v1::Outcome::Granted as i32 {
                granted.retain(|granted| granted != file_id);
            }
            let replacing = v1::AcquireResponse {
                msg: Some(acquire_response::Msg::Result(result)),
            };
            if responses.send(Ok(replacing)).await.is_err() {
                return;
            }
        }
        let lapsed = locked(&self.lapsed).clone();
        let unmoved = locked(&self.unmoved).clone();
        let mut confirmed = v1::Confirmed::default();
        let mut not_taken = Vec::new();
        if matches!(
            reply,
            ConfirmReply::Answer | ConfirmReply::DropAfterHolding | ConfirmReply::DropAfterNotTaken
        ) {
            let mut held = locked(&self.held);
            for file_id in granted.iter() {
                if lapsed.contains(file_id) {
                    not_taken.push((true, file_id.clone()));
                } else if unmoved.contains(file_id) {
                    not_taken.push((false, file_id.clone()));
                } else {
                    held.insert((repository, file_id.clone()), branch.clone());
                    confirmed.granted += 1;
                }
            }
        }
        if matches!(
            reply,
            ConfirmReply::Answer | ConfirmReply::DropAfterNotTaken
        ) {
            let batch = locked(&self.not_taken_batch).unwrap_or(1_024);
            for ids in not_taken.chunks(batch) {
                let mut message = v1::NotTaken::default();
                for (lapsed, file_id) in ids {
                    if *lapsed {
                        message.not_confirmed.push(file_id.clone());
                        confirmed.not_confirmed_count += 1;
                    } else {
                        message.not_moved.push(file_id.clone());
                        confirmed.not_moved_count += 1;
                    }
                }
                let batch = v1::AcquireResponse {
                    msg: Some(acquire_response::Msg::NotTaken(message)),
                };
                if responses.send(Ok(batch)).await.is_err() {
                    return;
                }
            }
            if self.miscounting.load(std::sync::atomic::Ordering::SeqCst) {
                confirmed.not_confirmed_count += 1;
            }
        }
        let answer = match reply {
            ConfirmReply::Answer => Ok(v1::AcquireResponse {
                msg: Some(acquire_response::Msg::Confirmed(confirmed)),
            }),
            ConfirmReply::DropAfterHolding
            | ConfirmReply::DropAfterNotTaken
            | ConfirmReply::DropWithoutHolding => Err(Status::unavailable("going away")),
            ConfirmReply::Outage => Err(lock_store_unavailable()),
            ConfirmReply::Fail => Err(Status::internal("the confirm fails")),
            ConfirmReply::BranchMoved => Err(branch_moved()),
        };
        let _ = responses.send(answer).await;
    }

    /// Runs one acquisition of `repository` over `requests`, answering on `responses`.
    async fn run_acquisition(
        self: Arc<Self>,
        repository: RepositoryId,
        mut requests: Streaming<v1::AcquireRequest>,
        responses: mpsc::Sender<Result<v1::AcquireResponse, Status>>,
    ) {
        let at = {
            let mut acquisitions = locked(&self.acquisitions);
            acquisitions.push(Acquisition {
                repository,
                ..Acquisition::default()
            });
            acquisitions.len() - 1
        };
        let record =
            |change: &dyn Fn(&mut Acquisition)| change(&mut locked(&self.acquisitions)[at]);
        let cap = self.cap_of(at);
        let last_first = locked(&self.last_first_from).is_some_and(|from| at >= from);
        let mut held_back = Vec::new();
        let mut granted = Vec::new();
        let mut received = 0;
        let mut answered = 0;
        loop {
            let Ok(Some(request)) = requests.message().await else {
                record(&|acquisition| acquisition.closed = !acquisition.confirmed);
                return;
            };
            let answer = match request.msg {
                Some(acquire_request::Msg::Open(open)) => {
                    record(&|acquisition| acquisition.open = open.clone());
                    let failure = locked(&self.failures).remove(&at);
                    if let Some(status) = failure {
                        let _ = responses.send(Err(status)).await;
                        return;
                    }
                    if let Some(cap) = cap
                        && open.entry_count > cap
                    {
                        let _ = responses.send(Err(entry_cap_refusal(cap))).await;
                        return;
                    }
                    acquire_response::Msg::Opened(v1::Opened {
                        transaction_id: Bytes::from_static(&[1; 16]),
                    })
                }
                Some(acquire_request::Msg::Entry(entry)) => {
                    record(&|acquisition| acquisition.entries.push(entry.clone()));
                    received += 1;
                    if let Some(cap) = cap
                        && received > cap
                    {
                        let _ = responses.send(Err(entry_cap_refusal(cap))).await;
                        return;
                    }
                    if self.withholding.load(std::sync::atomic::Ordering::SeqCst) {
                        continue;
                    }
                    let result = self.result_of(&entry.file_id, at);
                    if result.outcome == v1::Outcome::Granted as i32 && !result.already_held {
                        granted.push(entry.file_id.clone());
                    }
                    if last_first {
                        held_back.push(result);
                        continue;
                    }
                    acquire_response::Msg::Result(result)
                }
                Some(acquire_request::Msg::EndOfEntries(_)) => {
                    record(&|acquisition| acquisition.ended_entries = true);
                    for result in held_back.drain(..).rev() {
                        let answer = acquire_response::Msg::Result(result);
                        if responses
                            .send(Ok(v1::AcquireResponse { msg: Some(answer) }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    continue;
                }
                Some(acquire_request::Msg::Confirm(_)) => {
                    self.confirm(repository, at, &mut granted, &responses).await;
                    return;
                }
                None => continue,
            };
            let answered_result = matches!(answer, acquire_response::Msg::Result(_));
            if responses
                .send(Ok(v1::AcquireResponse { msg: Some(answer) }))
                .await
                .is_err()
            {
                return;
            }
            if answered_result {
                answered += 1;
                let failure = {
                    let mut failures = locked(&self.failures_after);
                    match failures.get(&at) {
                        Some((results, _)) if *results == answered => failures.remove(&at),
                        _ => None,
                    }
                };
                if let Some((_, status)) = failure {
                    let _ = responses.send(Err(status)).await;
                    return;
                }
            }
        }
    }
}

/// A status of `code` carrying a `google.rpc.ErrorInfo` of `reason` in `domain` with `metadata`
/// in its details, as Lore Server encodes a refusal, though without the copy of `code` and
/// `message` in the details, which a client doesn't read.
pub fn refusal(
    code: tonic::Code,
    message: &str,
    reason: lore_proto::lore::error::v1::ErrorReason,
    domain: &str,
    metadata: HashMap<String, String>,
) -> Status {
    let info = lore_proto::lore::error::v1::ErrorInfo {
        reason: reason.as_str_name().to_owned(),
        domain: domain.to_owned(),
        metadata,
    };
    let details = lore_proto::lore::error::v1::error_info_details(&info);
    Status::with_details(code, message, details.into())
}

/// The refusal of an acquisition past `cap` entries, as Lore Server encodes it.
pub fn entry_cap_refusal(cap: u32) -> Status {
    refusal(
        tonic::Code::ResourceExhausted,
        "too many entries",
        lore_proto::lore::error::v1::ErrorReason::EntryCap,
        lore_proto::lore::error::v1::LORE_ERROR_DOMAIN,
        HashMap::from([(String::from("cap"), cap.to_string())]),
    )
}

/// The refusal of a confirm whose branch moved on a reserved file, as Lore Server encodes it.
pub fn branch_moved() -> Status {
    refusal(
        tonic::Code::FailedPrecondition,
        "the branch moved",
        lore_proto::lore::error::v1::ErrorReason::BranchMoved,
        lore_proto::lore::error::v1::LORE_ERROR_DOMAIN,
        HashMap::new(),
    )
}

/// The failure of a request whose lock store is unavailable, as Lore Server encodes it.
pub fn lock_store_unavailable() -> Status {
    refusal(
        tonic::Code::Unavailable,
        "the lock store is unavailable",
        lore_proto::lore::error::v1::ErrorReason::LockStoreUnavailable,
        lore_proto::lore::error::v1::LORE_ERROR_DOMAIN,
        HashMap::new(),
    )
}

/// The branch or scope of a stream whose requests name one, as `lock.proto` documents it: the first
/// request names it in `named`, kept in `key`, and a later one names it again or leaves `named`
/// empty. Another one, or none in the first request, ends the stream with `INVALID_ARGUMENT`.
fn stream_key(key: &mut Option<Bytes>, named: &Bytes, what: &str) -> Result<Bytes, Status> {
    match key {
        None if named.is_empty() => Err(Status::invalid_argument(format!(
            "the first request names no {what}"
        ))),
        None => Ok(key.insert(named.clone()).clone()),
        Some(kept) if !named.is_empty() && named != kept => Err(Status::invalid_argument(format!(
            "a request names another {what}"
        ))),
        Some(kept) => Ok(kept.clone()),
    }
}

/// The server's services, over the state they share.
struct Serving(Arc<ScriptedLockServer>);

type Answers<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// `answers` as the stream of a streaming answer.
fn streamed<T: Send + 'static>(answers: Vec<T>) -> Answers<T> {
    Box::pin(futures::stream::iter(answers.into_iter().map(Ok)))
}

#[tonic::async_trait]
impl CausalLockService for Serving {
    type AcquireStream = Answers<v1::AcquireResponse>;
    type RenewStream = Answers<v1::RenewResponse>;
    type ReleaseStream = Answers<v1::ReleaseResponse>;
    type StatusStream = Answers<v1::StatusResponse>;
    type QueryStream = Answers<v1::QueryResponse>;
    type ForceReleaseStream = Answers<v1::ForceReleaseResponse>;

    async fn acquire(
        &self,
        request: Request<Streaming<v1::AcquireRequest>>,
    ) -> Result<Response<Self::AcquireStream>, Status> {
        let repository = repository_of(&request);
        let (responses, answers) = mpsc::channel(64);
        lore_base::lore_spawn_nocontext!(self.0.clone().run_acquisition(
            repository,
            request.into_inner(),
            responses
        ));
        Ok(Response::new(Box::pin(ReceiverStream::new(answers))))
    }

    async fn renew(
        &self,
        request: Request<Streaming<v1::RenewRequest>>,
    ) -> Result<Response<Self::RenewStream>, Status> {
        let repository = repository_of(&request);
        if let Some((failing, status)) = &*locked(&self.0.failing_renewals_of)
            && *failing == repository
        {
            return Err(status.clone());
        }
        if let Some(gone) = locked(&self.0.gone_at_renewal).take() {
            locked(&self.0.held).remove(&gone);
        }
        let mut requests = request.into_inner();
        let mut answers = Vec::new();
        let mut branch = None;
        while let Some(renew) = requests.next().await {
            let renew = renew?;
            let holder = stream_key(&mut branch, &renew.branch, "branch")?;
            self.0.having_branch(&holder)?;
            for file_id in &renew.file_ids {
                if locked(&self.0.unanswered_renewal).as_ref() == Some(file_id) {
                    continue;
                }
                let key = (repository, file_id.clone());
                let held = locked(&self.0.held).get(&key) == Some(&holder)
                    && self.0.owner_of(&key) == *locked(&self.0.caller);
                answers.push(v1::RenewResponse {
                    file_id: file_id.clone(),
                    expires_at: if held { RENEWED_UNTIL } else { 0 },
                });
            }
            locked(&self.0.renewals).push(renew);
        }
        Ok(Response::new(self.0.answering(answers)))
    }

    async fn release(
        &self,
        request: Request<Streaming<v1::ReleaseRequest>>,
    ) -> Result<Response<Self::ReleaseStream>, Status> {
        let repository = repository_of(&request);
        let caller = match request.extensions().get::<CallFrom>() {
            Some(CallFrom(caller)) => (*caller).to_owned(),
            None => locked(&self.0.caller).clone(),
        };
        if let Some((file_id, branch, owner)) = locked(&self.0.handing_over).take() {
            self.0.hold_for(repository, file_id, branch, &owner);
        }
        let mut cut = locked(&self.0.cutting_release).take();
        let mut requests = request.into_inner();
        let mut answers = Vec::new();
        let mut branch = None;
        while let Some(release) = requests.next().await {
            let release = release?;
            let holder = stream_key(&mut branch, &release.branch, "branch")?;
            let mut held = locked(&self.0.held);
            for entry in release.entries.iter().rev() {
                let key = (repository, entry.file_id.clone());
                let released = held.get(&key) == Some(&holder) && self.0.owner_of(&key) == caller;
                if released {
                    held.remove(&key);
                    locked(&self.0.others).remove(&key);
                }
                answers.push(Ok(v1::ReleaseResponse {
                    file_id: entry.file_id.clone(),
                    released,
                    concluded: false,
                    latest: Bytes::new(),
                }));
                if let Some(status) = cut.take() {
                    if let Some(run) = locked(&self.0.on_cut).take() {
                        run();
                    }
                    answers.push(Err(status));
                    break;
                }
            }
            drop(held);
            locked(&self.0.releases).push((repository, release));
        }
        Ok(Response::new(self.0.stalled(answers)))
    }

    async fn status(
        &self,
        request: Request<Streaming<v1::StatusRequest>>,
    ) -> Result<Response<Self::StatusStream>, Status> {
        if self
            .0
            .failing_status
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(Status::unavailable("status is failing"));
        }
        let gathering = locked(&self.0.statuses_gathering).clone();
        if let Some(gathering) = gathering {
            gathering.wait().await;
        }
        let repository = repository_of(&request);
        let mut requests = request.into_inner();
        let mut answers = Vec::new();
        let mut scope = None;
        while let Some(status) = requests.next().await {
            let status = status?;
            stream_key(&mut scope, &status.scope_id, "scope")?;
            for file_id in &status.file_ids {
                let holder = self.0.holder(repository, file_id);
                let unconfirmed = locked(&self.0.unconfirmed).contains(file_id);
                answers.push(v1::StatusResponse {
                    file_id: file_id.clone(),
                    confirmed: holder.is_some() && !unconfirmed,
                    expires_at: if holder.is_some() { HELD_UNTIL } else { 0 },
                    holder_owner: holder
                        .as_ref()
                        .map_or_default(|_| self.0.owner_of(&(repository, file_id.clone()))),
                    holder: holder.unwrap_or_default(),
                    acquired_at: 0,
                });
            }
            locked(&self.0.statuses).push((repository, status));
        }
        Ok(Response::new(self.0.answering(answers)))
    }

    async fn query(
        &self,
        request: Request<v1::QueryRequest>,
    ) -> Result<Response<Self::QueryStream>, Status> {
        let repository = repository_of(&request);
        let query = request.into_inner();
        self.0.having_branch(&query.branch)?;
        locked(&self.0.queries).push(query.clone());
        let scope_id = locked(&self.0.serving_scope)
            .clone()
            .unwrap_or_else(|| query.scope_id.clone());
        let answers = locked(&self.0.held)
            .iter()
            .filter(|(key, branch)| {
                key.0 == repository
                    && (query.branch.is_empty() || **branch == query.branch)
                    && (query.owner.is_empty() || self.0.owner_of(key) == query.owner)
            })
            .map(|(key, branch)| v1::QueryResponse {
                file_id: key.1.clone(),
                scope_id: scope_id.clone(),
                holder: branch.clone(),
                holder_owner: self.0.owner_of(key),
                expires_at: HELD_UNTIL,
                ..v1::QueryResponse::default()
            })
            .collect();
        Ok(Response::new(self.0.answering(answers)))
    }

    async fn force_release(
        &self,
        request: Request<v1::ForceReleaseRequest>,
    ) -> Result<Response<Self::ForceReleaseStream>, Status> {
        let repository = repository_of(&request);
        let force = request.into_inner();
        locked(&self.0.force_releases).push(force.clone());
        let handed_over = {
            let mut handing_over = locked(&self.0.handing_over_at_force);
            match handing_over.as_mut() {
                Some((passing @ 1.., ..)) => {
                    *passing -= 1;
                    None
                }
                Some(_) => handing_over.take(),
                None => None,
            }
        };
        if let Some((_, file_id, branch, owner)) = handed_over {
            self.0.hold_for(repository, file_id, branch, &owner);
        }
        if self
            .0
            .refusing_force_release
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(Status::permission_denied("needs Owner or Admin"));
        }
        let mut cut = locked(&self.0.cutting_force_release).take();
        let by_files = !force.file_ids.is_empty();
        let other_scope = by_files
            && locked(&self.0.serving_scope)
                .as_ref()
                .is_some_and(|scope| *scope != force.scope_id);
        let mut held = locked(&self.0.held);
        let file_ids: Vec<Bytes> = if by_files {
            force.file_ids
        } else {
            held.keys()
                .filter(|(held_in, _)| *held_in == repository)
                .map(|(_, file_id)| file_id.clone())
                .collect()
        };
        let mut batches: Vec<Result<v1::ForceReleaseResponse, Status>> = Vec::new();
        for file_id in file_ids {
            let key = (repository, file_id.clone());
            if other_scope
                || by_files
                    && ((!force.branch.is_empty() && held.get(&key) != Some(&force.branch))
                        || (!force.owner.is_empty() && self.0.owner_of(&key) != force.owner))
            {
                continue;
            }
            if held.remove(&key).is_none() {
                continue;
            }
            locked(&self.0.others).remove(&(repository, file_id.clone()));
            batches.push(Ok(v1::ForceReleaseResponse {
                file_ids: vec![file_id],
                scope_id: if by_files {
                    force.scope_id.clone()
                } else {
                    Bytes::from_static(&OWNER_SCOPE)
                },
            }));
            if let Some(status) = cut.take() {
                if let Some(run) = locked(&self.0.on_cut).take() {
                    run();
                }
                if let Some((file_id, branch, owner)) = locked(&self.0.replacing_after_cut).take() {
                    locked(&self.0.others).insert((repository, file_id.clone()), owner);
                    held.insert((repository, file_id), branch);
                }
                batches.push(Err(status));
                break;
            }
        }
        Ok(Response::new(self.0.stalled(batches)))
    }
}

#[tonic::async_trait]
impl LegacyLockService for Serving {
    async fn lock(
        &self,
        request: Request<legacy::LockRequest>,
    ) -> Result<Response<legacy::LockResponse>, Status> {
        let answered = {
            let mut locks = locked(&self.0.legacy_locks);
            *locks += 1;
            *locks
        };
        if let Some((past, status)) = &*locked(&self.0.legacy_locks_refused_past)
            && answered > *past
        {
            return Err(status.clone());
        }
        let resources = request.into_inner().resources;
        let refused = locked(&self.0.legacy_locks_refused_of)
            .iter()
            .find(|(path, _)| {
                resources
                    .iter()
                    .any(|resource| resource.description == *path)
            })
            .map(|(_, status)| status.clone());
        if let Some(status) = refused {
            return Err(status);
        }
        let mut held = locked(&self.0.legacy_held);
        let locks = resources
            .into_iter()
            .filter(|resource| held.insert(resource.description.clone()))
            .map(|resource| legacy::Lock {
                resource: Some(resource),
                owner: String::new(),
                locked_at: None,
            })
            .collect();
        Ok(Response::new(legacy::LockResponse { locks }))
    }

    async fn query(
        &self,
        _request: Request<legacy::QueryRequest>,
    ) -> Result<Response<legacy::QueryResponse>, Status> {
        Ok(Response::new(legacy::QueryResponse::default()))
    }

    async fn status(
        &self,
        request: Request<legacy::StatusRequest>,
    ) -> Result<Response<legacy::StatusResponse>, Status> {
        *locked(&self.0.legacy_statuses) += 1;
        let resources = request.into_inner().resources;
        if let Some((path, status)) = &*locked(&self.0.legacy_statuses_failing)
            && resources
                .iter()
                .any(|resource| resource.description == *path)
        {
            return Err(status.clone());
        }
        let held = locked(&self.0.legacy_held);
        let holders = locked(&self.0.legacy_holders);
        let caller = locked(&self.0.caller);
        let locks = resources
            .into_iter()
            .filter(|resource| held.contains(&resource.description))
            .map(|resource| legacy::Lock {
                owner: holders
                    .get(&resource.description)
                    .unwrap_or(&caller)
                    .clone(),
                resource: Some(resource),
                locked_at: None,
            })
            .collect();
        Ok(Response::new(legacy::StatusResponse { locks }))
    }

    async fn unlock(
        &self,
        request: Request<legacy::UnlockRequest>,
    ) -> Result<Response<legacy::UnlockResponse>, Status> {
        *locked(&self.0.legacy_unlocks) += 1;
        let request = request.into_inner();
        if let Some((path, status)) = &*locked(&self.0.legacy_unlocks_failing)
            && path.as_ref().is_none_or(|path| {
                request
                    .resources
                    .iter()
                    .any(|resource| resource.description == *path)
            })
        {
            return Err(status.clone());
        }
        if let Some(status) = locked(&self.0.legacy_unlock_failing_once).take() {
            return Err(status);
        }
        let mut held = locked(&self.0.legacy_held);
        let resources = request
            .resources
            .into_iter()
            .filter(|resource| held.remove(&resource.description))
            .collect::<Vec<_>>();
        if resources.is_empty() {
            return Err(Status::not_found("none of the resources has a lock"));
        }
        if let Some(status) = locked(&self.0.legacy_unlock_answer_lost).take() {
            return Err(status);
        }
        Ok(Response::new(legacy::UnlockResponse { resources }))
    }

    async fn admin_lock(
        &self,
        request: Request<legacy::AdminLockRequest>,
    ) -> Result<Response<legacy::AdminLockResponse>, Status> {
        let legacy::AdminLockRequest { resources, owner } = request.into_inner();
        locked(&self.0.legacy_owners).push(owner.clone());
        let mut held = locked(&self.0.legacy_held);
        let locks = resources
            .into_iter()
            .filter(|resource| held.insert(resource.description.clone()))
            .map(|resource| legacy::Lock {
                resource: Some(resource),
                owner: owner.clone(),
                locked_at: None,
            })
            .collect();
        Ok(Response::new(legacy::AdminLockResponse { locks }))
    }
}
