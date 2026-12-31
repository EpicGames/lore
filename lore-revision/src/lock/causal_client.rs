// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The lock commands through the causal lock service, `lore.lock.v1`, which a client uses where
//! the server says it serves it, and the choice between it and the original lock service.
use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use lore_base::types::Context;
use lore_error_set::prelude::*;
use lore_proto::lore::lock::v1;
use lore_transport::Connection;
use lore_transport::EnvironmentConfig;
use lore_transport::grpc::causal_lock_client::REQUEST_FILES;

use crate::errors::*;
use crate::event;
use crate::event::LoreErrorCode;
use crate::interface::LoreString;
use crate::lock::UNAUTHENTICATED_USER;
use crate::lock::file::acquire::AcquireError;
use crate::lock::file::acquire::LoreLockFileAcquireBeginEventData;
use crate::lock::file::acquire::LoreLockFileAcquireEventData;
use crate::lock::file::acquire::LoreLockFileNotAcquiredEventData;
use crate::lock::file::acquire::LoreLockFileNotAcquiredReason;
use crate::lock::file::query::LoreLockFileQueryBeginEventData;
use crate::lock::file::query::LoreLockFileQueryEventData;
use crate::lock::file::release::LoreLockFileReleaseBeginEventData;
use crate::lock::file::release::LoreLockFileReleaseEventData;
use crate::lock::file::renew::LoreLockFileNotRenewedEventData;
use crate::lock::file::renew::LoreLockFileRenewBeginEventData;
use crate::lock::file::renew::LoreLockFileRenewEventData;
use crate::lock::file::status::LoreLockFileStatusBeginEventData;
use crate::lock::file::status::LoreLockFileStatusEventData;
use crate::lore::BranchId;
use crate::lore::execution_context;
use crate::lore_debug;
use crate::lore_error;
use crate::lore_info;
use crate::lore_warn;
use crate::node::BLOCK_NODE_COUNT;
use crate::node::NodeID;
use crate::path::emit_path_ignore;
use crate::repository::RepositoryContext;
use crate::runtime::check_cancelled;
use crate::scope::ScopeId;
use crate::state::State;
use crate::state::StateError;
use crate::util::path::RelativePath;

pub mod acquisition;
pub mod denial;
pub mod moves;
pub mod route;

use acquisition::AcquirePolicy;
use acquisition::Acquisition;
use acquisition::FileState;
use acquisition::RepositoryOutcome;
use acquisition::acquire_routed;
use acquisition::granted;
use denial::DenialReads;
use route::Routes;

/// The lock service a command's lock requests go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockSurface {
    /// The causal lock service, `lore.lock.v1`.
    Causal,
    /// The original lock service, `urc.lock`.
    Original,
}

/// The lock service the requests of a command go to, on a server whose environment is
/// `environment`: the causal one where it says it serves it, else the original one.
///
/// Choosing the original one warns that the locks the command takes or reports have no causal
/// protection, so a command calls this once and passes the choice to what it shares with other
/// commands.
pub fn lock_surface(environment: &EnvironmentConfig) -> LockSurface {
    if environment.causal_locks() {
        return LockSurface::Causal;
    }
    lore_warn!("{ORIGINAL_LOCK_SERVICE_WARNING}");
    LockSurface::Original
}

/// The warning [`lock_surface`] gives where it chooses the original lock service.
pub const ORIGINAL_LOCK_SERVICE_WARNING: &str = "The server doesn't serve causal locks, so this \
     command uses the original lock service, whose locks aren't checked against the file's chain \
     latest";

/// The error an acquisition fails with for the denial `reason`, carrying `message`. A reason that
/// names no denial reads as contention.
fn denial_error(reason: LoreLockFileNotAcquiredReason, message: String) -> AcquireError {
    match reason {
        LoreLockFileNotAcquiredReason::ChainBehind => LockChainBehind { denial: message }.into(),
        LoreLockFileNotAcquiredReason::Indeterminate => {
            LockIndeterminate { denial: message }.into()
        }
        LoreLockFileNotAcquiredReason::NotInBranch => FileNotFound { resource: message }.into(),
        LoreLockFileNotAcquiredReason::NotUnmergeable => {
            InvalidArguments { reason: message }.into()
        }
        _ => LockContention { denial: message }.into(),
    }
}

/// What reading the paths a lock command names can fail with.
#[error_set]
pub enum LockPathError {
    InvalidArguments,
    InvalidPath,
}

/// The paths of `paths`, user paths, as paths of the instance of `repository`.
pub fn relative_paths(
    repository: &Arc<RepositoryContext>,
    paths: &[LoreString],
) -> Result<Vec<RelativePath>, LockPathError> {
    let root = repository.require_path()?;
    paths
        .iter()
        .map(|path| {
            RelativePath::new_from_user_path(root, path.as_str())
                .forward_with::<LockPathError, _>(|| format!("Invalid path: {}", path.as_str()))
        })
        .collect()
}

/// The committed revision of the instance of `repository`, which the causal lock service resolves
/// entries against, and the branch the instance is on.
pub async fn committed_tree(
    repository: &Arc<RepositoryContext>,
) -> Result<(Arc<State>, BranchId), StateError> {
    let (revision, branch) = crate::instance::load_current_anchor(repository)
        .await
        .forward::<StateError>("reading the revision the instance is on")?;
    Ok((
        State::deserialize(repository.clone(), revision).await?,
        branch,
    ))
}

/// The requests of one `Status` stream that ask about each of `file_ids` in `scope`, as few as
/// [`REQUEST_FILES`] allows, each naming `scope`, 16 bytes a request, as one stream reads one scope
/// and a server may read the scope of each request.
pub fn status_requests(
    scope: ScopeId,
    file_ids: impl Iterator<Item = Bytes>,
) -> Vec<v1::StatusRequest> {
    let scope_id: Bytes = scope.into();
    let (fewest, most) = file_ids.size_hint();
    let mut requests = Vec::with_capacity(most.unwrap_or(fewest).div_ceil(REQUEST_FILES));
    let mut file_ids = file_ids.peekable();
    while file_ids.peek().is_some() {
        requests.push(v1::StatusRequest {
            scope_id: scope_id.clone(),
            file_ids: file_ids.by_ref().take(REQUEST_FILES).collect(),
        });
    }
    requests
}

