// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `ForceRelease`: releases, for an `Owner` or `Admin`, the locks on files of a scope whoever holds
//! them, or a user's locks, and answers one message per batch of locks it released, as it releases
//! them.
//!
//! The stream holds at most [`BATCH`] locks at a time, never the whole list, and each answer lists
//! locks of one scope, which it names: by owner it reads the store's listing of the user's locks
//! [`BATCH`] at a time and answers each window scope by scope, each lock released only while the
//! branch it was listed on holds it for the user; by file ids it takes the request's ids [`BATCH`]
//! at a time, each lock released only while the branch the request names, where it names one,
//! holds it, and only while it is held for the user the request names, where it names one.

use std::sync::Arc;

use bytes::Bytes;
use lore_proto::lore::error::v1::ErrorReason;
use lore_proto::lore::lock::v1 as lock_v1;
use lore_revision::lock::causal::FileKey;
use lore_revision::lock::causal::HeldFilter;
use lore_revision::lock::causal::HeldRange;
use lore_revision::lock::causal::HeldStream;
use lore_revision::lock::causal::Released;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_revision::scope::ScopeId;
use tokio_stream::StreamExt;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use super::Shared;
use super::acquire::malformed;
use super::fields::BATCH;
use super::fields::Caller;
use super::fields::Responder;
use super::fields::ResponseStream;
use super::fields::check_ids;
use super::fields::context_field;
use super::fields::file_keys;
use super::fields::responder;
use super::fields::shared_ids;
use super::unlocked::UnlockNaming;
use super::unlocked::notify_unlocked;
use crate::grpc::check_request_cancelled;
use crate::grpc::is_elevated;
use crate::grpc::lock_service::handle_lock_error;
use crate::util::core_hop::outliving_request;

/// The locks on `files`, each a 16-byte id, in `scope`, each only while `branch` holds it and it is
/// held for `owner`, where they are given.
struct Files {
    scope: ScopeId,
    files: Vec<Bytes>,
    branch: Option<BranchId>,
    owner: Option<String>,
}

/// The locks a `ForceRelease` names.
enum Target {
    Files(Files),
    /// Every lock the user holds in the repository.
    Owner(String),
}

impl Target {
    /// The locks `request` names. Refuses with `INVALID_ARGUMENT` a request that names a branch
    /// without file ids (`ERROR_REASON_MISSING_REQUIRED_FIELD`, `file_ids`), a scope without file
    /// ids, file ids without a scope, neither file ids nor an owner, and an id of the wrong
    /// length.
    fn of(request: lock_v1::ForceReleaseRequest) -> Result<Self, Status> {
        let branch = match request.branch.is_empty() {
            true => None,
            false => Some(context_field(&request.branch, "branch")?),
        };
        if request.file_ids.is_empty() {
            if branch.is_some() {
                return Err(malformed(
                    ErrorReason::MissingRequiredField,
                    "file_ids",
                    "A force-release that names a branch names file ids".to_string(),
                ));
            }
            if !request.scope_id.is_empty() || request.owner.is_empty() {
                return Err(Status::invalid_argument(
                    "A force-release names file ids in a scope, or an owner",
                ));
            }
            return Ok(Self::Owner(request.owner));
        }
        let scope = context_field(&request.scope_id, "scope_id")?;
        check_ids(&request.file_ids, "file_ids")?;
        Ok(Self::Files(Files {
            scope,
            files: request.file_ids,
            branch,
            owner: (!request.owner.is_empty()).then_some(request.owner),
        }))
    }
}

/// What a `ForceRelease` reads its locks from: the request's file ids, or the store's listing of
/// the user's locks.
enum Source {
    Files(Files),
    Listed { locks: HeldStream, owner: String },
}

