// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The transactions of an acquisition through the causal lock service: one or more in each
//! repository that owns a file it names, taken one at a time.
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use lore_base::cancellation::no_cancel;
use lore_base::cancellation::unless_cancelled;
use lore_error_set::prelude::*;
use lore_proto::lore::lock::v1;
use lore_proto::lore::lock::v1::acquire_request;
use lore_proto::lore::lock::v1::acquire_response;
use lore_transport::CausalLockError;
use lore_transport::Lock;
use lore_transport::ProtocolError;
use lore_transport::grpc::causal_lock_client::AcquireFailure;
use lore_transport::grpc::causal_lock_client::AcquireResponses;
use lore_transport::grpc::causal_lock_client::AcquireStream;
use lore_transport::grpc::grpc_retry;

use super::FileIds;
use super::OwnLocks;
use super::entry_of;
use super::moves::check_source_scope;
use super::route::LockEntry;
use super::route::OwningRepository;
use super::status_requests;
use crate::lock::file::acquire::LoreLockFileNotAcquiredReason;
use crate::lore::BranchId;
use crate::lore::RepositoryId;
use crate::lore_debug;

/// What an acquisition asks for, whose locks it takes, and what it does with a part that has a
/// denied entry.
#[derive(Clone, Debug, Default)]
pub struct AcquirePolicy {
    /// Confirm the granted entries of every part, whatever was denied, and run every part, rather
    /// than cancel a part with a denied entry and stop.
    pub partial: bool,
    /// Ask for entries the caught-up check finds indeterminate to be granted.
    pub override_indeterminate: bool,
    /// The id of the user the locks are held for, empty for the caller. A lock that moves keeps the
    /// caller, whoever this names.
    pub owner: String,
    /// The branch the locks are acquired for in the command's repository, and in each linked
    /// repository whose links all follow it: named as the command named it, and by an empty name
    /// where it is the branch the instance is on.
    pub branch: NamedBranch,
    /// The branch of the command's repository whose locks for the caller move to `branch`, where
    /// the command names one.
    pub from: Option<NamedBranch>,
    /// Take no new lock (`Open.moves_only`): each entry is a lock `from` held when the client listed
    /// them, and one that ended since is reported as not moved.
    pub moves_only: bool,
    /// The command's repository, whose branch `from` is.
    pub repository: RepositoryId,
    /// Which locks are the caller's own: a denial names the command that moves one, and a lock the
    /// branch holds for another user after a confirm that failed or got no answer isn't the
    /// acquisition's.
    pub own: OwnLocks,
}

/// A branch, with the name a message gives it.
#[derive(Clone, Debug, Default)]
pub struct NamedBranch {
    pub id: BranchId,
    pub name: String,
}

impl AcquirePolicy {
    /// The user each lock the acquisition reserves is held for: `owner`, or else the caller. None
    /// where any user's lock is the acquisition's, as on a server that records every caller as one
    /// user.
    fn holder(&self) -> Option<&str> {
        if self.owner.is_empty() {
            self.own.recorded()
        } else {
            Some(&self.owner)
        }
    }

    /// The branch of the repository of `route` whose locks move there: `from`, whose ID the branch
    /// of a linked repository made with it shares, where the links on the way follow the command's
    /// branch. A link to a branch of its own keeps it whatever branch its parent is on, so no lock
    /// behind it changes branch, and it has none.
    pub fn source(&self, route: &OwningRepository) -> Option<&NamedBranch> {
        self.from
            .as_ref()
            .filter(|_| route.branch == self.branch.id)
    }

    /// Whether the lock `denied`, a denial in `route` for contention, names is one the caller can
    /// move to the acquiring branch: held for the caller on another branch than the one the
    /// acquisition already moves locks from. The original lock service's locks, which don't move,
    /// deny an acquisition in the same words, so asking to move one answers contention again.
    pub fn can_move(&self, route: &OwningRepository, denied: &v1::EntryResult) -> bool {
        let holder = denied.holder.as_ref();
        !holder.is_empty()
            && route.branch == self.branch.id
            && holder != route.branch.data()
            && self
                .from
                .as_ref()
                .is_none_or(|from| holder != from.id.data())
            && self.own.holds(&denied.holder_owner)
    }
}

/// What became of the lock of a file an acquisition names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState {
    /// The file's part never opened, as the acquisition stopped before it.
    NotOpened,
    /// The acquisition took the lock.
    Acquired,
    /// The branch already held the lock in the session the acquisition asked for.
    AlreadyHeld,
    /// The acquisition didn't take the lock, or can't tell whether it did, for the reason given.
    NotAcquired(LoreLockFileNotAcquiredReason),
}