/// The position in `entries`, in file-id order, of the entry of `file_id`.
pub fn entry_of(entries: &[route::LockEntry], file_id: &[u8]) -> Option<usize> {
    entries
        .binary_search_by(|entry| entry.file_id.as_ref().cmp(file_id))
        .ok()
}

/// The file ids of a run of entries in one buffer, so that each id a request carries is a slice of
/// it, which allocates nothing, rather than an allocation of its own.
pub struct FileIds(Bytes);

impl FileIds {
    /// The file ids of `entries`, in their order, at one allocation.
    pub fn of<'a>(entries: impl ExactSizeIterator<Item = &'a route::LockEntry>) -> Self {
        let mut ids = Vec::with_capacity(entries.len() * size_of::<Context>());
        for entry in entries {
            ids.extend_from_slice(entry.file_id.as_ref());
        }
        Self(Bytes::from(ids))
    }

    /// The id at position `at`.
    pub fn get(&self, at: usize) -> Bytes {
        let start = at * size_of::<Context>();
        self.0.slice(start..start + size_of::<Context>())
    }

    /// Each id, in order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Bytes> + '_ {
        (0..self.0.len() / size_of::<Context>()).map(|at| self.get(at))
    }
}

/// Acquires the locks of `routes` for their branches under `policy`, on the lock service
/// `lock_for` connects for each repository ([`acquire_routed`]), and reports every file through
/// one event: acquired and already held through `LockFileAcquireBegin` and `LockFileAcquire`, in
/// path order, and each file not acquired, or whose lock is unknown, through `LockFileNotAcquired`,
/// in the order the acquisition takes them. Logs the message of each denial but the one it fails
/// with, warns of each grant strict policy would deny, each off-protocol edit a grant carries and
/// each edit a moved lock leaves unconcluded, and says how many locks moved.
///
/// A path the client found no entry for, in `routes.no_entry`, is a denial the client decides
/// first: under the default policy, it stops the acquisition before any request. The acquisition
/// fails with the failure that stopped it, if one did, and otherwise with its first denial in the
/// order it takes files, where a grant whose lock the confirm didn't take counts as contention.
pub async fn acquire<L, F>(
    routes: &Routes,
    policy: &AcquirePolicy,
    lock_for: L,
) -> Result<(), AcquireError>
where
    L: Fn(crate::lore::RepositoryId) -> F,
    F: Future<Output = Result<Arc<dyn lore_transport::Lock>, lore_transport::ProtocolError>>,
{
    let acquisition = if routes.no_entry.is_empty() || policy.partial {
        acquire_routed(&routes.repositories, policy, lock_for).await
    } else {
        Acquisition::not_opened(&routes.repositories)
    };
    let mut denials = unrouted(routes);
    let mut reads = DenialReads::default();
    for (route, outcome) in routes.repositories.iter().zip(&acquisition.repositories) {
        report_noted(&mut reads, policy, route, outcome, &mut denials).await;
    }
    let moved: usize = acquisition
        .repositories
        .iter()
        .map(|outcome| outcome.moved)
        .sum();
    if let Some(from) = policy.from.as_ref().filter(|_| moved > 0) {
        lore_info!("Moved {moved} lock(s) from branch {}", from.name);
    }
    let result = acquisition_result(acquisition.failure, denials);
    let stopped = match &result {
        Ok(()) => LoreErrorCode::None,
        Err(err) => LoreErrorCode::from_ffi_code(err.ffi_code()),
    };
    emit_acquisition(routes, &acquisition.repositories, stopped);
    result
}

/// The denial, with its message, of each path of `routes` the client found no entry for.
fn unrouted(routes: &Routes) -> Vec<(LoreLockFileNotAcquiredReason, String)> {
    routes
        .no_entry
        .iter()
        .map(|(path, why)| {
            (
                LoreLockFileNotAcquiredReason::NotInBranch,
                denial::no_entry_message(path, why),
            )
        })
        .collect()
}

/// What an acquisition of `routes` fails with for the paths the client found no entry for, as
/// [`acquisition_result`] says, whatever the server decides of the others.
pub fn unrouted_result(routes: &Routes) -> Result<(), AcquireError> {
    acquisition_result(None, unrouted(routes))
}

/// What an acquisition that `failure` stopped, if one did, and whose denials are `denials`, in the
/// order it took their files, fails with: the failure, or else the first denial, carrying its
/// message. Logs the message of every other denial.
fn acquisition_result(
    failure: Option<lore_transport::CausalLockError>,
    denials: Vec<(LoreLockFileNotAcquiredReason, String)>,
) -> Result<(), AcquireError> {
    let mut denials = denials.into_iter();
    let first = if failure.is_some() {
        None
    } else {
        denials.next()
    };
    for (_, message) in denials {
        lore_error!("{message}");
    }
    if let Some(err) = failure {
        return Err(err.forward::<AcquireError>("acquiring the locks"));
    }
    match first {
        None => Ok(()),
        Some((reason, message)) => Err(denial_error(reason, message)),
    }
}

/// Adds the denial of each file of `route` that `outcome` didn't acquire for a denial to
/// `denials`, in the route's order, with its message, which names the command that moves a lock the
/// caller holds on another branch ([`AcquirePolicy::can_move`]), and warns of each grant as
/// [`warn_of_grant`] does. Reads what the messages and warnings name first, together
/// ([`DenialReads::read_all`]).
async fn report_noted(
    reads: &mut DenialReads,
    policy: &AcquirePolicy,
    route: &route::OwningRepository,
    outcome: &RepositoryOutcome,
    denials: &mut Vec<(LoreLockFileNotAcquiredReason, String)>,
) {
    reads
        .read_all(&route.repository, noted_reads(route, outcome))
        .await;
    for (entry, noted) in noted(route, outcome) {
        match noted {
            Noted::Lost(reason) => {
                denials.push((reason, denial::not_confirmed_message(&entry.path, reason)));
            }
            Noted::Denied(reason, result) => {
                let mut message = denial::denial_message(
                    reads,
                    &route.repository,
                    route.scope,
                    &entry.path,
                    reason,
                    result,
                )
                .await;
                if reason == LoreLockFileNotAcquiredReason::Contention
                    && policy.can_move(route, result)
                {
                    let holder = BranchId::from(result.holder.as_ref());
                    let holder = reads.branch_name(&route.repository, holder).await;
                    message.push_str(&denial::move_suggestion(
                        &holder,
                        &policy.branch.name,
                        &entry.path,
                    ));
                }
                denials.push((reason, message));
            }
            Noted::Granted(result) => {
                warn_of_grant(reads, policy, route, &entry.path, result).await;
            }
        }
    }
}