/// Refuses a caller without `Owner` or `Admin` with `PERMISSION_DENIED`, and a malformed request
/// as [`Target::of`] does, before anything is released, then releases the locks the request names
/// on a task of its own, which answers through the response stream.
pub(super) async fn handler(
    shared: Arc<Shared>,
    request: Request<lock_v1::ForceReleaseRequest>,
) -> Result<Response<ResponseStream<lock_v1::ForceReleaseResponse>>, Status> {
    let caller = Caller::of(&request)?;
    if !is_elevated(&shared.authorizer, request.extensions(), caller.repository).await? {
        return Err(Status::permission_denied(
            "Force-releasing locks takes Owner or Admin",
        ));
    }
    let source = match Target::of(request.into_inner())? {
        Target::Files(files) => Source::Files(files),
        Target::Owner(owner) => Source::Listed {
            locks: shared
                .causal
                .held(
                    caller.repository,
                    HeldFilter {
                        range: HeldRange::Repository,
                        owner: Some(owner.clone()),
                    },
                )
                .await
                .map_err(|error| handle_lock_error(&error))?,
            owner,
        },
    };
    let (responder, responses) = responder();
    caller
        .spawn(|caller| async move {
            let mut release = ForceRelease {
                repository: caller.repository,
                naming: UnlockNaming::new(
                    shared.immutable_store.clone(),
                    shared.mutable_store.clone(),
                ),
                shared,
                responder: &responder,
                keys: Vec::new(),
                listed_keys: Vec::new(),
                released: Released::default(),
            };
            let served = match source {
                Source::Files(files) => release.files(&files).await,
                Source::Listed { locks, owner } => release.listed(locks, &owner).await,
            };
            responder.end(served).await;
        })
        .await;
    Ok(Response::new(responses))
}

/// One `ForceRelease`, with what it reuses from one store call to the next.
struct ForceRelease<'a> {
    shared: Arc<Shared>,
    repository: RepositoryId,
    responder: &'a Responder<lock_v1::ForceReleaseResponse>,
    naming: UnlockNaming,
    /// The keys of a batch of file ids that names no branch, each with its file.
    keys: Vec<FileKey>,
    /// The keys of the release being made of a scope's listed locks, each with the branch it was
    /// listed on, or of a batch of file ids with the branch the request names.
    listed_keys: Vec<(BranchId, FileKey)>,
    /// What the store calls since the last answer released, and refused.
    released: Released,
}