/// What an acquisition did in one repository.
#[derive(Clone, Debug, Default)]
pub struct RepositoryOutcome {
    /// What became of each entry's lock, in the route's order.
    pub states: Vec<FileState>,
    /// The last result the server sent for each entry it denied, or granted with a denial strict
    /// policy would have given, an off-protocol edit or an edit its move leaves unconcluded, by the
    /// entry's position in the route, in that order.
    pub noted: Vec<(usize, v1::EntryResult)>,
    /// How many of the locks acquired moved from another branch.
    pub moved: usize,
}

/// What an acquisition did: in each repository of its routes, in their order, and the failure
/// that stopped it, if one did.
#[derive(Debug, Default)]
pub struct Acquisition {
    pub repositories: Vec<RepositoryOutcome>,
    pub failure: Option<CausalLockError>,
}

/// Whether `result` grants its entry. An outcome the client doesn't know denies it.
pub fn granted(result: &v1::EntryResult) -> bool {
    result.outcome == v1::Outcome::Granted as i32
}

/// The reason a file whose result is `outcome`, a denial, isn't acquired. An outcome the client
/// doesn't know reads as contention.
pub fn outcome_reason(outcome: i32) -> LoreLockFileNotAcquiredReason {
    match v1::Outcome::try_from(outcome) {
        Ok(v1::Outcome::ChainBehind) => LoreLockFileNotAcquiredReason::ChainBehind,
        Ok(v1::Outcome::NotInBranch) => LoreLockFileNotAcquiredReason::NotInBranch,
        Ok(v1::Outcome::NotUnmergeable) => LoreLockFileNotAcquiredReason::NotUnmergeable,
        Ok(v1::Outcome::Indeterminate) => LoreLockFileNotAcquiredReason::Indeterminate,
        Ok(v1::Outcome::Contention | v1::Outcome::Granted) | Err(_) => {
            LoreLockFileNotAcquiredReason::Contention
        }
    }
}

/// Whether a report needs the whole of `result`: a denial, or a grant carrying a denial strict
/// policy would have given, an off-protocol edit or an edit its move leaves unconcluded.
fn needs_note(result: &v1::EntryResult) -> bool {
    !granted(result)
        || result.strict_outcome != v1::Outcome::Granted as i32
        || result.off_protocol.is_some()
        || result.source_unconcluded
}

/// What the server decided for one entry of a part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decided {
    /// No result yet.
    Undecided,
    /// Granted with a lock the transaction reserved, which its confirm takes.
    Reserved,
    /// Granted with a lock another branch holds, which the transaction's confirm moves.
    Moved,
    /// Granted as a lock the branch already held.
    AlreadyHeld,
    /// The result at this position of [`Decisions::noted`], one [`needs_note`] keeps whole.
    Noted(u32),
}

/// What the server decided for each entry of a part, in the part's order: a few bytes for each
/// entry, and the whole result only for one a report needs, so a part at the server's cap holds
/// little more than the entries themselves. A later result for an entry replaces its earlier one.
struct Decisions {
    entries: Vec<Decided>,
    noted: Vec<(usize, v1::EntryResult)>,
    undecided: usize,
}

impl Acquisition {
    /// An acquisition of `routes` that opened none of their parts.
    pub fn not_opened(routes: &[OwningRepository]) -> Self {
        Self {
            repositories: routes
                .iter()
                .map(|route| RepositoryOutcome {
                    states: vec![FileState::NotOpened; route.entries.len()],
                    ..Default::default()
                })
                .collect(),
            failure: None,
        }
    }
}

impl Decisions {
    /// No decision yet for any of `count` entries.
    fn new(count: usize) -> Self {
        Self {
            entries: vec![Decided::Undecided; count],
            noted: Vec::new(),
            undecided: count,
        }
    }

    /// Forgets every decision, for a part opened again.
    fn clear(&mut self) {
        self.entries.fill(Decided::Undecided);
        self.noted.clear();
        self.undecided = self.entries.len();
    }

    /// Records `result` for the entry of `entries` its file id names, replacing an earlier one,
    /// and answers whether `entries` names that file.
    fn record(&mut self, entries: &[LockEntry], result: v1::EntryResult) -> bool {
        let Some(at) = entry_of(entries, &result.file_id) else {
            return false;
        };
        self.set(at, result);
        true
    }