/// What [`report_noted`] reports of one entry.
enum Noted<'a> {
    /// A grant whose lock the confirm didn't take, for its reason.
    Lost(LoreLockFileNotAcquiredReason),
    /// A denial for its reason, as its result reports it.
    Denied(LoreLockFileNotAcquiredReason, &'a v1::EntryResult),
    /// A grant whose result [`warn_of_grant`] reads.
    Granted(&'a v1::EntryResult),
}

/// Each entry of `route` that [`report_noted`] reports, with what it reports of it, in the
/// route's order.
fn noted<'a>(
    route: &'a route::OwningRepository,
    outcome: &'a RepositoryOutcome,
) -> impl Iterator<Item = (&'a route::LockEntry, Noted<'a>)> {
    reported(route, outcome).filter_map(|(entry, state, result)| {
        let noted = match (state, result) {
            (FileState::NotAcquired(reason), _) if reason.is_reservation_lost() => {
                Noted::Lost(*reason)
            }
            (FileState::NotAcquired(reason), Some(result)) if !granted(result) => {
                Noted::Denied(*reason, result)
            }
            (FileState::Acquired | FileState::AlreadyHeld, Some(result)) => Noted::Granted(result),
            _ => return None,
        };
        Some((entry, noted))
    })
}

/// The reads that [`report_noted`]'s messages and warnings for `route` in `outcome` make, as
/// [`denial::reads_for`] gives them: one list a route, allocated only where an entry needs a read.
fn noted_reads(route: &route::OwningRepository, outcome: &RepositoryOutcome) -> Vec<denial::Read> {
    let mut wanted = Vec::new();
    for (_, noted) in noted(route, outcome) {
        match noted {
            Noted::Lost(_) => {}
            Noted::Denied(reason, result) => {
                wanted.extend(
                    denial::reads_for(reason, result, route.scope)
                        .into_iter()
                        .flatten(),
                );
            }
            Noted::Granted(result) => {
                if result.strict_outcome != v1::Outcome::Granted as i32 {
                    let reason = acquisition::outcome_reason(result.strict_outcome);
                    wanted.extend(
                        denial::reads_for(reason, result, route.scope)
                            .into_iter()
                            .flatten(),
                    );
                }
                if let Some(off_protocol) = &result.off_protocol {
                    wanted.push(denial::Read::Branch(BranchId::from(
                        off_protocol.branch.as_ref(),
                    )));
                }
            }
        }
    }
    wanted
}

/// Each entry of `route`, with its state in `outcome` and the result `outcome` keeps whole for it,
/// where it keeps one, in the route's order.
fn reported<'a>(
    route: &'a route::OwningRepository,
    outcome: &'a RepositoryOutcome,
) -> impl Iterator<
    Item = (
        &'a route::LockEntry,
        &'a FileState,
        Option<&'a v1::EntryResult>,
    ),
> {
    let mut noted = outcome.noted.iter().peekable();
    route
        .entries
        .iter()
        .zip(&outcome.states)
        .enumerate()
        .map(move |(at, (entry, state))| {
            let result = noted
                .next_if(|(noted_at, _)| *noted_at == at)
                .map(|(_, result)| result);
            (entry, state, result)
        })
}

/// Warns of what the grant `result` of `path` in `route` carries: the denial strict policy would
/// have given, an off-protocol edit, and an edit the branch its lock moved from keeps unconcluded.
async fn warn_of_grant(
    reads: &mut DenialReads,
    policy: &AcquirePolicy,
    route: &route::OwningRepository,
    path: &str,
    result: &v1::EntryResult,
) {
    if result.strict_outcome != v1::Outcome::Granted as i32 {
        let reason = acquisition::outcome_reason(result.strict_outcome);
        let denied =
            denial::why_denied(reads, &route.repository, route.scope, path, reason, result).await;
        lore_warn!(
            "Lock on {path} acquired under advisory chain enforcement; strict enforcement would \
             deny it: {denied}"
        );
    }
    if let Some(off_protocol) = &result.off_protocol {
        let branch = reads
            .branch_name(
                &route.repository,
                BranchId::from(off_protocol.branch.as_ref()),
            )
            .await;
        lore_warn!(
            "The chain latest of {path} records an edit pushed without its lock, in revision {} on \
             branch {branch}",
            crate::lore::Hash::from(off_protocol.revision.as_ref()),
        );
    }
    if let Some(from) = policy.source(route).filter(|_| result.source_unconcluded) {
        lore_warn!(
            "The lock on {path} moved, and branch {} keeps an edit to it that neither the chain \
             latest nor the branch it moved to holds; nothing stops another branch from \
             concluding an edit of its own over it",
            from.name
        );
    }
}

/// Reports each file of `routes`, none of which was asked for, as not acquired: `err` stopped the
/// acquisition before it opened. Logs the denial of each path the client found no entry for.
pub fn report_not_opened(routes: &Routes, err: &AcquireError) {
    for (_, message) in unrouted(routes) {
        lore_error!("{message}");
    }
    emit_acquisition(
        routes,
        &Acquisition::not_opened(&routes.repositories).repositories,
        LoreErrorCode::from_ffi_code(err.ffi_code()),
    );
}

