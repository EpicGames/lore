// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use lore_base::error::Cancelled;
use lore_base::error::Disconnected;
use lore_base::error::NotAuthenticated;
use lore_base::error::NotAuthorized;
use lore_base::error::NotFound;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_revision::instance::InstanceId;
use lore_revision::lore::RepositoryId;
use lore_revision::repository::RemoteState;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_storage::KeyType;
use lore_storage::StoreError;
use lore_storage::test_util::HookedStore;
use lore_storage::test_util::StoreCall;
use lore_transport::BranchListResponse;
use lore_transport::BranchPushError;
use lore_transport::BranchPushResponse;
use lore_transport::BranchQueryResponse;
use lore_transport::BranchRecord;
use lore_transport::MetadataSetResult;
use lore_transport::ProtocolError;
use lore_transport::Revision;
use lore_transport::RevisionListResponse;
use lore_transport::RevisionListStart;

use crate::helper::RepositoryContextCreationArgsExt;
use crate::helper::default_repository_creation_args;
use crate::helper::in_memory;

/// A writable context for `repository` on in-memory stores, holding nothing, whose remote is
/// `remote`.
///
/// Each test gives its contexts a repository of their own: a read joins a read of the same address
/// in the same repository already in flight, in any test, and takes its failure.
pub(crate) async fn context_with_remote(
    repository: RepositoryId,
    remote: RemoteState,
) -> Arc<RepositoryContext> {
    context_with_remote_over(repository, remote, |mutable| mutable).await
}

/// [`context_with_remote`] whose mutable store is the one `mutable` makes of its in-memory mutable
/// store, such as a [`HookedStore`](lore_storage::test_util::HookedStore) over it.
pub(crate) async fn context_with_remote_over(
    repository: RepositoryId,
    remote: RemoteState,
    mutable: impl FnOnce(Arc<dyn lore_storage::MutableStore>) -> Arc<dyn lore_storage::MutableStore>,
) -> Arc<RepositoryContext> {
    let (immutable, in_memory) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores should be creatable");
    Arc::new(
        RepositoryContext::new_with_state(
            None,
            immutable,
            mutable(in_memory),
            repository,
            InstanceId::default(),
            remote,
            Arc::default(),
            None,
        )
        .with_write_token(in_memory::token()),
    )
}

pub(crate) fn refusal() -> ProtocolError {
    ProtocolError::from(NotAuthorized)
}

/// What a [`RefusingRevision`] answers a branch query with.
#[derive(Default, Clone, Copy)]
pub(crate) enum BranchQueryAnswer {
    /// The refusal.
    #[default]
    Refusal,
    /// The branch, at this latest revision.
    Latest(Hash),
    /// No such branch.
    NotFound,
    /// A refusal of the caller's login.
    Unauthenticated,
    /// A lost connection.
    Disconnected,
    /// A cancel of the call.
    Cancelled,
    /// The branch with this metadata and no latest at the first query, and a cancel of the call
    /// at every later one.
    KnownThenCancelled(Hash),
    /// A cancel of the call at the first query, and the branch at this latest revision at every
    /// later one.
    CancelledThenLatest(Hash),
    /// The live branch of this ID, with this metadata, whichever ID or name the query gives, and no
    /// such branch once a delete was accepted.
    Live(BranchId, Hash),
}

/// What a [`RefusingRevision`] answers a revision listing with.
#[derive(Default, Clone)]
pub(crate) enum ListingAnswer {
    /// The refusal.
    #[default]
    Refusal,
    /// A cancelled status, the call itself not cancelled.
    Cancelled,
    /// A cancel of the call, which cancels `call` and answers a cancelled status.
    CancellingTheCall(lore_revision::runtime::Cancellation),
    /// A cancel of the call for a listing from `cancelled`, and for any other, the refusal once
    /// `release` has a permit.
    CancelledFromElseHeld {
        cancelled: Hash,
        release: Arc<tokio::sync::Semaphore>,
    },
}