    /// Records `result` for the entry at `at`, replacing an earlier one.
    fn set(&mut self, at: usize, result: v1::EntryResult) {
        let previous = self.entries[at];
        if previous == Decided::Undecided {
            self.undecided -= 1;
        }
        self.entries[at] = if needs_note(&result) {
            if let Decided::Noted(index) = previous {
                self.noted[index as usize].1 = result;
                previous
            } else {
                self.noted.push((at, result));
                Decided::Noted(u32::try_from(self.noted.len() - 1).unwrap_or(u32::MAX))
            }
        } else if result.already_held {
            Decided::AlreadyHeld
        } else if result.moved {
            Decided::Moved
        } else {
            Decided::Reserved
        };
    }

    /// The whole result kept for the entry at `at`, where one is.
    fn result(&self, at: usize) -> Option<&v1::EntryResult> {
        match self.entries[at] {
            Decided::Noted(index) => self.noted.get(index as usize).map(|(_, result)| result),
            _ => None,
        }
    }

    /// Whether the entry at `at` is granted.
    fn granted(&self, at: usize) -> bool {
        match self.entries[at] {
            Decided::Undecided => false,
            Decided::Reserved | Decided::Moved | Decided::AlreadyHeld => true,
            Decided::Noted(_) => self.result(at).is_some_and(granted),
        }
    }

    /// Whether the entry at `at` is granted as a lock the branch already held.
    fn already_held(&self, at: usize) -> bool {
        match self.entries[at] {
            Decided::AlreadyHeld => true,
            Decided::Noted(_) => self
                .result(at)
                .is_some_and(|result| granted(result) && result.already_held),
            _ => false,
        }
    }

    /// Whether the entry at `at` is granted with a lock the transaction moves from another branch.
    fn moved(&self, at: usize) -> bool {
        match self.entries[at] {
            Decided::Moved => true,
            Decided::Noted(_) => self
                .result(at)
                .is_some_and(|result| granted(result) && result.moved),
            _ => false,
        }
    }

    /// Whether the entry at `at` is granted with a lock the transaction's confirm takes: one it
    /// reserved or moves.
    fn taking(&self, at: usize) -> bool {
        self.granted(at) && !self.already_held(at)
    }

    /// Whether every entry is granted.
    fn all_granted(&self) -> bool {
        (0..self.entries.len()).all(|at| self.granted(at))
    }

    /// Whether any entry is granted with a lock the transaction's confirm takes.
    fn any_taking(&self) -> bool {
        (0..self.entries.len()).any(|at| self.taking(at))
    }

    /// The whole results kept, each with its entry's position in the route, `start` being the
    /// part's first, in the part's order. A result kept for an entry a later result replaced is
    /// left out.
    fn into_noted(self, start: usize) -> impl Iterator<Item = (usize, v1::EntryResult)> {
        let entries = self.entries;
        let mut noted: Vec<(usize, v1::EntryResult)> = self
            .noted
            .into_iter()
            .enumerate()
            .filter(|(index, (at, _))| {
                entries[*at] == Decided::Noted(u32::try_from(*index).unwrap_or(u32::MAX))
            })
            .map(|(_, (at, result))| (start + at, result))
            .collect();
        noted.sort_unstable_by_key(|(at, _)| *at);
        noted.into_iter()
    }
}

/// How one part of a route ended.
enum PartEnd {
    /// Every file of the part is decided. `complete` where the part acquired or already held each,
    /// or, under [`AcquirePolicy::moves_only`], where a lock it didn't take had ended.
    Settled { complete: bool },
    /// The server refused the part at its cap on the entries of one stream, which it names, before
    /// deciding anything.
    Recut(u32),
    /// The part failed without deciding its files, which stops the acquisition.
    Failed(CausalLockError),
}

/// How the confirm of one part ended.
enum Confirmation {
    /// The server answered `Confirmed`, after naming in its `NotTaken` batches as many entries as
    /// its counts say.
    Confirmed,
    /// The confirm took nothing: the server refused it at a branch that moved, or the call ended
    /// before the client could send it.
    Refused(CausalLockError),
    /// The confirm failed or got no answer, so which locks it took is unknown.
    Unknown(CausalLockError),
}