/// Sends the event of each file of `routes`, whose states `outcomes` holds: the acquired, then the
/// already held, each group in path order, then each file not acquired or unknown, the files the
/// client found no entry for first. `stopped` is the code the acquisition fails with, which a file
/// cancelled with its part, one never opened and one whose lock is unknown report.
fn emit_acquisition(routes: &Routes, outcomes: &[RepositoryOutcome], stopped: LoreErrorCode) {
    for already_held in [false, true] {
        let wanted = if already_held {
            FileState::AlreadyHeld
        } else {
            FileState::Acquired
        };
        let mut paths: Vec<&str> = routes
            .repositories
            .iter()
            .zip(outcomes)
            .flat_map(|(route, outcome)| route.entries.iter().zip(&outcome.states))
            .filter(|(_, state)| **state == wanted)
            .map(|(entry, _)| entry.path.as_str())
            .collect();
        if paths.is_empty() {
            continue;
        }
        paths.sort_unstable();
        event::LoreEvent::LockFileAcquireBegin(LoreLockFileAcquireBeginEventData {
            count: paths.len() as u64,
            ignored: u8::from(already_held),
        })
        .send();
        for path in paths {
            event::LoreEvent::LockFileAcquire(LoreLockFileAcquireEventData { path: path.into() })
                .send();
        }
    }
    for (path, _) in &routes.no_entry {
        not_acquired_event(
            path,
            LoreLockFileNotAcquiredReason::NotInBranch,
            None,
            stopped,
        )
        .send();
    }
    for (route, outcome) in routes.repositories.iter().zip(outcomes) {
        for (entry, state, result) in reported(route, outcome) {
            let reason = match state {
                FileState::Acquired | FileState::AlreadyHeld => continue,
                FileState::NotOpened => LoreLockFileNotAcquiredReason::NotOpened,
                FileState::NotAcquired(reason) => *reason,
            };
            not_acquired_event(&entry.path, reason, result, stopped).send();
        }
    }
}

/// The event of `path`, not acquired for `reason`, with the payload of `result`, the server's
/// denial, where it has one. `stopped` is the code a reason that names no denial reports.
pub(crate) fn not_acquired_event(
    path: &str,
    reason: LoreLockFileNotAcquiredReason,
    result: Option<&v1::EntryResult>,
    stopped: LoreErrorCode,
) -> event::LoreEvent {
    let mut data = LoreLockFileNotAcquiredEventData {
        path: path.into(),
        error_code: reason.error_code().unwrap_or(stopped),
        reason: reason as u8,
        holder_branch: BranchId::default(),
        holder: LoreString::default(),
        latest: crate::lore::Hash::default(),
        scope: ScopeId::default(),
    };
    if let Some(result) = result.filter(|result| !granted(result)) {
        match reason {
            LoreLockFileNotAcquiredReason::Contention => {
                data.holder_branch = BranchId::from(result.holder.as_ref());
                data.holder = LoreString::from(&result.holder_owner);
            }
            LoreLockFileNotAcquiredReason::ChainBehind
            | LoreLockFileNotAcquiredReason::Indeterminate => {
                data.latest = crate::lore::Hash::from(result.latest.as_ref());
                data.scope = ScopeId::from(result.scope_id.as_ref());
            }
            _ => {}
        }
    }
    event::LoreEvent::LockFileNotAcquired(data)
}

/// Releases the locks each route of `routes` names that its branch holds for the caller, through
/// `Release` on `remote`, one repository after another ([`in_each_repository`]), and reports those
/// released ([`emit_released`]), where it didn't fail before it released any. With `owner`, it
/// reads the locks of each route first, through one `Status` stream, and asks for the release of
/// those the branch holds for that user alone, and for none where there is none.
pub async fn release(
    remote: &Arc<Connection>,
    routes: &Routes,
    owner: Option<&str>,
) -> Result<(), lore_transport::CausalLockError> {
    let done = in_each_repository(remote, false, routes, |lock, route| async move {
        let entries: Vec<v1::Entry> = if let Some(owner) = owner {
            match statuses(lock.as_ref(), route).await {
                Ok(statuses) => statuses
                    .into_iter()
                    .filter(|status| {
                        status.holder_owner == owner && status.holder == route.branch.as_ref()
                    })
                    .filter_map(|status| {
                        entry_of(&route.entries, &status.file_id).map(|at| v1::Entry {
                            file_id: status.file_id,
                            node_id: route.entries[at].node_id,
                        })
                    })
                    .collect(),
                Err(err) => return (Vec::new(), Err(err)),
            }
        } else {
            let ids = FileIds::of(route.entries.iter());
            let entries = route.entries.iter().enumerate();
            entries
                .map(|(at, entry)| v1::Entry {
                    file_id: ids.get(at),
                    node_id: entry.node_id,
                })
                .collect()
        };
        let mut paths = Vec::new();
        let result = release_held(
            lock.as_ref(),
            vec![(route.branch, entries)],
            &mut |file_id| {
                paths.extend(path_of(route, file_id));
            },
        )
        .await;
        (paths, result)
    })
    .await?;
    finish_release(done)
}

/// The caller's user id, the identity the execution context carries, by which a lock counts as the
/// caller's own, read with no call: none on a connection to `remote` without an authentication
/// address, whose server records every caller as one user, so that every lock counts as the
/// caller's own.
pub async fn caller_user(remote: &Connection) -> Option<String> {
    if remote.auth_url().is_empty() {
        return None;
    }
    Some(execution_context().user_id().await)
}

/// The users whose locks are the caller's own to move, renew or release, as the server names them.
#[derive(Clone, Debug, Default)]
pub struct OwnLocks {
    /// The user the requests to the server name, empty where they name none.
    pub user: String,
    /// Whether the server authenticates no caller, so that a lock held for
    /// [`UNAUTHENTICATED_USER`] is the caller's too. One held for another identity, which such a
    /// server took unsigned, isn't.
    pub unauthenticated: bool,
}

impl OwnLocks {
    /// The caller's own locks on `remote`, read with no call.
    pub fn of(remote: &Connection) -> Self {
        Self {
            user: remote.sent_identity(),
            unauthenticated: remote.auth_url().is_empty(),
        }
    }

    /// The user the server records the caller as, and `None` where it records every caller as one
    /// user.
    pub fn recorded(&self) -> Option<&str> {
        (!self.unauthenticated).then_some(self.user.as_str())
    }

    /// Whether `user` can name the caller alone: the user the requests name, or
    /// [`UNAUTHENTICATED_USER`] where it sends none. Unlike [`Self::holds`], it answers `false` for
    /// [`UNAUTHENTICATED_USER`] where the caller sends a user: a server that authenticates no
    /// caller may record the caller so, and one that trusts unsigned identities records others so.
    pub fn is_caller(&self, user: &str) -> bool {
        if self.user.is_empty() {
            user == UNAUTHENTICATED_USER
        } else {
            user == self.user
        }
    }

