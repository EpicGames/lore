// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use lore_base::lore_debug;
use lore_base::lore_trace;
use lore_base::lore_warn;
use lore_base::types::BranchId;
use lore_base::types::BranchPoint;
use lore_base::types::Hash;
use lore_base::types::RepositoryId;
use lore_base::types::ScopeId;
use lore_proto::lore::model::v1 as model_v1;
use lore_proto::lore::revision::v1 as revision_v1;
use lore_proto::lore::revision::v1::revision_service_client::RevisionServiceClient;
use tokio_stream::StreamExt;

use super::AuthorizedService;
use super::AuthzInterceptor;
use super::Channel;
use super::GRPCAuthRef;
use super::REVISION_LIST_STRATEGY_HEADER;
use super::RequestScopedCounter;
use super::grpc_retry;
use super::handle_error;
use super::handle_error_as;
use crate::error::BranchCreateError;
use crate::error::BranchPushError;
use crate::error::ProtocolError;
use crate::error::branch_create_error;
use crate::error::branch_push_error;
use crate::types::BranchListResponse;
use crate::types::BranchPushResponse;
use crate::types::BranchQueryResponse;
use crate::types::BranchRecord;
use crate::types::MetadataSetResult;
use crate::types::RevisionItem;
use crate::types::RevisionListResponse;
use crate::types::RevisionListStart;

#[derive(Clone)]
pub struct RevisionService {
    client: RevisionServiceClient<AuthorizedService>,
    repository: RepositoryId,
    pub request_inflight: Arc<AtomicU64>,
}