/// Acquires the entries of `routes` as `policy` asks, on the lock service `lock_for` connects for
/// each route's repository, and answers what became of each entry.
///
/// The routes are taken one after another, in their order, and each route's entries, in file-id
/// order, in parts: first all of them in one transaction, declaring their count. A server whose cap
/// on the entries of one transaction is lower refuses at the open, naming its cap, and the entries
/// left are cut into consecutive parts of that size, each its own transaction, taken one at a time,
/// each confirmed before the next opens. Each transaction moves the locks the branch
/// [`AcquirePolicy::from`] names holds for the caller, in each repository where it has any to move.
/// A refusal that names a cap of zero, or one not below the size of the part it refused, fails the
/// part.
///
/// Under the default policy, a part with a denied entry is closed without confirming, which
/// cancels its reservations, and a part that leaves any file not acquired stops the acquisition,
/// except that under [`AcquirePolicy::moves_only`] a lock that ended before it moved stops nothing.
/// Under `partial`, each part confirms its grants and every part runs. A part that fails without
/// deciding its files stops the acquisition, whatever the policy: the stream fails, a throttle
/// outlasts the client's retries, or the server refuses the confirm at a branch that moved. Nothing
/// a confirmed part took is given back.
///
/// A cancel stops the acquisition while it connects to a repository's lock service, while it waits
/// to open a part again after the server throttled it, or while a part is opened or decided, and
/// closes that part without confirming. From a part's confirm until its
/// outcome is known, the acquisition takes no cancel.
pub async fn acquire_routed<L, F>(
    routes: &[OwningRepository],
    policy: &AcquirePolicy,
    lock_for: L,
) -> Acquisition
where
    L: Fn(RepositoryId) -> F,
    F: Future<Output = Result<Arc<dyn Lock>, ProtocolError>>,
{
    let mut acquisition = Acquisition::not_opened(routes);
    for (route, outcome) in routes.iter().zip(&mut acquisition.repositories) {
        let lock = match unless_cancelled(lock_for(route.repository.id)).await {
            Ok(Ok(lock)) => lock,
            Ok(Err(err)) => {
                acquisition.failure = Some(CausalLockError::from(err));
                break;
            }
            Err(cancelled) => {
                acquisition.failure = Some(CausalLockError::from(cancelled));
                break;
            }
        };
        match acquire_route(lock.as_ref(), route, policy, outcome).await {
            Ok(true) => {}
            Ok(false) => break,
            Err(err) => {
                acquisition.failure = Some(err);
                break;
            }
        }
    }
    acquisition
}

/// Acquires the entries of `route` on `lock` in parts, as [`acquire_routed`] describes, recording
/// each entry's state in `outcome`. Answers whether the acquisition goes on to the next route, and
/// fails with the failure of a part that stops it.
async fn acquire_route(
    lock: &dyn Lock,
    route: &OwningRepository,
    policy: &AcquirePolicy,
    outcome: &mut RepositoryOutcome,
) -> Result<bool, CausalLockError> {
    let mut start = 0;
    let mut cap = route.entries.len();
    while start < route.entries.len() {
        let end = route.entries.len().min(start + cap);
        match acquire_part(lock, route, start..end, policy, outcome).await {
            PartEnd::Settled { complete } => {
                if !complete && !policy.partial {
                    return Ok(false);
                }
                start = end;
            }
            PartEnd::Recut(refused) => {
                let refused = refused as usize;
                if refused == 0 || refused >= end - start {
                    outcome.states[start..end].fill(FileState::NotAcquired(
                        LoreLockFileNotAcquiredReason::Cancelled,
                    ));
                    return Err(AcquireFailure::EntryCap(refused as u32).into_error());
                }
                cap = refused;
            }
            PartEnd::Failed(err) => return Err(err),
        }
    }
    Ok(true)
}