    /// Whether the server is known to record the caller as `user`. One that authenticates its
    /// callers records the user their requests name. One that doesn't can record a caller that
    /// sends a user as that user or as [`UNAUTHENTICATED_USER`], and records one that sends none,
    /// or [`UNAUTHENTICATED_USER`] itself, as [`UNAUTHENTICATED_USER`].
    pub fn is_recorded_as(&self, user: &str) -> bool {
        self.is_caller(user) && (!self.unauthenticated || user == UNAUTHENTICATED_USER)
    }

    /// Whether a lock held for `owner` is the caller's.
    pub fn holds(&self, owner: &str) -> bool {
        owner == self.user || (self.unauthenticated && owner == UNAUTHENTICATED_USER)
    }

    /// Keeps the caller's locks of `listed`, which the server listed together, each held for the
    /// user `owner` answers. One held for a named user shows that a server without authentication
    /// records its callers by the identities they send, so one held for [`UNAUTHENTICATED_USER`] is
    /// then the caller's only where the caller sent no identity, or sent `<unknown>` itself.
    pub fn retain_in<T>(&self, listed: &mut Vec<T>, owner: impl Fn(&T) -> &str) {
        let unnamed = |lock: &T| owner(lock) == UNAUTHENTICATED_USER;
        let unnamed_own = self.user.is_empty() || listed.iter().all(unnamed);
        listed.retain(|lock| owner(lock) == self.user || (unnamed_own && self.holds(owner(lock))));
    }

    /// The caller's locks that `branch` holds, as one `Query` on `lock` lists them: for the caller
    /// alone where the server authenticates its callers, and otherwise for every user, of which it
    /// keeps the caller's ([`Self::retain_in`]). A branch the server doesn't have holds none.
    pub async fn held_by(
        &self,
        lock: &dyn lore_transport::Lock,
        branch: BranchId,
    ) -> Result<Vec<v1::QueryResponse>, lore_transport::CausalLockError> {
        let request = v1::QueryRequest {
            branch: branch.into(),
            owner: self.recorded().unwrap_or_default().to_owned(),
            ..Default::default()
        };
        let mut held = match lock.causal_query(&request).await {
            Err(error) if error.is_not_found() => return Ok(Vec::new()),
            held => held?,
        };
        self.retain_in(&mut held, |lock| &lock.holder_owner);
        Ok(held)
    }
}

/// Releases the locks on the files each route of `routes` names, those held for `owner` where it is
/// given and whoever holds them otherwise, as one `Status` stream on `remote` reads them for the
/// route: those held for `caller` through `Release` on their holder branch, which needs only that
/// the caller holds them, and the others through `ForceRelease` in the route's scope, which needs
/// `Owner` or `Admin`. With no `caller`, every lock goes through `Release` ([`caller_user`]), sent
/// without an identity for the `owner` [`UNAUTHENTICATED_USER`], as whom a server without
/// authentication then records the caller. A file with no lock, or none held for `owner`, is left
/// alone. A lock of `caller`, or with `owner` any lock, that passes to another user between the
/// read and its release stays held, and the release report leaves it out. Releases and reports as
/// [`release`] does.
pub async fn force_release(
    remote: &Arc<Connection>,
    routes: &Routes,
    caller: Option<&str>,
    owner: Option<&str>,
) -> Result<(), lore_transport::CausalLockError> {
    let unnamed = caller.is_none()
        && owner == Some(UNAUTHENTICATED_USER)
        && !OwnLocks::of(remote).is_recorded_as(UNAUTHENTICATED_USER);
    let done = in_each_repository(remote, unnamed, routes, |lock, route| async move {
        let statuses = match statuses(lock.as_ref(), route).await {
            Ok(statuses) => statuses,
            Err(err) => return (Vec::new(), Err(err)),
        };
        let mut own: Vec<(BranchId, Vec<v1::Entry>)> = Vec::new();
        let mut others = Vec::new();
        for status in statuses {
            if status.holder.is_empty() || owner.is_some_and(|owner| status.holder_owner != owner) {
                continue;
            }
            let Some(at) = entry_of(&route.entries, &status.file_id) else {
                continue;
            };
            if caller.is_some_and(|caller| status.holder_owner != caller) {
                others.push(status.file_id);
                continue;
            }
            let branch = BranchId::from(status.holder.as_ref());
            let entry = v1::Entry {
                file_id: status.file_id,
                node_id: route.entries[at].node_id,
            };
            match own.iter_mut().find(|(held_by, _)| *held_by == branch) {
                Some((_, entries)) => entries.push(entry),
                None => own.push((branch, vec![entry])),
            }
        }
        let others = (!others.is_empty()).then(|| v1::ForceReleaseRequest {
            scope_id: route.scope.into(),
            file_ids: others,
            owner: owner.unwrap_or_default().to_owned(),
            branch: Bytes::new(),
        });
        let mut paths = Vec::new();
        let result = release_own_then_others(lock.as_ref(), own, others, &mut |file_id| {
            paths.extend(path_of(route, file_id));
        })
        .await;
        (paths, result)
    })
    .await?;
    finish_release(done)
}

/// Releases through `Release` on `lock` the entries of each branch of `held`, one stream a branch,
/// in turn, passing `released` the file id of each lock released, those before a failure
/// included. A failure stops the release at its branch.
pub(crate) async fn release_held(
    lock: &dyn lore_transport::Lock,
    held: Vec<(BranchId, Vec<v1::Entry>)>,
    released: &mut (dyn FnMut(&Bytes) + Send),
) -> Result<(), lore_transport::CausalLockError> {
    for (branch, entries) in held {
        if entries.is_empty() {
            continue;
        }
        let answers = std::sync::Mutex::new(Vec::with_capacity(entries.len()));
        let result = lock.release(branch, &entries, &answers).await;
        answers
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|answer| answer.released)
            .for_each(|answer| released(&answer.file_id));
        result?;
    }
    Ok(())
}