/// A remote revision service that refuses the caller on every request but a branch query, which it
/// answers with `answer`, a branch delete, which it answers with `delete` where that is set, a
/// revision listing, which it answers with `listing`, and a read of a branch's metadata, which it
/// answers with what `metadata_of` holds for the branch, with `metadata` where that is set, and
/// otherwise with `NotFound` or a lost connection where `answer` is one, and with the refusal for
/// any other. It counts its branch queries, the deletes it accepted, the listings it received and
/// the held listings it answered.
#[derive(Default)]
pub(crate) struct RefusingRevision {
    pub(crate) queries: AtomicUsize,
    pub(crate) answer: BranchQueryAnswer,
    pub(crate) delete: Option<Result<(), ProtocolError>>,
    pub(crate) deleted: AtomicUsize,
    pub(crate) listing: ListingAnswer,
    pub(crate) listings: AtomicUsize,
    pub(crate) held_answered: AtomicUsize,
    pub(crate) metadata: Option<Hash>,
    pub(crate) metadata_of: std::collections::HashMap<BranchId, Hash>,
}

impl RefusingRevision {
    /// A service that holds no branch: every branch query answers `NotFound`.
    pub(crate) fn holding_none() -> Self {
        Self {
            answer: BranchQueryAnswer::NotFound,
            ..Self::default()
        }
    }

    /// A service that answers every branch query with `answer`.
    pub(crate) fn answering(answer: BranchQueryAnswer) -> Self {
        Self {
            answer,
            ..Self::default()
        }
    }

    /// A service that answers every revision listing with `listing`.
    pub(crate) fn listing(listing: ListingAnswer) -> Self {
        Self {
            listing,
            ..Self::default()
        }
    }

    /// The revision listings received.
    pub(crate) fn listings(&self) -> usize {
        self.listings.load(Ordering::SeqCst)
    }