/// Acquires the entries of `route` at `range` in one transaction on `lock`, retrying a part the
/// server throttles before its confirm while the client's retries last, and records each entry's
/// state in `outcome`, except where the server refuses the part at its cap.
async fn acquire_part(
    lock: &dyn Lock,
    route: &OwningRepository,
    range: Range<usize>,
    policy: &AcquirePolicy,
    outcome: &mut RepositoryOutcome,
) -> PartEnd {
    let entries = &route.entries[range.clone()];
    let ids = FileIds::of(entries.iter());
    let mut decisions = Decisions::new(entries.len());
    let mut stream = match open_retrying(lock, route, entries, &ids, policy, &mut decisions).await {
        Ok(stream) => stream,
        Err(AcquireFailure::EntryCap(cap)) => return PartEnd::Recut(cap),
        Err(AcquireFailure::Failed(failure)) => {
            record_settled(outcome, range.start, &decisions, |_| Some(false));
            note(outcome, range.start, decisions);
            return PartEnd::Failed(failure);
        }
    };
    if (!policy.partial && !decisions.all_granted()) || !decisions.any_taking() {
        stream.requests.close();
        record_settled(outcome, range.start, &decisions, |_| Some(false));
        let complete = decisions.all_granted();
        note(outcome, range.start, decisions);
        return PartEnd::Settled { complete };
    }
    let _confirming = no_cancel();
    let confirmation = confirm(
        &mut stream,
        entries,
        &mut decisions,
        &mut outcome.states[range.clone()],
    )
    .await;
    let end = match confirmation {
        Confirmation::Confirmed => {
            record_settled(outcome, range.start, &decisions, |_| Some(true));
            let lost = !policy.moves_only
                && outcome.states[range.clone()].iter().any(|state| {
                    matches!(state, FileState::NotAcquired(reason) if reason.is_reservation_lost())
                });
            PartEnd::Settled {
                complete: decisions.all_granted() && !lost,
            }
        }
        Confirmation::Refused(err) => {
            record_settled(outcome, range.start, &decisions, |_| Some(false));
            PartEnd::Failed(err)
        }
        Confirmation::Unknown(err) => {
            lore_debug!(
                "The confirm of an acquisition in repository {} failed or has no answer ({err}); \
                 reading back the locks it took",
                route.repository.id
            );
            let unsettled = policy
                .source(route)
                .filter(|_| err.is_disconnected() || err.is_unavailable())
                .map(|from| from.id);
            record_read_back(
                lock,
                route,
                range.start,
                &decisions,
                policy,
                unsettled,
                outcome,
            )
            .await;
            PartEnd::Failed(err)
        }
    };
    note(outcome, range.start, decisions);
    end
}

/// Records the entries of a part of `route` from position `start` after a confirm under `policy`
/// whose outcome is unknown, as [`record_settled`] does with the locks a `Status` read finds the
/// branch holding ([`held_after_confirm`]): each entry whose lock the confirm takes and that can't
/// be read is unknown, as is one that `unsettled` still holds.
async fn record_read_back(
    lock: &dyn Lock,
    route: &OwningRepository,
    start: usize,
    decisions: &Decisions,
    policy: &AcquirePolicy,
    unsettled: Option<BranchId>,
    outcome: &mut RepositoryOutcome,
) {
    let entries = &route.entries[start..start + decisions.entries.len()];
    match held_after_confirm(lock, route, entries, decisions, policy, unsettled).await {
        Ok(held) => record_settled(outcome, start, decisions, |at| held[at]),
        Err(err) => {
            lore_debug!(
                "Couldn't read back the locks a confirm in repository {} took: {err}",
                route.repository.id
            );
            record_settled(outcome, start, decisions, |_| None);
        }
    }
}

/// Records the entries of a part from position `start`, as `decisions` decided them: a denied
/// entry with its denial, an entry the branch already held as already held, an undecided entry as
/// cancelled with its part, and an entry whose lock the confirm takes as `held` says of its
/// position: acquired where the branch holds its lock, cancelled with its part where it doesn't,
/// and unknown where that couldn't be told. Such an entry the confirm's `NotTaken` batches marked
/// as not taken ([`mark_not_taken`]) keeps that mark, whatever `held` says.
fn record_settled(
    outcome: &mut RepositoryOutcome,
    start: usize,
    decisions: &Decisions,
    held: impl Fn(usize) -> Option<bool>,
) {
    let cancelled = FileState::NotAcquired(LoreLockFileNotAcquiredReason::Cancelled);
    for (at, state) in outcome.states[start..start + decisions.entries.len()]
        .iter_mut()
        .enumerate()
    {
        *state = if decisions.entries[at] == Decided::Undecided {
            cancelled
        } else if !decisions.granted(at) {
            let outcome = decisions.result(at).map_or(0, |result| result.outcome);
            FileState::NotAcquired(outcome_reason(outcome))
        } else if decisions.already_held(at) {
            FileState::AlreadyHeld
        } else if matches!(*state, FileState::NotAcquired(reason) if reason.is_reservation_lost()) {
            *state
        } else {
            match held(at) {
                Some(true) => FileState::Acquired,
                Some(false) => cancelled,
                None => FileState::NotAcquired(LoreLockFileNotAcquiredReason::Unknown),
            }
        };
    }
}

/// Marks, in `states`, the part's states in the order of `entries`, each entry that `file_ids`
/// names, from a `NotTaken` batch, as not acquired for `reason`, and answers how many ids
/// `file_ids` holds.
fn mark_not_taken(
    states: &mut [FileState],
    entries: &[LockEntry],
    file_ids: &[Bytes],
    reason: LoreLockFileNotAcquiredReason,
) -> usize {
    for at in file_ids
        .iter()
        .filter_map(|file_id| entry_of(entries, file_id))
    {
        states[at] = FileState::NotAcquired(reason);
    }
    file_ids.len()
}