/// Releases the caller's locks `own` through `Release` on their holder branches, as
/// [`release_held`] does, then, where that succeeds, the locks `others` names through
/// `ForceRelease`, passing `released` the file id of each lock released, those before a failure
/// included.
pub(crate) async fn release_own_then_others(
    lock: &dyn lore_transport::Lock,
    own: Vec<(BranchId, Vec<v1::Entry>)>,
    others: Option<v1::ForceReleaseRequest>,
    released: &mut (dyn FnMut(&Bytes) + Send),
) -> Result<(), lore_transport::CausalLockError> {
    release_held(lock, own, released).await?;
    let Some(request) = others else {
        return Ok(());
    };
    let file_ids = std::sync::Mutex::new(Vec::with_capacity(request.file_ids.len()));
    let result = lock.force_release(&request, &file_ids).await;
    for file_id in &file_ids
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        released(file_id);
    }
    result
}

/// What `lock` answers of the lock on each file of `route`, as one `Status` stream reads them.
async fn statuses(
    lock: &dyn lore_transport::Lock,
    route: &route::OwningRepository,
) -> Result<Vec<v1::StatusResponse>, lore_transport::CausalLockError> {
    let files = status_requests(route.scope, FileIds::of(route.entries.iter()).iter());
    lock.causal_status(&files).await
}

/// Runs `act` for each route of `routes`, one repository after another, on the lock service
/// `remote` connects for it, without an identity where `unnamed`, `act` answering what it did,
/// before a failure included, and how it ended. Answers what each did, together, and how the last
/// ended: a failure stops at its repository, and is all it answers where nothing was done before
/// it.
async fn in_each_repository<'a, T, F, Fut>(
    remote: &Arc<Connection>,
    unnamed: bool,
    routes: &'a Routes,
    act: F,
) -> Result<(Vec<T>, Result<(), lore_transport::CausalLockError>), lore_transport::CausalLockError>
where
    F: Fn(Arc<dyn lore_transport::Lock>, &'a route::OwningRepository) -> Fut,
    Fut: Future<Output = (Vec<T>, Result<(), lore_transport::CausalLockError>)>,
{
    let mut done = Vec::new();
    for route in &routes.repositories {
        let (acted, result) = match check_cancelled() {
            Ok(()) => match connect(remote, unnamed, route).await {
                Ok(lock) => act(lock, route).await,
                Err(err) => (Vec::new(), Err(err)),
            },
            Err(cancelled) => (Vec::new(), Err(cancelled.into())),
        };
        done.extend(acted);
        if let Err(err) = result {
            return if done.is_empty() {
                Err(err)
            } else {
                Ok((done, Err(err)))
            };
        }
    }
    Ok((done, Ok(())))
}

/// The lock service of the repository of `route` on `remote`, for a caller that sends no identity
/// where `unnamed`.
async fn connect(
    remote: &Arc<Connection>,
    unnamed: bool,
    route: &route::OwningRepository,
) -> Result<Arc<dyn lore_transport::Lock>, lore_transport::CausalLockError> {
    let lock = if unnamed {
        remote.lock_without_identity(route.repository.id).await
    } else {
        remote.lock(route.repository.id).await
    };
    lock.forward::<lore_transport::CausalLockError>("connecting to the lock service")
}

/// The path `route` names the file of `file_id` by.
fn path_of(route: &route::OwningRepository, file_id: &[u8]) -> Option<String> {
    entry_of(&route.entries, file_id).map(|at| route.entries[at].path.clone())
}

/// Reports the paths a release released in each repository ([`emit_released`]), and answers how it
/// ended.
fn finish_release(
    (mut released, result): (Vec<String>, Result<(), lore_transport::CausalLockError>),
) -> Result<(), lore_transport::CausalLockError> {
    emit_released(&mut released);
    result
}

/// Sorts `paths` and emits them as the locks a release released, or that it released none.
pub fn emit_released(paths: &mut [String]) {
    let none = paths.is_empty();
    emit_releases(paths, u8::from(none));
}

/// Emits `paths`, sorted, as the locks a dry run of a release would release.
pub fn emit_planned(mut paths: Vec<String>) {
    emit_releases(&mut paths, 0);
}

/// Sorts `paths` and emits them after a release report that carries `not_found`.
fn emit_releases(paths: &mut [String], not_found: u8) {
    paths.sort_unstable();
    event::LoreEvent::LockFileReleaseBegin(LoreLockFileReleaseBeginEventData {
        count: paths.len() as u64,
        not_found,
    })
    .send();
    for path in paths.iter() {
        event::LoreEvent::LockFileRelease(LoreLockFileReleaseEventData { path: path.into() })
            .send();
    }
}

/// Renews the leases of the locks the branch of each route of `routes` holds for the caller on its
/// files, through one `Renew` stream on `remote` for each repository, one after another
/// ([`in_each_repository`]), reports each file of the repositories it finished, and answers whether
/// every lock was renewed ([`emit_renewed`]). A failure stops the renewal at its repository, whose
/// files are left out, as which of them it renewed is unknown; renewing again is safe.
pub async fn renew(
    remote: &Arc<Connection>,
    routes: &Routes,
) -> Result<bool, lore_transport::CausalLockError> {
    let (mut answered, result) =
        in_each_repository(remote, false, routes, |lock, route| async move {
            let file_ids: Vec<Context> = route.entries.iter().map(|entry| entry.file_id).collect();
            match renew_on(lock.as_ref(), route.branch, &file_ids).await {
                Ok(expiries) => {
                    let paths = route.entries.iter().map(|entry| entry.path.as_str());
                    (paths.zip(expiries).collect(), Ok(()))
                }
                Err(err) => (Vec::new(), Err(err)),
            }
        })
        .await?;
    let all = emit_renewed(&mut answered);
    result.map(|()| all)
}

/// The ids of the files whose locks `branch` holds for the identity `remote` acts as, as one `Query`
/// on `lock` lists them ([`OwnLocks::held_by`]), in ascending order compared as bytes. On a server
/// without authentication that trusts unsigned identities, a listing with no named user's lock gives
/// a named caller the locks of callers that sent no identity, which the server doesn't renew for it.
#[lore_macro::test_pub]
pub(crate) async fn held_for_caller(
    remote: &Connection,
    lock: &dyn lore_transport::Lock,
    branch: BranchId,
) -> Result<Vec<Context>, lore_transport::CausalLockError> {
    let held = OwnLocks::of(remote).held_by(lock, branch).await?;
    let mut file_ids: Vec<Context> = held
        .iter()
        .map(|lock| Context::from(&lock.file_id))
        .collect();
    file_ids.sort_unstable_by_key(|file_id| <[u8; 16]>::from(*file_id));
    Ok(file_ids)
}

/// Reports the files `file_ids`, which a renewal gave the expiries `expiries`, in the same order,
/// each by the path `tree` holds it at, and answers whether every lock was renewed
/// ([`emit_renewed`]). Where naming the files fails, reports them by their ids, and fails as the
/// naming failed.
#[lore_macro::test_pub]
pub(crate) async fn report_renewed(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    file_ids: &[Context],
    expiries: &[u64],
) -> Result<bool, QueryLocksError> {
    let (paths, named) = paths_or_ids(repository, tree, file_ids).await;
    let mut answered: Vec<(&str, u64)> = paths
        .iter()
        .map(String::as_str)
        .zip(expiries.iter().copied())
        .collect();
    let all = emit_renewed(&mut answered);
    named.map(|()| all)
}

/// Renews through one `Renew` stream on `lock` the leases of the locks `branch` holds for the
/// caller on the files `file_ids`, which must hold each file once, in ascending order compared as
/// bytes, as an answer is matched to its file by a binary search. Answers the new expiry of each
/// file's lock, in the same order, zero where the branch doesn't hold it for the caller or the
/// server didn't answer it, and for every file where the server doesn't have the branch. Makes no
/// request where there is no file.
pub async fn renew_on(
    lock: &dyn lore_transport::Lock,
    branch: BranchId,
    file_ids: &[Context],
) -> Result<Vec<u64>, lore_transport::CausalLockError> {
    let mut expiries = vec![0; file_ids.len()];
    if file_ids.is_empty() {
        return Ok(expiries);
    }
    let answers = match lock.renew(branch, file_ids).await {
        Err(err) if err.is_not_found() => return Ok(expiries),
        answers => answers?,
    };
    for answer in answers {
        let at = file_ids.binary_search_by(|file_id| file_id.as_ref().cmp(answer.file_id.as_ref()));
        if let Ok(at) = at {
            expiries[at] = answer.expires_at;
        }
    }
    Ok(expiries)
}

/// Emits each file of `answered`, by its path, in path order: those with an expiry as the locks
/// renewed, then those with none, whose locks the branch doesn't hold for the caller, as not
/// renewed. Where `answered` is empty, emits that no lock was renewed. Answers whether each file
/// had an expiry.
fn emit_renewed(answered: &mut [(&str, u64)]) -> bool {
    answered.sort_unstable_by_key(|(path, expires_at)| (*expires_at == 0, *path));
    let renewed = answered.partition_point(|(_, expires_at)| *expires_at != 0);
    let (renewed, not_renewed) = answered.split_at(renewed);
    if !renewed.is_empty() || not_renewed.is_empty() {
        emit_renewals(renewed);
    }
    for (path, _) in not_renewed {
        event::LoreEvent::LockFileNotRenewed(LoreLockFileNotRenewedEventData {
            path: (*path).into(),
            error_code: LoreErrorCode::LockNotFound,
        })
        .send();
    }
    not_renewed.is_empty()
}

/// Emits `paths`, sorted, as the locks a dry run of a renewal would ask to renew.
pub fn emit_planned_renewals<'a>(paths: impl Iterator<Item = &'a str>) {
    let mut planned: Vec<(&str, u64)> = paths.map(|path| (path, 0)).collect();
    planned.sort_unstable();
    emit_renewals(&planned);
}