    /// The listings held by [`ListingAnswer::CancelledFromElseHeld`] that were answered.
    pub(crate) fn held_answered(&self) -> usize {
        self.held_answered.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Revision for RefusingRevision {
    async fn branch_create(
        &self,
        _: BranchId,
        _: &str,
        _: &str,
        _: &str,
        _: &[BranchPoint],
        _: Option<lore_revision::scope::ScopeId>,
    ) -> Result<BranchRecord, lore_transport::BranchCreateError> {
        Err(refusal().into())
    }

    async fn branch_delete(&self, _: BranchId) -> Result<(), ProtocolError> {
        self.delete.clone().unwrap_or_else(|| Err(refusal()))?;
        self.deleted.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn branch_query(
        &self,
        branch: Option<BranchId>,
        _: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError> {
        let asked = self.queries.fetch_add(1, Ordering::SeqCst);
        let latest = match self.answer {
            BranchQueryAnswer::Refusal => return Err(refusal()),
            BranchQueryAnswer::CancelledThenLatest(_) if asked == 0 => {
                return Err(ProtocolError::from(Cancelled));
            }
            BranchQueryAnswer::Latest(latest) | BranchQueryAnswer::CancelledThenLatest(latest) => {
                latest
            }
            BranchQueryAnswer::NotFound => return Err(ProtocolError::from(NotFound)),
            BranchQueryAnswer::Unauthenticated => {
                return Err(ProtocolError::from(NotAuthenticated));
            }
            BranchQueryAnswer::Disconnected => return Err(ProtocolError::from(Disconnected)),
            BranchQueryAnswer::Cancelled => return Err(ProtocolError::from(Cancelled)),
            BranchQueryAnswer::KnownThenCancelled(metadata) if asked == 0 => {
                return Ok(BranchQueryResponse {
                    id: branch.unwrap_or_default(),
                    metadata,
                    ..Default::default()
                });
            }
            BranchQueryAnswer::KnownThenCancelled(_) => {
                return Err(ProtocolError::from(Cancelled));
            }
            BranchQueryAnswer::Live(..) if self.deleted.load(Ordering::SeqCst) > 0 => {
                return Err(ProtocolError::from(NotFound));
            }
            BranchQueryAnswer::Live(id, metadata) => {
                return Ok(BranchQueryResponse {
                    id,
                    metadata,
                    ..Default::default()
                });
            }
        };
        Ok(BranchQueryResponse {
            id: branch.unwrap_or_default(),
            latest,
            ..Default::default()
        })
    }

    async fn branch_push(
        &self,
        _: BranchId,
        _: Hash,
        _: bool,
        _: bool,
    ) -> Result<BranchPushResponse, BranchPushError> {
        Err(refusal().into())
    }

    async fn branch_list(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> Result<BranchListResponse, ProtocolError> {
        Err(refusal())
    }

    async fn revision_list(
        &self,
        start: RevisionListStart,
    ) -> Result<RevisionListResponse, ProtocolError> {
        self.listings.fetch_add(1, Ordering::SeqCst);
        match &self.listing {
            ListingAnswer::Refusal => Err(refusal()),
            ListingAnswer::Cancelled => Err(ProtocolError::from(Cancelled)),
            ListingAnswer::CancellingTheCall(call) => {
                call.cancel();
                Err(ProtocolError::from(Cancelled))
            }
            ListingAnswer::CancelledFromElseHeld { cancelled, .. } if matches!(start, RevisionListStart::Signature(from) if from == *cancelled) => {
                Err(ProtocolError::from(Cancelled))
            }
            ListingAnswer::CancelledFromElseHeld { release, .. } => {
                let _released = release.acquire().await.expect("the release stays open");
                self.held_answered.fetch_add(1, Ordering::SeqCst);
                Err(refusal())
            }
        }
    }

    async fn branch_metadata_get(&self, branch: BranchId) -> Result<Hash, ProtocolError> {
        let held = self.metadata_of.get(&branch).copied().or(self.metadata);
        held.ok_or_else(|| match self.answer {
            BranchQueryAnswer::NotFound => ProtocolError::from(NotFound),
            BranchQueryAnswer::Disconnected => ProtocolError::from(Disconnected),
            _ => refusal(),
        })
    }

    async fn branch_metadata_set(
        &self,
        _: BranchId,
        _: Hash,
        _: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        Err(refusal())
    }
}

/// `repository`, rooted at `path`, opened again over a remote in the state `remote`.
pub(crate) fn reopened_over(
    repository: &RepositoryContext,
    path: &Path,
    remote: RemoteState,
) -> Arc<RepositoryContext> {
    let args = default_repository_creation_args(
        repository.immutable_store(),
        repository.mutable_store.clone(),
    )
    .with_path(path)
    .with_id(repository.id)
    .with_instance_id(repository.instance_id);
    Arc::new(
        RepositoryContext::new_with_state(
            args.paths,
            args.immutable_store,
            args.mutable_store,
            args.id,
            args.instance_id,
            remote,
            args.filter,
            args.filesystem_provider,
        )
        .with_write_token(token_of(repository)),
    )
}

/// The write token `repository` holds.
pub(crate) fn token_of(repository: &RepositoryContext) -> RepositoryWriteToken {
    repository
        .try_write_token()
        .expect("The repository was opened for writing")
        .share()
}

/// `repository`, rooted at `path`, opened again without a remote, whose mutable store runs `hook`
/// before each load, store, compare-and-swap and list it forwards.
pub(crate) fn reopened_hooked(
    repository: &RepositoryContext,
    path: &Path,
    hook: impl Fn(StoreCall, Hash, KeyType) -> Result<(), StoreError> + Send + Sync + 'static,
) -> Arc<RepositoryContext> {
    let store = repository
        .try_mutable_store_arc()
        .expect("a writable repository");
    let args = default_repository_creation_args(
        repository.immutable_store(),
        HookedStore::wrap(store, hook, None),
    )
    .with_path(path)
    .with_id(repository.id)
    .with_instance_id(repository.instance_id);
    Arc::new(RepositoryContext::new(args).with_write_token(token_of(repository)))
}