/// Keeps, in `outcome`, the results of a part from position `start` that a report needs, those
/// `decisions` keeps whole, and counts the locks the part moved, once its states are recorded.
fn note(outcome: &mut RepositoryOutcome, start: usize, decisions: Decisions) {
    outcome.moved += outcome.states[start..start + decisions.entries.len()]
        .iter()
        .enumerate()
        .filter(|(at, state)| **state == FileState::Acquired && decisions.moved(*at))
        .count();
    outcome.noted.extend(decisions.into_noted(start));
}

/// Opens and decides a transaction for `entries` as [`open_and_decide`] does, opening it again,
/// each time deciding afresh, while the server throttles it and the client's retries last, and
/// once with no branch to move locks from where the repository lacks the one `policy` names there,
/// as a linked repository made or linked after that branch does: a branch it lacks holds no lock
/// to move. It opens so only where [`go_on_without`], boxed, a cold path, says it can: not where the
/// branches of the command's repository are in different scopes, which the server would have
/// refused, and never under [`AcquirePolicy::moves_only`]. A cancel while it opens or waits fails it
/// as cancelled. On a failure, `decisions` holds what the last attempt decided.
///
/// Not an `async fn`, which would hold a second copy of its arguments.
#[allow(clippy::manual_async_fn)]
fn open_retrying<'a>(
    lock: &'a dyn Lock,
    route: &'a OwningRepository,
    entries: &'a [LockEntry],
    ids: &'a FileIds,
    policy: &'a AcquirePolicy,
    decisions: &'a mut Decisions,
) -> impl Future<Output = Result<AcquireStream, AcquireFailure>> + 'a {
    async move {
        let mut retry = grpc_retry();
        let mut source = policy.source(route).map(|from| from.id);
        let mut lacking_source = None;
        loop {
            if let Some(check) = lacking_source.take() {
                check.await?;
            }
            let opened = open_and_decide(lock, route, entries, ids, policy, source, decisions);
            let err = match unless_cancelled(opened).await {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(AcquireFailure::Failed(err))) if source.is_some() && err.is_not_found() => {
                    lacking_source = source
                        .take()
                        .map(|from| Box::pin(go_on_without(from, route, policy, err)));
                    decisions.clear();
                    continue;
                }
                Ok(Err(AcquireFailure::Failed(err))) if err.is_slow_down() => err,
                Ok(Err(failure)) => return Err(failure),
                Err(cancelled) => return Err(CausalLockError::from(cancelled).into()),
            };
            match unless_cancelled(retry.wait()).await {
                Ok(true) => decisions.clear(),
                Ok(false) => return Err(err.into()),
                Err(cancelled) => return Err(CausalLockError::from(cancelled).into()),
            }
        }
    }
}

/// Whether a part of `route`, whose `Open` the server refused with `refused` for a branch the
/// repository lacks, can open again without `from`, the branch it named to move locks from. It fails
/// where the two branches of the command's repository are in different scopes
/// ([`check_source_scope`]), and otherwise with `refused` under [`AcquirePolicy::moves_only`], where
/// an acquisition without `from` would take new locks.
async fn go_on_without(
    from: BranchId,
    route: &OwningRepository,
    policy: &AcquirePolicy,
    refused: CausalLockError,
) -> Result<(), CausalLockError> {
    if route.repository.id == policy.repository {
        check_source_scope(&route.repository, route.branch, from)
            .await
            .forward_any::<CausalLockError>(
                "comparing the scope of the branch to move locks from",
            )?;
    }
    if policy.moves_only {
        return Err(refused);
    }
    Ok(())
}

/// Opens a transaction for `entries` of `route`, whose file ids are `ids`, on `lock`, declaring
/// their count, under `policy`, moving the locks `source` holds, and records the result of each in
/// `decisions`.
async fn open_and_decide(
    lock: &dyn Lock,
    route: &OwningRepository,
    entries: &[LockEntry],
    ids: &FileIds,
    policy: &AcquirePolicy,
    source: Option<BranchId>,
    decisions: &mut Decisions,
) -> Result<AcquireStream, AcquireFailure> {
    let mut stream = lock
        .acquire(v1::Open {
            branch: route.branch.into(),
            revision: Bytes::copy_from_slice(route.revision.as_ref()),
            override_indeterminate: policy.override_indeterminate,
            owner: policy.owner.clone(),
            branch_from: source.map_or_default(Bytes::from),
            entry_count: u32::try_from(entries.len()).unwrap_or(0),
            moves_only: policy.moves_only,
        })
        .await?;
    decide(&mut stream, entries, ids, decisions).await?;
    Ok(stream)
}