impl ForceRelease<'_> {
    /// Releases the locks `locks` lists, all `owner`'s, a reservation included, each only while
    /// the branch it was listed on holds it for `owner`, holding at most [`BATCH`] listed locks:
    /// once it holds that many, and at the end of the listing, it releases those it holds as
    /// [`Self::release_listed`] does.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn listed<'b>(
        &'b mut self,
        mut locks: HeldStream,
        owner: &'b str,
    ) -> impl Future<Output = Result<(), Status>> + 'b {
        async move {
            let mut listed: Vec<(ScopeId, BranchId, FileKey)> = Vec::new();
            loop {
                check_request_cancelled()?;
                let Some(lock) = locks.next().await else {
                    break;
                };
                let lock = lock.map_err(|error| handle_lock_error(&error))?;
                listed.push((
                    lock.scope,
                    lock.holder.branch,
                    FileKey {
                        key: lock.key,
                        file: lock.file,
                    },
                ));
                if listed.len() == BATCH {
                    self.release_listed(owner, &mut listed).await?;
                }
            }
            self.release_listed(owner, &mut listed).await
        }
    }

    /// Releases the locks `listed` names, each with its scope and the branch it was listed on, as
    /// [`Self::release_scope`] does, and answers with those released, one answer per scope. Where
    /// a store call fails, answers what it released, then fails with that, whether or not the
    /// answer was sent; where the request is cancelled before a scope's call, fails with nothing
    /// more released. Empties `listed`.
    ///
    /// Not an `async fn`, which would hold a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn release_listed<'b>(
        &'b mut self,
        owner: &'b str,
        listed: &'b mut Vec<(ScopeId, BranchId, FileKey)>,
    ) -> impl Future<Output = Result<(), Status>> + 'b {
        async move {
            listed.sort_unstable_by_key(|(scope, ..)| *scope);
            let mut outcome = Ok(());
            for scoped in listed.chunk_by(|first, second| first.0 == second.0) {
                outcome = self.release_scope(owner, scoped).await;
                let answered = self.answer(scoped[0].0).await;
                if outcome.is_ok() {
                    outcome = answered;
                }
                if outcome.is_err() {
                    break;
                }
            }
            listed.clear();
            outcome
        }
    }

    /// Releases the locks `scoped` names, all of one scope, each with the branch it was listed on
    /// and its file, into `self.released`: one store `release`, conditional on each lock's branch
    /// holding it for `owner`, so that a lock another branch or user holds by then is left alone,
    /// and the store keeps its writes in flight across the branches. Checks for cancellation
    /// before the call, and keeps what a failed call released.
    async fn release_scope(
        &mut self,
        owner: &str,
        scoped: &[(ScopeId, BranchId, FileKey)],
    ) -> Result<(), Status> {
        self.listed_keys.clear();
        self.listed_keys
            .extend(scoped.iter().map(|&(_, branch, key)| (branch, key)));
        self.release_held(Some(owner)).await
    }

    /// Releases the locks on the keys [`Self::listed_keys`] holds, each with a branch, into
    /// `self.released`: one store `release`, conditional on each lock's branch holding it, and for
    /// `owner` where it is given, so that a lock another branch or user holds is left alone and
    /// unreported. Checks for cancellation before the call, and keeps what a failed call released.
    async fn release_held(&mut self, owner: Option<&str>) -> Result<(), Status> {
        check_request_cancelled()?;
        let outcome = self
            .shared
            .causal
            .release(owner, &self.listed_keys, &mut self.released)
            .await;
        self.released.refused.clear();
        outcome.map_err(|error| handle_lock_error(&error))
    }

    /// Releases the locks `files` names, a batch of at most [`BATCH`] at a time: each only while
    /// its `branch` holds it, where it is given ([`Self::release_held`]), and otherwise whoever
    /// holds it ([`Self::release_any`]), and either way only while it is held for its `owner`,
    /// where it is given. Answers each batch with the locks it released, also where the store call
    /// fails partway, before it fails. A store failure takes precedence over a failed answer.
    async fn files(&mut self, files: &Files) -> Result<(), Status> {
        let (scope, owner) = (files.scope, files.owner.as_deref());
        for batch in files.files.chunks(BATCH) {
            let outcome = match files.branch {
                None => {
                    file_keys(&mut self.keys, self.repository, scope, batch, |entry| entry);
                    self.release_any(owner).await
                }
                Some(branch) => {
                    file_keys(
                        &mut self.listed_keys,
                        self.repository,
                        scope,
                        batch,
                        |entry| (branch, entry),
                    );
                    self.release_held(owner).await
                }
            };
            let answered = self.answer(scope).await;
            outcome?;
            answered?;
        }
        Ok(())
    }

    /// Releases the locks on the keys [`Self::keys`] holds, whoever holds them, and only while
    /// they are held for `owner` where it is given, into `self.released`. Checks for cancellation
    /// before the call, and keeps what a failed call released.
    async fn release_any(&mut self, owner: Option<&str>) -> Result<(), Status> {
        check_request_cancelled()?;
        self.shared
            .causal
            .force_release(&self.keys, owner, &mut self.released.released)
            .await
            .map_err(|error| handle_lock_error(&error))
    }

    /// Counts the confirmed locks released since the last answer, all in `scope`, and answers with
    /// the files of every lock and reservation released and `scope` where there are any. Sends
    /// `resource_unlocked` for them before it queues the answer, also where the client left, so a
    /// client that stops reading its answers delays no announcement, and empties what it answered.
    async fn answer(&mut self, scope: ScopeId) -> Result<(), Status> {
        let released = &mut self.released.released;
        if released.is_empty() {
            return Ok(());
        }
        let locks = released.iter().filter(|lock| lock.confirmed).count();
        self.shared.force_released.add(locks as u64, &[]);
        outliving_request(notify_unlocked(
            &*self.shared.notification,
            &mut self.naming,
            released,
        ))
        .await;
        let (scope_id, file_ids) = shared_ids(scope, released.iter().map(|lock| lock.file));
        released.clear();
        self.responder
            .send(lock_v1::ForceReleaseResponse { file_ids, scope_id })
            .await
    }
}