/// Emits `files`, each a path and an expiry, after how many they are.
fn emit_renewals(files: &[(&str, u64)]) {
    event::LoreEvent::LockFileRenewBegin(LoreLockFileRenewBeginEventData {
        count: files.len() as u64,
    })
    .send();
    for (path, expires_at) in files {
        event::LoreEvent::LockFileRenew(LoreLockFileRenewEventData {
            path: (*path).into(),
            expires_at: *expires_at,
        })
        .send();
    }
}

/// The lock on each file of `routes`, by the causal lock service on `remote`: each held lock, in
/// path order. A path with no entry is reported as ignored.
pub async fn status(
    remote: &Arc<Connection>,
    routes: &Routes,
) -> Result<(), lore_transport::CausalLockError> {
    for (path, _) in &routes.no_entry {
        emit_path_ignore(path).await;
    }
    let mut held = locks_on_routes(remote, routes, |_, status| status.confirmed).await?;
    held.sort();
    event::LoreEvent::LockFileStatusBegin(LoreLockFileStatusBeginEventData {
        count: held.len() as u64,
    })
    .send();
    for lock in held {
        event::LoreEvent::LockFileStatus(LoreLockFileStatusEventData {
            path: lock.path.into(),
            owner: LoreString::from(&lock.owner),
            locked_at: lock.acquired_at,
        })
        .send();
    }
    Ok(())
}

/// A lock a listing found: the path its file goes by, its holder branch, its holder, when the lock
/// came to its branch, and when it expires, zero where the server's answer carries no expiry.
/// Locks sort by path, then branch, holder and times.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ListedLock {
    pub path: String,
    pub branch: BranchId,
    pub owner: String,
    pub acquired_at: u64,
    pub expires_at: u64,
}

/// Each lock or reservation on a file of `routes` that `keep` keeps by its route and its answer, in
/// the order of the repositories, whose `Status` streams run together, bounded
/// ([`route::in_order_bounded`]). Allocates one task for each repository. Fails as the first of
/// them that fails.
pub(crate) async fn locks_on_routes(
    remote: &Arc<Connection>,
    routes: &Routes,
    keep: impl Fn(&route::OwningRepository, &v1::StatusResponse) -> bool,
) -> Result<Vec<ListedLock>, lore_transport::CausalLockError> {
    let mut locks = Vec::new();
    route::in_order_bounded(
        routes.repositories.len(),
        |at| {
            let route = &routes.repositories[at];
            locks_on_route(remote, route, |status| keep(route, status))
        },
        |_, found| locks.extend(found),
    )
    .await?;
    Ok(locks)
}

/// Each lock held, confirmed, on a file of `route`, as [`locks_on_route`] reads it. A reservation
/// is left out.
pub async fn held_locks(
    remote: &Arc<Connection>,
    route: &route::OwningRepository,
) -> Result<Vec<ListedLock>, lore_transport::CausalLockError> {
    locks_on_route(remote, route, |status| status.confirmed).await
}