/// Sends `entries`, whose file ids are `ids`, on `stream`, in their order, then `EndOfEntries`,
/// while it records the server's answers in `decisions`, until every entry has a result: the
/// transaction's `Opened` first, then the results. On a failure, `decisions` holds what the server
/// answered before it.
///
/// Sending and reading go on together, each message built once the queue has room for it: the
/// server reads entries only as fast as the client reads their results.
async fn decide(
    stream: &mut AcquireStream,
    entries: &[LockEntry],
    ids: &FileIds,
    decisions: &mut Decisions,
) -> Result<(), AcquireFailure> {
    match stream.responses.next().await? {
        Some(acquire_response::Msg::Opened(_)) => {}
        _ => {
            return Err(AcquireFailure::Failed(CausalLockError::internal(
                "the lock service answered an acquisition with no transaction",
            )));
        }
    }
    let mut sent = 0;
    while sent <= entries.len() || decisions.undecided > 0 {
        if sent > entries.len() {
            let message = stream.responses.next().await?;
            record(message, entries, decisions)?;
            continue;
        }
        let sending_closed = tokio::select! {
            biased;
            message = stream.responses.next() => {
                record(message?, entries, decisions)?;
                false
            }
            permit = stream.requests.reserve() => match permit {
                Ok(permit) => {
                    permit.send(match entries.get(sent) {
                        Some(entry) => acquire_request::Msg::Entry(v1::Entry {
                            file_id: ids.get(sent),
                            node_id: entry.node_id,
                        }),
                        None => acquire_request::Msg::EndOfEntries(v1::EndOfEntries {}),
                    });
                    sent += 1;
                    false
                }
                Err(_closed) => true,
            },
        };
        if sending_closed {
            return Err(drain_failed(&mut stream.responses, entries, decisions).await);
        }
    }
    Ok(())
}

/// Records `message`, which the server sent while entries are being decided, in `decisions`.
fn record(
    message: Option<acquire_response::Msg>,
    entries: &[LockEntry],
    decisions: &mut Decisions,
) -> Result<(), AcquireFailure> {
    let Some(acquire_response::Msg::Result(result)) = message else {
        return Err(AcquireFailure::Failed(match message {
            None => CausalLockError::from(lore_base::error::Disconnected),
            Some(_) => CausalLockError::internal(
                "the lock service answered out of order while entries were being decided",
            ),
        }));
    };
    if !decisions.record(entries, result) {
        return Err(AcquireFailure::Failed(CausalLockError::internal(
            "the lock service answered for a file the acquisition didn't name",
        )));
    }
    Ok(())
}

/// The failure that ended the call `responses` belongs to, once a send on it failed: the one the
/// server answered with, or `Disconnected` where it answered none. Each result it reads first is
/// recorded in `decisions`.
async fn drain_failed(
    responses: &mut AcquireResponses,
    entries: &[LockEntry],
    decisions: &mut Decisions,
) -> AcquireFailure {
    loop {
        match responses.next().await {
            Ok(Some(acquire_response::Msg::Result(result))) => {
                decisions.record(entries, result);
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                return AcquireFailure::Failed(CausalLockError::from(
                    lore_base::error::Disconnected,
                ));
            }
            Err(err) => return err,
        }
    }
}