impl RevisionService {
    pub fn new(channel: Channel, repository: RepositoryId, auth: GRPCAuthRef) -> Self {
        let client =
            RevisionServiceClient::with_interceptor(channel, AuthzInterceptor { repository, auth });

        Self {
            client,
            repository,
            request_inflight: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Creates the branch `branch` at the remote with the given name, category, creator and stack,
    /// in `scope` where it names one, and returns the remote's record of it. Without `scope` the
    /// request names none, and the remote has the branch inherit its scope. A refusal maps as
    /// [`branch_create_error`] describes.
    #[allow(clippy::too_many_arguments)]
    pub async fn branch_create(
        &self,
        branch: BranchId,
        name: &str,
        category: &str,
        creator: &str,
        stack: &[BranchPoint],
        scope: Option<ScopeId>,
    ) -> Result<BranchRecord, BranchCreateError> {
        lore_debug!("Creating remote branch {name} ({branch}) with stack {stack:?}");
        let _ = RequestScopedCounter::new(self.request_inflight.clone());

        let mut retry = grpc_retry();
        let response = loop {
            let request = revision_v1::BranchCreateRequest {
                id: branch.into(),
                name: name.to_string(),
                creator: Some(creator.to_string()),
                category: category.to_string(),
                stack: stack.iter().map(model_v1::BranchPoint::from).collect(),
                scope: scope.map(Into::into),
            };

            let mut client = self.client.clone();

            match client.branch_create(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => handle_error_as(&mut retry, status, branch_create_error).await?,
            }
        };

        let branch_record = response
            .branch
            .ok_or_else(|| BranchCreateError::internal("BranchCreate response missing branch"))?;
        Ok(branch_record_from_v1(branch_record))
    }

    pub async fn branch_delete(&self, branch: BranchId) -> Result<(), ProtocolError> {
        lore_debug!("Deleting remote branch {}", branch);
        let _ = RequestScopedCounter::new(self.request_inflight.clone());

        let mut retry = grpc_retry();
        let _response = loop {
            let request = revision_v1::BranchDeleteRequest { id: branch.into() };

            let mut client = self.client.clone();

            match client.branch_delete(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        Ok(())
    }

    /// The records of the remote's live branches, and its archived ones when `include_deleted` is
    /// set, limited to those `creator` created when it is given.
    pub async fn branch_list(
        &self,
        creator: Option<&str>,
        include_deleted: bool,
    ) -> Result<BranchListResponse, ProtocolError> {
        self.branch_list_with_limit(creator, include_deleted, None)
            .await
            .and_then(|response| {
                response.ok_or_else(|| {
                    ProtocolError::internal("unbounded branch listing exceeded a limit")
                })
            })
    }

    /// The records of the remote's live branches, or `None` when it has more than `limit`.
    pub async fn branch_list_bounded(
        &self,
        limit: usize,
    ) -> Result<Option<BranchListResponse>, ProtocolError> {
        self.branch_list_with_limit(None, false, Some(limit)).await
    }

    async fn branch_list_with_limit(
        &self,
        creator: Option<&str>,
        include_deleted: bool,
        limit: Option<usize>,
    ) -> Result<Option<BranchListResponse>, ProtocolError> {
        lore_debug!("List branches: creator[{creator:?}] / include_deleted[{include_deleted}]");
        let _ = RequestScopedCounter::new(self.request_inflight.clone());

        let mut retry = grpc_retry();
        let list = loop {
            let request = revision_v1::BranchListRequest {
                creator: creator.map(str::to_string),
                include_deleted,
            };

            let mut client = self.client.clone();

            let status = match client.branch_list(request).await {
                Ok(response) => match collect_branch_list(response.into_inner(), limit).await {
                    Ok(response) => break response,
                    Err(status) => status,
                },
                Err(status) => status,
            };
            // Not in `handle_error`: a command that sends many calls at once would warn for each.
            if let Some(reason) = first_throttle_reason(&retry, &status) {
                lore_warn!("Remote is throttling the branch listing: {reason}");
            }
            handle_error(&mut retry, status).await?;
        };

        Ok(list)
    }

    /// The remote's record of the branch with id `branch`, or of the live branch named `name` when
    /// `branch` is `None`. The record carries the queried id where the answer has none.
    pub async fn branch_query(
        &self,
        branch: Option<BranchId>,
        name: Option<&str>,
    ) -> Result<BranchQueryResponse, ProtocolError> {
        lore_debug!(
            "Query branch: id[{:?}] / name[{:?}] in repository {}",
            branch,
            name,
            self.repository
        );
        let _ = RequestScopedCounter::new(self.request_inflight.clone());

        let mut retry = grpc_retry();
        let branch_record = loop {
            let query = if let Some(branch) = branch {
                revision_v1::branch_get_request::Query::Id(branch.into())
            } else {
                revision_v1::branch_get_request::Query::Name(name.unwrap_or_default().to_string())
            };
            let request = revision_v1::BranchGetRequest { query: Some(query) };

            let mut client = self.client.clone();

            match client.branch_get(request).await {
                Ok(response) => match response.into_inner().branch {
                    Some(branch) => break branch,
                    None => {
                        return Err(ProtocolError::internal("BranchGet response missing branch"));
                    }
                },
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        let mut record = branch_record_from_v1(branch_record);
        if record.id.is_zero()
            && let Some(branch) = branch
        {
            record.id = branch;
        }
        lore_trace!(
            "Query branch: id[{:?}] / name[{:?}] in repository {} complete: ID {} latest {} metadata {}",
            branch,
            name,
            self.repository,
            record.id,
            record.latest,
            record.metadata,
        );

        Ok(record)
    }

    pub async fn branch_push(
        &self,
        branch: BranchId,
        revision: Hash,
        force: bool,
        fast_forward_merge: bool,
    ) -> Result<BranchPushResponse, BranchPushError> {
        lore_debug!("Pushing branch: {} at {}", branch, revision);
        let _ = RequestScopedCounter::new(self.request_inflight.clone());

        let mut retry = grpc_retry();
        let response = loop {
            let request = revision_v1::BranchPushRequest {
                id: branch.into(),
                revision_signature: revision.into(),
                force,
                fast_forward_merge,
            };

            let mut client = self.client.clone();
            match client.branch_push(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => handle_error_as(&mut retry, status, branch_push_error).await?,
            }
        };

        Ok(BranchPushResponse {
            fast_forward_merged: response.fast_forward_merged,
            revision: response.revision_signature.into(),
            revision_number: response.revision_number,
            message: response.message,
        })
    }

    pub async fn revision_list(
        &self,
        signature: impl Into<RevisionListStart>,
    ) -> Result<RevisionListResponse, ProtocolError> {
        let _counter = RequestScopedCounter::new(self.request_inflight.clone());

        let signature = signature.into();

        let mut retry = grpc_retry();
        let response = loop {
            let start = match signature.clone() {
                RevisionListStart::Identifier(ident) => {
                    revision_v1::revision_list_request::Start::Identifier(
                        model_v1::RevisionIdentifier {
                            branch_id: ident.branch.into(),
                            number: ident.number,
                        },
                    )
                }
                RevisionListStart::Signature(sig) => {
                    revision_v1::revision_list_request::Start::Signature(sig.into())
                }
            };
            let request = revision_v1::RevisionListRequest { start: Some(start) };

            let mut client = self.client.clone();

            match client.revision_list(request).await {
                Ok(response) => {
                    if let Some(strategy) = response.metadata().get(REVISION_LIST_STRATEGY_HEADER) {
                        lore_debug!(
                            "Revision list strategy: {}",
                            strategy.to_str().unwrap_or("unknown")
                        );
                    }
                    break response.into_inner();
                }
                Err(status) => handle_error(&mut retry, status).await?,
            }
        };

        let revision_v1::RevisionListResponse {
            items,
            signature_forward,
            signature_backward,
        } = response;
        Ok(RevisionListResponse {
            items: items
                .into_iter()
                .map(|item| RevisionItem {
                    number: item.number,
                    signature: item.signature.into(),
                    metadata: item.metadata.into(),
                    state: item.state,
                })
                .collect(),
            next_revision: signature_backward.map_or_default(Into::into),
            previous_revision: signature_forward.map_or_default(Into::into),
        })
    }

    pub async fn branch_metadata_get(&self, branch: BranchId) -> Result<Hash, ProtocolError> {
        lore_debug!("Getting branch metadata for {}", branch);
        let _ = RequestScopedCounter::new(self.request_inflight.clone());

        let mut retry = grpc_retry();
        let response = loop {
            let request = revision_v1::BranchMetadataGetRequest { id: branch.into() };

            let mut client = self.client.clone();

            match client.branch_metadata_get(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        Ok(response.metadata.into())
    }

    pub async fn branch_metadata_set(
        &self,
        branch: BranchId,
        expected: Hash,
        new: Hash,
    ) -> Result<MetadataSetResult, ProtocolError> {
        lore_debug!("Setting branch metadata for {}", branch);
        let _ = RequestScopedCounter::new(self.request_inflight.clone());

        let mut retry = grpc_retry();
        let response = loop {
            let request = revision_v1::BranchMetadataSetRequest {
                id: branch.into(),
                expected: expected.into(),
                updated: new.into(),
            };

            let mut client = self.client.clone();

            match client.branch_metadata_set(request).await {
                Ok(response) => {
                    break response.into_inner();
                }
                Err(status) => {
                    handle_error(&mut retry, status).await?;
                }
            }
        };

        // v1 signals CAS miss in-band: response.metadata == request.updated on hit, otherwise it is the unchanged current pointer
        let current_hash: Hash = response.metadata.into();
        let success = current_hash == new;

        Ok(MetadataSetResult {
            success,
            current_hash,
        })
    }
}

/// The branch record a response carries, taking its strings as they arrived. The scope is read as
/// a branch name mapping's value is: its first 16 bytes, and `None` where it is shorter or they
/// are zero.
#[lore_macro::test_pub]
fn branch_record_from_v1(branch: model_v1::Branch) -> BranchRecord {
    BranchRecord {
        id: BranchId::from(branch.id),
        name: branch.name,
        category: branch.category,
        creator: branch.creator,
        created: branch.created,
        latest: branch.latest.into(),
        metadata: branch.metadata.into(),
        deleted: branch.deleted,
        stack: branch.stack.into_iter().map(BranchPoint::from).collect(),
        scope: branch
            .scope
            .map(|scope| ScopeId::from(&scope[..]))
            .filter(|scope| !scope.is_zero()),
    }
}

/// The remote's reason for the first `RESOURCE_EXHAUSTED` answer of a call. `None` for a later
/// answer of the same call, which would repeat the reason, and where the remote gave none.
#[lore_macro::test_pub]
fn first_throttle_reason<'a>(
    retry: &crate::util::Retry,
    status: &'a tonic::Status,
) -> Option<&'a str> {
    (status.code() == tonic::Code::ResourceExhausted
        && retry.counter() == 0
        && !status.message().is_empty())
    .then(|| status.message())
}

#[lore_macro::test_pub]
async fn collect_branch_list(
    mut stream: impl tokio_stream::Stream<Item = Result<revision_v1::BranchListResponse, tonic::Status>>
    + Unpin,
    limit: Option<usize>,
) -> Result<Option<BranchListResponse>, tonic::Status> {
    let mut entries = Vec::new();
    while let Some(item) = stream.next().await {
        if let Some(branch) = item?.branch {
            if limit.is_some_and(|limit| entries.len() == limit) {
                return Ok(None);
            }
            entries.push(branch_record_from_v1(branch));
        }
    }
    Ok(Some(BranchListResponse { list: entries }))
}