/// Each lock or reservation on a file of `route` whose answer `keep` keeps, as one `Status` stream
/// on `remote` reads it, named by the path `route` names its file by.
async fn locks_on_route(
    remote: &Arc<Connection>,
    route: &route::OwningRepository,
    keep: impl Fn(&v1::StatusResponse) -> bool,
) -> Result<Vec<ListedLock>, lore_transport::CausalLockError> {
    check_cancelled()?;
    let lock = connect(remote, false, route).await?;
    Ok(statuses(lock.as_ref(), route)
        .await?
        .into_iter()
        .filter(|status| !status.holder.is_empty() && keep(status))
        .filter_map(|status| {
            path_of(route, &status.file_id).map(|path| ListedLock {
                path,
                branch: BranchId::from(status.holder.as_ref()),
                owner: status.holder_owner,
                acquired_at: status.acquired_at,
                expires_at: status.expires_at,
            })
        })
        .collect())
}

/// The locks of `repository` that `request` selects, listed by the causal lock service on
/// `remote` and emitted in path order. A lock's path is the path `tree` holds its file at, found
/// with one pass over the nodes of `tree` for the whole listing; a lock on a file `tree` doesn't
/// hold is named by its file id.
pub async fn query(
    repository: &Arc<RepositoryContext>,
    remote: &Arc<Connection>,
    tree: &Arc<State>,
    request: &v1::QueryRequest,
) -> Result<(), QueryLocksError> {
    let lock = remote
        .lock(repository.id)
        .await
        .forward::<QueryLocksError>("connecting to the lock service")?;
    let locks = lock
        .causal_query(request)
        .await
        .forward::<QueryLocksError>("listing the locks")?;
    let file_ids: Vec<Bytes> = locks.iter().map(|lock| lock.file_id.clone()).collect();
    let paths = paths_named(repository, tree, &file_ids).await?;
    let mut listed: Vec<ListedLock> = locks
        .into_iter()
        .zip(paths)
        .map(|(lock, path)| ListedLock {
            path,
            branch: BranchId::from(lock.holder.as_ref()),
            owner: lock.holder_owner,
            acquired_at: lock.acquired_at,
            expires_at: lock.expires_at,
        })
        .collect();
    listed.sort();
    emit_query(listed);
    Ok(())
}

/// Emits `listed`, each lock a query found.
pub fn emit_query(listed: Vec<ListedLock>) {
    event::LoreEvent::LockFileQueryBegin(LoreLockFileQueryBeginEventData {
        count: listed.len() as u64,
    })
    .send();
    lore_debug!("Received {} path(s)", listed.len());
    for lock in listed {
        event::LoreEvent::LockFileQuery(LoreLockFileQueryEventData {
            path: lock.path.into(),
            owner: LoreString::from(&lock.owner),
            branch: lock.branch,
            locked_at: lock.acquired_at,
            expires_at: lock.expires_at,
        })
        .send();
    }
}

/// What listing the locks of a repository can fail with.
#[error_set]
pub enum QueryLocksError {
    Cancelled,
    Disconnected,
    SlowDown,
    Unavailable,
    NotAuthorized,
    NotAuthenticated,
    Maintenance,
    NotFound,
    AddressNotFound,
    NoRemote,
    NotSupported,
    Oversized,
    InvalidArguments,
    BranchAdvanced,
    PayloadNotFound,
    NodeNotFound,
}

/// The path `tree` holds each of the files `file_ids` at, in their order, by one pass over the
/// nodes of `tree`: a file it doesn't hold is named by its id.
pub async fn paths_named(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    file_ids: &[impl AsRef<[u8]>],
) -> Result<Vec<String>, QueryLocksError> {
    let files = files_named(repository, tree, file_ids).await?;
    Ok(file_ids
        .iter()
        .map(|file_id| {
            <[u8; 16]>::try_from(file_id.as_ref())
                .ok()
                .and_then(|file_id| files.get(&file_id).map(|(_, path)| path.clone()))
                .unwrap_or_else(|| name_by_id(file_id.as_ref()))
        })
        .collect())
}

/// The paths of the files `file_ids` as [`paths_named`] gives them, or, where that fails, each
/// file's name by its id, with the failure.
pub async fn paths_or_ids(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    file_ids: &[impl AsRef<[u8]>],
) -> (Vec<String>, Result<(), QueryLocksError>) {
    match paths_named(repository, tree, file_ids).await {
        Ok(paths) => (paths, Ok(())),
        Err(err) => (
            file_ids
                .iter()
                .map(|file_id| name_by_id(file_id.as_ref()))
                .collect(),
            Err(err),
        ),
    }
}

/// The name of the file of `file_id` where no path names it.
fn name_by_id(file_id: &[u8]) -> String {
    format!("file {}", Context::from(file_id))
}

/// The node and path `tree` holds each file `file_ids` names at, by the file's id, by one pass over
/// its nodes. A file it doesn't hold has none.
async fn files_named(
    repository: &Arc<RepositoryContext>,
    tree: &Arc<State>,
    file_ids: impl IntoIterator<Item = impl AsRef<[u8]>>,
) -> Result<HashMap<[u8; 16], (NodeID, String)>, QueryLocksError> {
    let mut files: std::collections::HashSet<[u8; 16]> = file_ids
        .into_iter()
        .filter_map(|file_id| <[u8; 16]>::try_from(file_id.as_ref()).ok())
        .collect();
    let mut found = HashMap::with_capacity(files.len());
    if files.is_empty() {
        return Ok(found);
    }
    let blocks = tree
        .tree(repository.clone())
        .await
        .forward_any::<QueryLocksError>("reading the tree of the instance's revision")?
        .block_count as usize;
    for node_id in 1..blocks * BLOCK_NODE_COUNT {
        if node_id % BLOCK_NODE_COUNT == 0 {
            check_cancelled()?;
        }
        let Ok(node_id) = u32::try_from(node_id) else {
            break;
        };
        let Ok(node) = tree.node(repository.clone(), node_id).await else {
            continue;
        };
        if !node.is_file() || !files.remove(&<[u8; 16]>::from(node.address.context)) {
            continue;
        }
        if let Ok(path) = tree.node_path(repository.clone(), node_id).await {
            found.insert(node.address.context.into(), (node_id, path));
        }
        if files.is_empty() {
            break;
        }
    }
    Ok(found)
}