/// Confirms the transaction of `stream`, whose entries are `entries`. A result that arrives before
/// `Confirmed` replaces the entry's earlier one in `decisions`, and each entry a `NotTaken` batch
/// names is marked in `states`, the part's states in the order of `entries`, as not taken
/// ([`mark_not_taken`]). A `Confirmed` whose counts differ from the ids the batches named leaves
/// what the confirm took unknown, as a broken stream does. A call that ended before `Confirm` could
/// be sent took nothing.
async fn confirm(
    stream: &mut AcquireStream,
    entries: &[LockEntry],
    decisions: &mut Decisions,
    states: &mut [FileState],
) -> Confirmation {
    if stream
        .requests
        .send(acquire_request::Msg::Confirm(v1::Confirm {}))
        .await
        .is_err()
    {
        return Confirmation::Refused(
            drain_failed(&mut stream.responses, entries, decisions)
                .await
                .into_error(),
        );
    }
    let mut not_confirmed = 0;
    let mut not_moved = 0;
    loop {
        match stream.responses.next().await {
            Ok(Some(acquire_response::Msg::NotTaken(not_taken))) => {
                not_confirmed += mark_not_taken(
                    states,
                    entries,
                    &not_taken.not_confirmed,
                    LoreLockFileNotAcquiredReason::NotConfirmed,
                );
                not_moved += mark_not_taken(
                    states,
                    entries,
                    &not_taken.not_moved,
                    LoreLockFileNotAcquiredReason::NotMoved,
                );
            }
            Ok(Some(acquire_response::Msg::Confirmed(confirmed))) => {
                if confirmed.not_confirmed_count as usize != not_confirmed
                    || confirmed.not_moved_count as usize != not_moved
                {
                    return Confirmation::Unknown(CausalLockError::internal(format!(
                        "the lock service counted {} files not confirmed and {} not moved at its \
                         confirm, and named {not_confirmed} and {not_moved}",
                        confirmed.not_confirmed_count, confirmed.not_moved_count
                    )));
                }
                return Confirmation::Confirmed;
            }
            Ok(Some(acquire_response::Msg::Result(result))) => {
                decisions.record(entries, result);
            }
            Ok(Some(acquire_response::Msg::Opened(_))) => {
                return Confirmation::Unknown(CausalLockError::internal(
                    "the lock service opened a transaction again at its confirm",
                ));
            }
            Ok(None) => {
                return Confirmation::Unknown(CausalLockError::from(
                    lore_base::error::Disconnected,
                ));
            }
            Err(err) => return confirm_failed(err),
        }
    }
}

/// How a confirm that failed with `failure` ended: refused where the branch moved on a file whose
/// lock the transaction takes, which takes nothing, and unknown otherwise.
fn confirm_failed(failure: AcquireFailure) -> Confirmation {
    let err = failure.into_error();
    if err.is_branch_advanced() {
        Confirmation::Refused(err)
    } else {
        Confirmation::Unknown(err)
    }
}

/// Whether the branch of `route` holds the lock of each of `entries` after a confirm that failed or
/// got no answer, as one `Status` stream over the files whose locks `decisions` says the confirm
/// takes reports it: a lock the confirm reserved as [`held_for`] says of the user `policy` holds
/// locks for, and one it moves as [`moved_to`] says of the caller, whom a move keeps. `unsettled` is
/// the branch the locks move from where the confirm isn't known to have ended, as where the
/// connection was lost or the server's lock store was unavailable.
async fn held_after_confirm(
    lock: &dyn Lock,
    route: &OwningRepository,
    entries: &[LockEntry],
    decisions: &Decisions,
    policy: &AcquirePolicy,
    unsettled: Option<BranchId>,
) -> Result<Vec<Option<bool>>, CausalLockError> {
    let files = status_requests(
        route.scope,
        FileIds::of(entries.iter())
            .iter()
            .enumerate()
            .filter(|(at, _)| decisions.taking(*at))
            .map(|(_, file_id)| file_id),
    );
    let statuses = lock.causal_status(&files).await?;
    let branch: [u8; 16] = route.branch.into();
    let mut held = vec![Some(false); entries.len()];
    for status in statuses {
        if let Some(at) = entry_of(entries, &status.file_id) {
            held[at] = if decisions.moved(at) {
                moved_to(&status, &branch, unsettled, policy.own.recorded())
            } else {
                held_for(&status, &branch, policy.holder())
            };
        }
    }
    Ok(held)
}

/// Whether `status` says the lock a confirm moves came to `branch`, for `caller` where given: as
/// [`held_for`] says, except that it is unknown (`None`) where `unsettled`, the branch the lock
/// moves from where the confirm isn't known to have ended, still holds it: the server carries on
/// with a confirm whose client left, and a write an unavailable lock store didn't answer may land.
fn moved_to(
    status: &v1::StatusResponse,
    branch: &[u8; 16],
    unsettled: Option<BranchId>,
    caller: Option<&str>,
) -> Option<bool> {
    if unsettled.is_some_and(|from| status.holder.as_ref() == from.data()) {
        return None;
    }
    held_for(status, branch, caller)
}

/// Whether `status` says `branch` holds its file's lock for `holder`, where given: held where the
/// branch holds it confirmed, unknown (`None`) where the branch still holds the reservation
/// unconfirmed, as the confirm may yet land, or where `holder` is empty, naming no user to compare,
/// and not held where another branch or another user holds it, or nobody does.
fn held_for(status: &v1::StatusResponse, branch: &[u8; 16], holder: Option<&str>) -> Option<bool> {
    if status.holder.as_ref() != branch {
        return Some(false);
    }
    match holder {
        Some("") => None,
        Some(holder) if status.holder_owner != holder => Some(false),
        _ => status.confirmed.then_some(true),
    }
}
